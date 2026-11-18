import { DurableObject } from "cloudflare:workers";

const FRAME_REQ_OPEN = 0x01,
  FRAME_REQ_BODY = 0x02,
  FRAME_REQ_END = 0x03,
  FRAME_REQ_CANCEL = 0x04,
  FRAME_RES_OPEN = 0x11,
  FRAME_RES_BODY = 0x12,
  FRAME_RES_END = 0x13,
  FRAME_RES_ERR = 0x14,
  FRAME_PING = 0x20,
  FRAME_PONG = 0x21,
  REQ_ID_LEN = 16,
  MAX_CHUNK_BYTES = 256 * 1024,
  OPEN_HEADER_TIMEOUT_MS = 300_000,
  STREAM_IDLE_TIMEOUT_MS = 600_000,
  HUB_INSTANCE_NAME = "primary";

const HOP_HEADERS = new Set([
  "connection",
  "keep-alive",
  "proxy-authenticate",
  "proxy-authorization",
  "te",
  "trailer",
  "transfer-encoding",
  "upgrade",
  "host",
  "content-length",
]);

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, PUT, PATCH, DELETE, OPTIONS",
  "Access-Control-Allow-Headers": "Authorization, Content-Type",
  "Access-Control-Max-Age": "86400",
};

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder();

function jsonError(status, code, message) {
  return new Response(
    JSON.stringify({
      error: {
        message,
        type: code,
        code,
      },
    }),
    {
      status,
      headers: {
        "Content-Type": "application/json; charset=utf-8",
        ...CORS_HEADERS,
      },
    }
  );
}

function offlineHtmlResponse() {
  const html = `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />
  <title>Harness2000 Offline</title>
  <style>
    body {
      margin: 0;
      min-height: 100dvh;
      display: grid;
      place-items: center;
      background: #1a1b26;
      color: #c0caf5;
      font-family: Inter, -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif;
      padding: 20px;
    }
    .card {
      width: 100%;
      max-width: 380px;
      background: #16161e;
      border: 1px solid #292e42;
      border-radius: 18px;
      padding: 24px;
      text-align: center;
    }
    h1 { margin: 0 0 10px; font-size: 18px; color: #e2e8f0; }
    p { margin: 0 0 20px; font-size: 14px; line-height: 1.5; color: #787c99; }
    button {
      background: #7aa2f7;
      color: #13141c;
      border: 0;
      border-radius: 12px;
      padding: 10px 18px;
      font-size: 14px;
      font-weight: 600;
      cursor: pointer;
    }
  </style>
</head>
<body>
  <div class="card">
    <h1>Harness2000 Host Offline</h1>
    <p>Start Harness2000 on your PC and enable Remote Tunnel in Settings.</p>
    <button type="button" onclick="location.reload()">Retry</button>
  </div>
</body>
</html>`;
  return new Response(html, {
    status: 503,
    headers: {
      "Content-Type": "text/html; charset=utf-8",
      "Cache-Control": "no-store",
    },
  });
}

function wantsHtmlFallback(request, url) {
  if (request.method !== "GET") return false;
  if (url.pathname.startsWith("/api/") || url.pathname.startsWith("/_tunnel/")) {
    return false;
  }
  const accept = request.headers.get("accept") || "";
  return accept.includes("text/html");
}

async function verifyBearerSecret(authHeader, expectedSecret) {
  if (!expectedSecret || typeof authHeader !== "string") {
    return false;
  }
  const prefix = "Bearer ";
  if (!authHeader.startsWith(prefix)) {
    return false;
  }
  const provided = authHeader.slice(prefix.length).trim();
  if (!provided) {
    return false;
  }
  const [hashA, hashB] = await Promise.all([
    crypto.subtle.digest("SHA-256", textEncoder.encode(provided)),
    crypto.subtle.digest("SHA-256", textEncoder.encode(expectedSecret)),
  ]);
  return crypto.subtle.timingSafeEqual(hashA, hashB);
}

function bytesToHex(bytes) {
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }
  return out;
}

function buildReqOpenFrame(reqId, metaObj) {
  const metaBytes = textEncoder.encode(JSON.stringify(metaObj));
  const frame = new Uint8Array(1 + REQ_ID_LEN + 4 + metaBytes.length);
  frame[0] = FRAME_REQ_OPEN;
  frame.set(reqId, 1);
  new DataView(frame.buffer).setUint32(1 + REQ_ID_LEN, metaBytes.length, false);
  frame.set(metaBytes, 1 + REQ_ID_LEN + 4);
  return frame;
}

function buildDataFrame(frameType, reqId, payloadBytes) {
  const payloadLen = payloadBytes ? payloadBytes.byteLength : 0;
  const frame = new Uint8Array(1 + REQ_ID_LEN + payloadLen);
  frame[0] = frameType;
  frame.set(reqId, 1);
  if (payloadLen > 0) {
    frame.set(payloadBytes, 1 + REQ_ID_LEN);
  }
  return frame;
}

function extractForwardHeaders(headers) {
  const list = [];
  for (const [k, v] of headers.entries()) {
    const lower = k.toLowerCase();
    if (HOP_HEADERS.has(lower)) continue;
    if (lower === "accept-encoding") continue;
    if (lower.startsWith("cf-")) continue;
    if (lower.startsWith("x-forwarded-")) continue;
    if (lower === "x-real-ip") continue;
    list.push([k, v]);
  }
  return list;
}

function isNullBodyStatus(status) {
  return status === 101 || status === 204 || status === 205 || status === 304;
}

function buildProxyResponse(readable, openMeta) {
  const rawStatus = Number(openMeta?.status);
  const status = rawStatus >= 200 && rawStatus <= 599 ? rawStatus : 502;
  const respHeaders = new Headers();

  if (Array.isArray(openMeta?.headers)) {
    for (const pair of openMeta.headers) {
      if (!Array.isArray(pair) || pair.length < 2) continue;
      const key = String(pair[0] || "").trim();
      if (!key || HOP_HEADERS.has(key.toLowerCase())) continue;
      respHeaders.append(key, String(pair[1] ?? ""));
    }
  }

  for (const [k, v] of Object.entries(CORS_HEADERS)) {
    if (!respHeaders.has(k)) {
      respHeaders.set(k, v);
    }
  }

  if (isNullBodyStatus(status)) {
    return new Response(null, { status, headers: respHeaders });
  }

  return new Response(readable, { status, headers: respHeaders });
}

export default {
  async fetch(request, env) {
    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers: CORS_HEADERS });
    }

    const url = new URL(request.url);
    const stub = env.TUNNEL_HUB.get(env.TUNNEL_HUB.idFromName(HUB_INSTANCE_NAME));

    if (url.pathname === "/_tunnel/status" && request.method === "GET") {
      return stub.fetch(request);
    }

    if (url.pathname === "/_tunnel/connect") {
      if (request.headers.get("Upgrade")?.toLowerCase() !== "websocket") {
        return jsonError(426, "upgrade_required", "expected WebSocket upgrade");
      }
      if (!env.TUNNEL_SECRET) {
        return jsonError(500, "misconfigured", "TUNNEL_SECRET is not configured on Worker");
      }
      const authorized = await verifyBearerSecret(
        request.headers.get("Authorization"),
        env.TUNNEL_SECRET
      );
      if (!authorized) {
        return jsonError(401, "unauthorized", "invalid tunnel secret");
      }
      return stub.fetch(request);
    }

    return stub.fetch(request);
  },
};

export class TunnelHub extends DurableObject {
  constructor(ctx, env) {
    super(ctx, env);
    this.streams = new Map();
    this.ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  getActiveHostSocket() {
    const sockets = this.ctx.getWebSockets("host");
    if (sockets.length === 0) {
      return null;
    }
    return sockets[sockets.length - 1];
  }

  abortStreamsForSocket(ws, reason) {
    for (const [reqKey, entry] of this.streams.entries()) {
      if (entry.ws !== ws) continue;
      this.cleanupStream(reqKey, entry, new Error(reason));
    }
  }

  armStreamTimer(reqKey, entry, timeoutMs, message) {
    if (entry.timer) {
      clearTimeout(entry.timer);
    }
    entry.timer = setTimeout(() => {
      if (!this.streams.has(reqKey)) {
        return;
      }
      this.sendCancelSafe(entry.ws, entry.reqId);
      this.cleanupStream(reqKey, entry, new Error(message));
    }, timeoutMs);
  }

  sendCancelSafe(ws, reqId) {
    try {
      ws.send(buildDataFrame(FRAME_REQ_CANCEL, reqId, null));
    } catch {
      // Host socket already disconnected.
    }
  }

  cleanupStream(reqKey, entry, err) {
    this.streams.delete(reqKey);
    if (entry.timer) {
      clearTimeout(entry.timer);
      entry.timer = null;
    }
    if (entry.abortSignal && entry.onClientAbort) {
      entry.abortSignal.removeEventListener("abort", entry.onClientAbort);
      entry.abortSignal = null;
      entry.onClientAbort = null;
    }
    if (!entry.headerResolved) {
      entry.headerResolved = true;
      entry.rejectHeader(err || new Error("tunnel stream closed"));
      return;
    }
    if (!entry.bodyClosed) {
      entry.bodyClosed = true;
      try {
        if (err) {
          entry.controller.error(err);
        } else {
          entry.controller.close();
        }
      } catch {
        // Stream already closed by consumer.
      }
    }
  }

  async fetch(request) {
    const url = new URL(request.url);
    const internalResp = this.handleInternalRoute(url);
    if (internalResp) {
      return internalResp;
    }
    return this.proxyTunnelRequest(request, url);
  }

  handleInternalRoute(url) {
    if (url.pathname === "/_tunnel/status") {
      const hostOnline = this.getActiveHostSocket() !== null;
      return new Response(
        JSON.stringify({ ok: true, service: "Harness2000 Bridge", host_online: hostOnline }),
        {
          status: 200,
          headers: { "Content-Type": "application/json; charset=utf-8", ...CORS_HEADERS },
        }
      );
    }

    if (url.pathname === "/_tunnel/connect") {
      const pair = new WebSocketPair();
      const [client, server] = Object.values(pair);

      for (const existing of this.ctx.getWebSockets("host")) {
        this.abortStreamsForSocket(existing, "host tunnel reconnected");
        try {
          existing.close(1012, "replaced by newer host connection");
        } catch {
          // Ignore stale socket close errors.
        }
      }

      this.ctx.acceptWebSocket(server, ["host"]);
      return new Response(null, { status: 101, webSocket: client });
    }

    return null;
  }

  async proxyTunnelRequest(request, url) {
    const hostWs = this.getActiveHostSocket();
    if (!hostWs) {
      if (wantsHtmlFallback(request, url)) {
        return offlineHtmlResponse();
      }
      return jsonError(503, "host_offline", "Harness2000 host is currently offline");
    }

    const reqId = new Uint8Array(REQ_ID_LEN);
    crypto.getRandomValues(reqId);
    const reqKey = bytesToHex(reqId);

    const entry = {
      reqId,
      ws: hostWs,
      controller: null,
      headerResolved: false,
      bodyClosed: false,
      resolveHeader: null,
      rejectHeader: null,
      timer: null,
      cancelledByClient: false,
      abortSignal: request.signal || null,
      onClientAbort: null,
    };

    const headerPromise = new Promise((resolve, reject) => {
      entry.resolveHeader = resolve;
      entry.rejectHeader = reject;
    });

    const cancelFromClient = () => {
      if (entry.cancelledByClient) return;
      entry.cancelledByClient = true;
      entry.bodyClosed = true;
      if (this.streams.has(reqKey)) {
        this.sendCancelSafe(hostWs, reqId);
        this.cleanupStream(reqKey, entry, new Error("client disconnected"));
      }
    };

    if (entry.abortSignal) {
      if (entry.abortSignal.aborted) {
        return jsonError(499, "client_closed", "client aborted request");
      }
      entry.onClientAbort = cancelFromClient;
      entry.abortSignal.addEventListener("abort", cancelFromClient, { once: true });
    }

    const readable = new ReadableStream({
      start(controller) {
        entry.controller = controller;
      },
      cancel: cancelFromClient,
    });

    this.armStreamTimer(reqKey, entry, OPEN_HEADER_TIMEOUT_MS, "upstream response header timeout");
    this.streams.set(reqKey, entry);

    const meta = {
      method: request.method,
      path: url.pathname + url.search,
      client_ip: request.headers.get("CF-Connecting-IP") || "",
      headers: extractForwardHeaders(request.headers),
    };

    try {
      hostWs.send(buildReqOpenFrame(reqId, meta));
    } catch (err) {
      this.cleanupStream(reqKey, entry, err);
      if (wantsHtmlFallback(request, url)) {
        return offlineHtmlResponse();
      }
      return jsonError(503, "host_offline", "Harness2000 host tunnel disconnected");
    }

    const bodyPump = this.forwardRequestBody(request, hostWs, reqId, reqKey, entry);

    let openMeta;
    try {
      openMeta = await headerPromise;
    } catch (err) {
      await bodyPump.catch(() => {});
      const msg = err instanceof Error ? err.message : "tunnel transport failed";
      const status = msg.includes("timeout") ? 504 : 502;
      return jsonError(status, "bad_gateway", msg);
    }

    return buildProxyResponse(readable, openMeta);
  }

  async forwardRequestBody(request, hostWs, reqId, reqKey, entry) {
    if (!request.body) {
      try {
        hostWs.send(buildDataFrame(FRAME_REQ_END, reqId, null));
      } catch (err) {
        if (this.streams.has(reqKey)) {
          this.cleanupStream(reqKey, entry, err instanceof Error ? err : new Error("host socket write failed"));
        }
      }
      return;
    }

    const reader = request.body.getReader();
    try {
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        if (entry.cancelledByClient || !this.streams.has(reqKey)) {
          return;
        }
        for (let offset = 0; offset < value.byteLength; offset += MAX_CHUNK_BYTES) {
          const end = Math.min(offset + MAX_CHUNK_BYTES, value.byteLength);
          const slice = value.subarray(offset, end);
          hostWs.send(buildDataFrame(FRAME_REQ_BODY, reqId, slice));
        }
      }
      if (!entry.cancelledByClient && this.streams.has(reqKey)) {
        hostWs.send(buildDataFrame(FRAME_REQ_END, reqId, null));
      }
    } catch (err) {
      if (this.streams.has(reqKey)) {
        this.cleanupStream(reqKey, entry, err instanceof Error ? err : new Error("request body read error"));
      }
    } finally {
      reader.releaseLock();
    }
  }

  async webSocketMessage(ws, message) {
    if (typeof message === "string") {
      return;
    }

    const bytes = new Uint8Array(message);
    if (bytes.byteLength < 1) {
      return;
    }

    const frameType = bytes[0];
    if (frameType === FRAME_PING) {
      const pong = new Uint8Array(bytes.byteLength);
      pong.set(bytes);
      pong[0] = FRAME_PONG;
      try {
        ws.send(pong);
      } catch {
        // Socket closed.
      }
      return;
    }
    if (frameType === FRAME_PONG) {
      return;
    }

    if (bytes.byteLength < 1 + REQ_ID_LEN) {
      return;
    }

    const reqKey = bytesToHex(bytes.subarray(1, 1 + REQ_ID_LEN));
    const entry = this.streams.get(reqKey);
    if (!entry) {
      return;
    }

    if (frameType === FRAME_RES_OPEN) {
      if (bytes.byteLength < 1 + REQ_ID_LEN + 2) {
        this.cleanupStream(reqKey, entry, new Error("malformed RES_OPEN frame"));
        return;
      }
      this.armStreamTimer(reqKey, entry, STREAM_IDLE_TIMEOUT_MS, "upstream stream idle timeout");
      const status = new DataView(bytes.buffer, bytes.byteOffset + 1 + REQ_ID_LEN, 2).getUint16(0, false);
      let headers = [];
      const headerSlice = bytes.subarray(1 + REQ_ID_LEN + 2);
      if (headerSlice.byteLength > 0) {
        try {
          headers = JSON.parse(textDecoder.decode(headerSlice));
        } catch {
          headers = [];
        }
      }
      if (!entry.headerResolved) {
        entry.headerResolved = true;
        entry.resolveHeader({ status, headers });
      }
      return;
    }

    if (frameType === FRAME_RES_BODY) {
      if (entry.bodyClosed || !entry.controller) {
        return;
      }
      this.armStreamTimer(reqKey, entry, STREAM_IDLE_TIMEOUT_MS, "upstream stream idle timeout");
      const payload = bytes.slice(1 + REQ_ID_LEN);
      if (payload.byteLength > 0) {
        try {
          entry.controller.enqueue(payload);
        } catch {
          this.sendCancelSafe(entry.ws, entry.reqId);
          this.cleanupStream(reqKey, entry, null);
        }
      }
      return;
    }

    if (frameType === FRAME_RES_END) {
      this.cleanupStream(reqKey, entry, null);
      return;
    }

    if (frameType === FRAME_RES_ERR) {
      const errMsg = textDecoder.decode(bytes.subarray(1 + REQ_ID_LEN)) || "upstream tunnel error";
      this.cleanupStream(reqKey, entry, new Error(errMsg));
    }
  }

  async webSocketClose(ws) {
    this.abortStreamsForSocket(ws, "host tunnel disconnected");
  }

  async webSocketError(ws) {
    this.abortStreamsForSocket(ws, "host tunnel socket error");
  }
}
