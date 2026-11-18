use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, HttpBody},
    http::{HeaderName, HeaderValue, Method, Request, Uri},
    Router,
};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use tower::ServiceExt;

use crate::remote::{RemoteManager, TunnelDesiredConfig, TunnelRequest};

pub const FRAME_REQ_OPEN: u8 = 0x01;
pub const FRAME_REQ_BODY: u8 = 0x02;
pub const FRAME_REQ_END: u8 = 0x03;
pub const FRAME_REQ_CANCEL: u8 = 0x04;

pub const FRAME_RES_OPEN: u8 = 0x11;
pub const FRAME_RES_BODY: u8 = 0x12;
pub const FRAME_RES_END: u8 = 0x13;
pub const FRAME_RES_ERR: u8 = 0x14;

pub const FRAME_PING: u8 = 0x20;
pub const FRAME_PONG: u8 = 0x21;

pub const REQ_ID_LEN: usize = 16;
pub const MAX_RES_BODY_CHUNK_BYTES: usize = 16 * 1024;
pub const MAX_REQ_BODY_BYTES: usize = 64 * 1024 * 1024;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
const IDLE_TIMEOUT: Duration = Duration::from_secs(65);
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(15);
const STABLE_CONNECTION_THRESHOLD: Duration = Duration::from_secs(10);
const WS_OUT_HIGH_CAPACITY: usize = 1024;
const WS_OUT_LOW_CAPACITY: usize = 256;
const HIGH_PRIORITY_MAX_CONTENT_LENGTH: u64 = 32 * 1024;
const HIGH_PRIORITY_BURST_LIMIT: usize = 8;

#[derive(Clone)]
struct TunnelOut {
    high_tx: mpsc::Sender<Message>,
    low_tx: mpsc::Sender<Message>,
}

/// Metadata sent in `FRAME_REQ_OPEN` by the Cloudflare Worker bridge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TunnelRequestMeta {
    pub method: String,
    pub path: String,
    #[serde(default)]
    pub client_ip: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
}

struct ActiveTunnelRequest {
    body_tx: Option<mpsc::UnboundedSender<Result<Bytes, std::io::Error>>>,
    total_body_bytes: usize,
    cancel_tx: watch::Sender<bool>,
}

type ActiveRequestsMap = Arc<Mutex<HashMap<[u8; REQ_ID_LEN], ActiveTunnelRequest>>>;

/// Spawns the background WebSocket tunnel worker that reacts to configuration changes and reconnects automatically.
pub fn spawn_tunnel_worker(remote: Arc<RemoteManager>, router: Router) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut desired_rx = remote.subscribe_desired();
        let mut backoff = BACKOFF_MIN;

        loop {
            let desired = desired_rx.borrow_and_update().clone();
            if !desired.enabled {
                remote.set_runtime_status(false, None);
                backoff = BACKOFF_MIN;
                if desired_rx.changed().await.is_err() {
                    break;
                }
                continue;
            }

            if desired.url.is_empty() || desired.secret.is_empty() {
                remote.set_runtime_status(
                    false,
                    Some("Tunnel URL and secret must be configured".to_string()),
                );
                backoff = BACKOFF_MIN;
                if desired_rx.changed().await.is_err() {
                    break;
                }
                continue;
            }

            let ws_url = match build_ws_url(&desired.url) {
                Ok(url) => url,
                Err(err) => {
                    tracing::warn!(error = %err, "Invalid tunnel URL");
                    remote.set_runtime_status(false, Some(err));
                    backoff = BACKOFF_MIN;
                    if desired_rx.changed().await.is_err() {
                        break;
                    }
                    continue;
                }
            };

            tracing::info!(ws_url = %ws_url, "Connecting to remote tunnel bridge");
            let session_start = Instant::now();
            let outcome = run_tunnel_session(
                &ws_url,
                &desired,
                &remote,
                &router,
                &mut desired_rx,
            )
            .await;

            match outcome {
                SessionOutcome::ConfigChanged => {
                    remote.set_runtime_status(false, None);
                    backoff = BACKOFF_MIN;
                }
                SessionOutcome::ChannelClosed => {
                    remote.set_runtime_status(false, None);
                    break;
                }
                SessionOutcome::Disconnected {
                    was_connected,
                    error,
                } => {
                    if was_connected && session_start.elapsed() >= STABLE_CONNECTION_THRESHOLD {
                        backoff = BACKOFF_MIN;
                    }
                    if let Some(ref err_msg) = error {
                        tracing::warn!(
                            error = %err_msg,
                            retry_in_secs = backoff.as_secs(),
                            "Remote tunnel disconnected"
                        );
                    } else {
                        tracing::info!(
                            retry_in_secs = backoff.as_secs(),
                            "Remote tunnel connection closed"
                        );
                    }
                    remote.set_runtime_status(false, error);

                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {
                            backoff = (backoff * 2).min(BACKOFF_MAX);
                        }
                        changed = desired_rx.changed() => {
                            if changed.is_err() {
                                break;
                            }
                            backoff = BACKOFF_MIN;
                        }
                    }
                }
            }
        }
    })
}

enum SessionOutcome {
    ConfigChanged,
    ChannelClosed,
    Disconnected {
        was_connected: bool,
        error: Option<String>,
    },
}

async fn run_tunnel_session(
    ws_url: &str,
    desired: &TunnelDesiredConfig,
    remote: &Arc<RemoteManager>,
    router: &Router,
    desired_rx: &mut watch::Receiver<TunnelDesiredConfig>,
) -> SessionOutcome {
    let mut request = match ws_url.into_client_request() {
        Ok(req) => req,
        Err(err) => {
            return SessionOutcome::Disconnected {
                was_connected: false,
                error: Some(format!("Failed to build WebSocket request: {err}")),
            };
        }
    };

    let auth_header_value = format!("Bearer {}", desired.secret);
    match HeaderValue::from_str(&auth_header_value) {
        Ok(val) => {
            request
                .headers_mut()
                .insert(axum::http::header::AUTHORIZATION, val);
        }
        Err(err) => {
            return SessionOutcome::Disconnected {
                was_connected: false,
                error: Some(format!("Invalid tunnel secret header: {err}")),
            };
        }
    }

    let ws_stream = tokio::select! {
        res = tokio_tungstenite::connect_async(request) => {
            match res {
                Ok((stream, _)) => stream,
                Err(err) => {
                    return SessionOutcome::Disconnected {
                        was_connected: false,
                        error: Some(format!("WebSocket connect failed: {err}")),
                    };
                }
            }
        }
        changed = desired_rx.changed() => {
            return match changed {
                Ok(()) => SessionOutcome::ConfigChanged,
                Err(_) => SessionOutcome::ChannelClosed,
            };
        }
    };

    remote.set_runtime_status(true, None);
    tracing::info!(ws_url = %ws_url, "Remote tunnel connected");

    let (ws_sink, mut ws_read) = ws_stream.split();
    let (high_tx, high_rx) = mpsc::channel::<Message>(WS_OUT_HIGH_CAPACITY);
    let (low_tx, low_rx) = mpsc::channel::<Message>(WS_OUT_LOW_CAPACITY);
    let ws_out = TunnelOut { high_tx, low_tx };
    let active_reqs: ActiveRequestsMap = Arc::new(Mutex::new(HashMap::new()));

    let writer_handle = tokio::spawn(run_ws_writer(ws_sink, high_rx, low_rx));

    let mut heartbeat = tokio::time::interval(HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;

    let mut last_rx = Instant::now();
    let mut exit_error: Option<String> = None;
    let mut config_changed = false;
    let mut channel_closed = false;

    loop {
        tokio::select! {
            maybe_msg = ws_read.next() => {
                match maybe_msg {
                    Some(Ok(Message::Binary(data))) => {
                        last_rx = Instant::now();
                        if let Err(err) = handle_binary_frame(&data, &active_reqs, &ws_out, router).await {
                            tracing::warn!(error = %err, "Tunnel frame handling error");
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        last_rx = Instant::now();
                        let _ = ws_out.high_tx.send(Message::Pong(payload)).await;
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Text(txt))) => {
                        last_rx = Instant::now();
                        if txt.eq_ignore_ascii_case("ping") {
                            let _ = ws_out.high_tx.send(Message::Text("pong".to_string())).await;
                        }
                    }
                    Some(Ok(Message::Close(frame))) => {
                        exit_error = frame.map(|f| format!("Bridge closed connection ({}): {}", f.code, f.reason));
                        break;
                    }
                    Some(Ok(Message::Frame(_))) => {}
                    Some(Err(err)) => {
                        exit_error = Some(format!("WebSocket read error: {err}"));
                        break;
                    }
                    None => {
                        exit_error = Some("WebSocket stream ended".to_string());
                        break;
                    }
                }
            }
            _ = heartbeat.tick() => {
                if last_rx.elapsed() > IDLE_TIMEOUT {
                    exit_error = Some("WebSocket tunnel idle timeout (65s)".to_string());
                    break;
                }
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64;
                let ping_frame = encode_ping(&ts.to_be_bytes());
                if ws_out.high_tx.send(Message::Binary(ping_frame)).await.is_err() {
                    exit_error = Some("WebSocket outbound channel closed".to_string());
                    break;
                }
            }
            changed = desired_rx.changed() => {
                match changed {
                    Ok(()) => {
                        config_changed = true;
                    }
                    Err(_) => {
                        channel_closed = true;
                    }
                }
                break;
            }
        }
    }

    cancel_all_active_requests(&active_reqs);
    drop(ws_out);
    writer_handle.abort();

    if channel_closed {
        SessionOutcome::ChannelClosed
    } else if config_changed {
        SessionOutcome::ConfigChanged
    } else {
        SessionOutcome::Disconnected {
            was_connected: true,
            error: exit_error,
        }
    }
}

async fn run_ws_writer<S, E>(
    mut ws_sink: S,
    mut high_rx: mpsc::Receiver<Message>,
    mut low_rx: mpsc::Receiver<Message>,
) where
    S: futures::Sink<Message, Error = E> + Unpin,
{
    let mut high_streak: usize = 0;
    let mut high_closed = false;
    let mut low_closed = false;

    loop {
        if high_streak >= HIGH_PRIORITY_BURST_LIMIT {
            high_streak = 0;
            if !low_closed {
                match low_rx.try_recv() {
                    Ok(msg) => {
                        if ws_sink.send(msg).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        low_closed = true;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => {}
                }
            }
        }

        if high_closed && low_closed {
            break;
        }

        let next_msg = tokio::select! {
            biased;
            maybe_high = high_rx.recv(), if !high_closed => {
                match maybe_high {
                    Some(msg) => {
                        high_streak += 1;
                        Some(msg)
                    }
                    None => {
                        high_closed = true;
                        None
                    }
                }
            }
            maybe_low = low_rx.recv(), if !low_closed => {
                match maybe_low {
                    Some(msg) => {
                        high_streak = 0;
                        Some(msg)
                    }
                    None => {
                        low_closed = true;
                        None
                    }
                }
            }
        };

        if let Some(msg) = next_msg {
            if ws_sink.send(msg).await.is_err() {
                break;
            }
        }
    }

    let _ = ws_sink.close().await;
}

async fn handle_binary_frame(
    data: &[u8],
    active_reqs: &ActiveRequestsMap,
    ws_out: &TunnelOut,
    router: &Router,
) -> Result<(), String> {
    let Some(&opcode) = data.first() else {
        return Err("Empty binary frame".to_string());
    };

    match opcode {
        FRAME_PING => {
            let pong = encode_pong(&data[1..]);
            let _ = ws_out.high_tx.send(Message::Binary(pong)).await;
            Ok(())
        }
        FRAME_PONG => Ok(()),
        FRAME_REQ_OPEN => {
            let (req_id, meta) = decode_req_open(data)?;
            spawn_proxied_request(req_id, meta, active_reqs, ws_out, router).await;
            Ok(())
        }
        FRAME_REQ_BODY => {
            let req_id = decode_req_id(data)?;
            let chunk = &data[1 + REQ_ID_LEN..];

            let overflow_tx = {
                let mut guard = active_reqs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let Some(entry) = guard.get_mut(&req_id) else {
                    return Ok(());
                };
                let next_total = entry.total_body_bytes.saturating_add(chunk.len());
                if next_total > MAX_REQ_BODY_BYTES {
                    let removed = guard.remove(&req_id);
                    removed.map(|r| r.cancel_tx)
                } else {
                    entry.total_body_bytes = next_total;
                    if let Some(ref tx) = entry.body_tx {
                        let _ = tx.send(Ok(Bytes::copy_from_slice(chunk)));
                    }
                    None
                }
            };

            if let Some(cancel_tx) = overflow_tx {
                let _ = cancel_tx.send(true);
                let err_frame = encode_res_err(&req_id, "Request body exceeds 64 MiB limit");
                let _ = ws_out.high_tx.send(Message::Binary(err_frame)).await;
            }
            Ok(())
        }
        FRAME_REQ_END => {
            let req_id = decode_req_id(data)?;
            let mut guard = active_reqs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = guard.get_mut(&req_id) {
                entry.body_tx = None;
            }
            Ok(())
        }
        FRAME_REQ_CANCEL => {
            let req_id = decode_req_id(data)?;
            let removed = {
                let mut guard = active_reqs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&req_id)
            };
            if let Some(entry) = removed {
                let _ = entry.cancel_tx.send(true);
            }
            Ok(())
        }
        other => Err(format!("Unknown tunnel frame opcode: 0x{other:02x}")),
    }
}

async fn spawn_proxied_request(
    req_id: [u8; REQ_ID_LEN],
    meta: TunnelRequestMeta,
    active_reqs: &ActiveRequestsMap,
    ws_out: &TunnelOut,
    router: &Router,
) {
    let method = match Method::from_bytes(meta.method.as_bytes()) {
        Ok(m) => m,
        Err(err) => {
            let frame = encode_res_err(&req_id, &format!("Invalid HTTP method: {err}"));
            let _ = ws_out.high_tx.send(Message::Binary(frame)).await;
            return;
        }
    };

    let raw_path = if meta.path.is_empty() {
        "/"
    } else {
        meta.path.as_str()
    };
    let uri = match raw_path.parse::<Uri>() {
        Ok(u) => u,
        Err(err) => {
            let frame = encode_res_err(&req_id, &format!("Invalid request path: {err}"));
            let _ = ws_out.high_tx.send(Message::Binary(frame)).await;
            return;
        }
    };

    let (body_tx, mut body_rx) = mpsc::unbounded_channel::<Result<Bytes, std::io::Error>>();
    let (cancel_tx, mut cancel_rx) = watch::channel(false);

    let body_stream = async_stream::stream! {
        while let Some(chunk) = body_rx.recv().await {
            yield chunk;
        }
    };

    let mut req_builder = Request::builder().method(method).uri(uri);
    {
        let headers_map = req_builder.headers_mut();
        if let Some(map) = headers_map {
            for (k, v) in &meta.headers {
                if is_hop_by_hop_header(k) {
                    continue;
                }
                if let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(k.as_bytes()),
                    HeaderValue::from_bytes(v.as_bytes()),
                ) {
                    map.append(name, value);
                }
            }
        }
    }

    let mut req = match req_builder.body(Body::from_stream(body_stream)) {
        Ok(r) => r,
        Err(err) => {
            let frame = encode_res_err(&req_id, &format!("Failed to build request: {err}"));
            let _ = ws_out.high_tx.send(Message::Binary(frame)).await;
            return;
        }
    };
    req.extensions_mut().insert(TunnelRequest {
        client_ip: meta.client_ip,
    });

    {
        let mut guard = active_reqs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(prev) = guard.insert(
            req_id,
            ActiveTunnelRequest {
                body_tx: Some(body_tx),
                total_body_bytes: 0,
                cancel_tx,
            },
        ) {
            let _ = prev.cancel_tx.send(true);
        }
    }

    let router = router.clone();
    let ws_out = ws_out.clone();
    let active_reqs = Arc::clone(active_reqs);

    tokio::spawn(async move {
        let response = tokio::select! {
            _ = wait_for_cancel(&mut cancel_rx) => {
                remove_active_request(&active_reqs, &req_id);
                return;
            }
            res = router.oneshot(req) => {
                match res {
                    Ok(resp) => resp,
                    Err(infallible) => match infallible {},
                }
            }
        };

        let status = response.status().as_u16();
        let use_high_priority = is_high_priority_response(response.headers(), response.body());
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter(|(name, _)| !is_hop_by_hop_header(name.as_str()))
            .map(|(name, value)| {
                (
                    name.as_str().to_string(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect();

        // Invariant: FRAME_RES_OPEN, all FRAME_RES_BODY chunks, and FRAME_RES_END
        // for a single request MUST traverse the exact same lane (high_tx OR low_tx)
        // so frames for a given req_id can never reorder relative to each other.
        let resp_tx = if use_high_priority {
            &ws_out.high_tx
        } else {
            &ws_out.low_tx
        };

        match encode_res_open(&req_id, status, &headers) {
            Ok(open_frame) => {
                if resp_tx.send(Message::Binary(open_frame)).await.is_err() {
                    remove_active_request(&active_reqs, &req_id);
                    return;
                }
            }
            Err(err) => {
                let frame = encode_res_err(&req_id, &format!("Failed to serialize response headers: {err}"));
                let _ = ws_out.high_tx.send(Message::Binary(frame)).await;
                remove_active_request(&active_reqs, &req_id);
                return;
            }
        }

        let mut body = response.into_body();
        loop {
            tokio::select! {
                _ = wait_for_cancel(&mut cancel_rx) => {
                    break;
                }
                maybe_frame = body.frame() => {
                    match maybe_frame {
                        Some(Ok(frame)) => {
                            if let Some(data) = frame.data_ref() {
                                if !data.is_empty() {
                                    for chunk in data.chunks(MAX_RES_BODY_CHUNK_BYTES) {
                                        let body_frame = encode_res_body(&req_id, chunk);
                                        if resp_tx.send(Message::Binary(body_frame)).await.is_err() {
                                            remove_active_request(&active_reqs, &req_id);
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                        Some(Err(err)) => {
                            let err_frame = encode_res_err(&req_id, &format!("Response stream error: {err}"));
                            let _ = ws_out.high_tx.send(Message::Binary(err_frame)).await;
                            break;
                        }
                        None => {
                            let end_frame = encode_res_end(&req_id);
                            let _ = resp_tx.send(Message::Binary(end_frame)).await;
                            break;
                        }
                    }
                }
            }
        }

        remove_active_request(&active_reqs, &req_id);
    });
}

fn is_high_priority_response(headers: &axum::http::HeaderMap, body: &Body) -> bool {
    if let Some(content_type) = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = content_type.trim_start();
        if trimmed
            .get(.."text/event-stream".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("text/event-stream"))
        {
            return true;
        }
    }

    if let Some(content_length) = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        return content_length <= HIGH_PRIORITY_MAX_CONTENT_LENGTH;
    }

    if let Some(exact_len) = body.size_hint().exact() {
        return exact_len <= HIGH_PRIORITY_MAX_CONTENT_LENGTH;
    }

    false
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn remove_active_request(active_reqs: &ActiveRequestsMap, req_id: &[u8; REQ_ID_LEN]) {
    let mut guard = active_reqs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.remove(req_id);
}

fn cancel_all_active_requests(active_reqs: &ActiveRequestsMap) {
    let mut guard = active_reqs
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for (_, entry) in guard.drain() {
        let _ = entry.cancel_tx.send(true);
    }
}

fn is_hop_by_hop_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "host"
            | "content-length"
    )
}

/// Converts an `http://` or `https://` tunnel bridge URL into `ws(s)://.../_tunnel/connect`.
pub fn build_ws_url(http_url: &str) -> Result<String, String> {
    let trimmed = http_url.trim();
    let mut parsed =
        url::Url::parse(trimmed).map_err(|err| format!("Invalid tunnel URL: {err}"))?;
    let target_scheme = match parsed.scheme() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        other => {
            return Err(format!(
                "Unsupported tunnel URL scheme '{other}' (expected http:// or https://)"
            ));
        }
    };
    parsed
        .set_scheme(target_scheme)
        .map_err(|_| "Failed to update WebSocket URL scheme".to_string())?;
    parsed.set_path("/_tunnel/connect");
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

pub fn decode_req_id(frame: &[u8]) -> Result<[u8; REQ_ID_LEN], String> {
    if frame.len() < 1 + REQ_ID_LEN {
        return Err(format!(
            "Frame too short ({} bytes) for request id",
            frame.len()
        ));
    }
    let mut req_id = [0u8; REQ_ID_LEN];
    req_id.copy_from_slice(&frame[1..1 + REQ_ID_LEN]);
    Ok(req_id)
}

#[cfg(test)]
pub fn encode_req_open(
    req_id: &[u8; REQ_ID_LEN],
    meta: &TunnelRequestMeta,
) -> Result<Vec<u8>, serde_json::Error> {
    let meta_bytes = serde_json::to_vec(meta)?;
    let meta_len = meta_bytes.len() as u32;
    let mut buf = Vec::with_capacity(1 + REQ_ID_LEN + 4 + meta_bytes.len());
    buf.push(FRAME_REQ_OPEN);
    buf.extend_from_slice(req_id);
    buf.extend_from_slice(&meta_len.to_be_bytes());
    buf.extend_from_slice(&meta_bytes);
    Ok(buf)
}

pub fn decode_req_open(frame: &[u8]) -> Result<([u8; REQ_ID_LEN], TunnelRequestMeta), String> {
    let header_len = 1 + REQ_ID_LEN + 4;
    if frame.len() < header_len {
        return Err(format!(
            "REQ_OPEN frame too short: {} bytes",
            frame.len()
        ));
    }
    if frame[0] != FRAME_REQ_OPEN {
        return Err(format!("Expected opcode 0x01, got 0x{:02x}", frame[0]));
    }
    let mut req_id = [0u8; REQ_ID_LEN];
    req_id.copy_from_slice(&frame[1..1 + REQ_ID_LEN]);
    let len_bytes: [u8; 4] = frame[1 + REQ_ID_LEN..header_len]
        .try_into()
        .map_err(|_| "Invalid meta length slice".to_string())?;
    let meta_len = u32::from_be_bytes(len_bytes) as usize;
    if frame.len() < header_len + meta_len {
        return Err(format!(
            "REQ_OPEN truncated: expected {} metadata bytes, got {}",
            meta_len,
            frame.len() - header_len
        ));
    }
    let meta: TunnelRequestMeta =
        serde_json::from_slice(&frame[header_len..header_len + meta_len])
            .map_err(|err| format!("Invalid REQ_OPEN metadata JSON: {err}"))?;
    Ok((req_id, meta))
}

pub fn encode_res_open(
    req_id: &[u8; REQ_ID_LEN],
    status: u16,
    headers: &[(String, String)],
) -> Result<Vec<u8>, serde_json::Error> {
    let headers_bytes = serde_json::to_vec(headers)?;
    let mut buf = Vec::with_capacity(1 + REQ_ID_LEN + 2 + headers_bytes.len());
    buf.push(FRAME_RES_OPEN);
    buf.extend_from_slice(req_id);
    buf.extend_from_slice(&status.to_be_bytes());
    buf.extend_from_slice(&headers_bytes);
    Ok(buf)
}

#[cfg(test)]
#[derive(Debug)]
pub struct DecodedResOpen {
    pub req_id: [u8; REQ_ID_LEN],
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

#[cfg(test)]
pub fn decode_res_open(frame: &[u8]) -> Result<DecodedResOpen, String> {
    let header_len = 1 + REQ_ID_LEN + 2;
    if frame.len() < header_len {
        return Err(format!(
            "RES_OPEN frame too short: {} bytes",
            frame.len()
        ));
    }
    if frame[0] != FRAME_RES_OPEN {
        return Err(format!("Expected opcode 0x11, got 0x{:02x}", frame[0]));
    }
    let mut req_id = [0u8; REQ_ID_LEN];
    req_id.copy_from_slice(&frame[1..1 + REQ_ID_LEN]);
    let status_bytes: [u8; 2] = frame[1 + REQ_ID_LEN..header_len]
        .try_into()
        .map_err(|_| "Invalid status slice".to_string())?;
    let status = u16::from_be_bytes(status_bytes);
    let headers: Vec<(String, String)> = serde_json::from_slice(&frame[header_len..])
        .map_err(|err| format!("Invalid RES_OPEN headers JSON: {err}"))?;
    Ok(DecodedResOpen {
        req_id,
        status,
        headers,
    })
}

pub fn encode_res_body(req_id: &[u8; REQ_ID_LEN], chunk: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1 + REQ_ID_LEN + chunk.len());
    buf.push(FRAME_RES_BODY);
    buf.extend_from_slice(req_id);
    buf.extend_from_slice(chunk);
    buf
}

pub fn encode_res_end(req_id: &[u8; REQ_ID_LEN]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1 + REQ_ID_LEN);
    buf.push(FRAME_RES_END);
    buf.extend_from_slice(req_id);
    buf
}

pub fn encode_res_err(req_id: &[u8; REQ_ID_LEN], message: &str) -> Vec<u8> {
    let msg_bytes = message.as_bytes();
    let mut buf = Vec::with_capacity(1 + REQ_ID_LEN + msg_bytes.len());
    buf.push(FRAME_RES_ERR);
    buf.extend_from_slice(req_id);
    buf.extend_from_slice(msg_bytes);
    buf
}

pub fn encode_ping(payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1 + payload.len());
    buf.push(FRAME_PING);
    buf.extend_from_slice(payload);
    buf
}

pub fn encode_pong(payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1 + payload.len());
    buf.push(FRAME_PONG);
    buf.extend_from_slice(payload);
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_ws_urls_from_http_and_https() {
        assert_eq!(
            build_ws_url("https://harness2000.example.workers.dev").unwrap(),
            "wss://harness2000.example.workers.dev/_tunnel/connect"
        );
        assert_eq!(
            build_ws_url("https://harness2000.example.workers.dev/").unwrap(),
            "wss://harness2000.example.workers.dev/_tunnel/connect"
        );
        assert_eq!(
            build_ws_url("http://127.0.0.1:8787").unwrap(),
            "ws://127.0.0.1:8787/_tunnel/connect"
        );
        assert!(build_ws_url("ftp://bad.host").is_err());
        assert!(build_ws_url("not a url").is_err());
    }

    #[test]
    fn roundtrips_req_open_and_res_open_frames() {
        let req_id = [0x42u8; REQ_ID_LEN];
        let meta = TunnelRequestMeta {
            method: "POST".to_string(),
            path: "/api/chats/123/send?stream=1".to_string(),
            client_ip: "203.0.113.9".to_string(),
            headers: vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("cookie".to_string(), "h2k_session=abc".to_string()),
            ],
        };

        let encoded = encode_req_open(&req_id, &meta).expect("encode req open");
        assert_eq!(encoded[0], FRAME_REQ_OPEN);
        assert_eq!(&encoded[1..17], &req_id);
        let declared_len = u32::from_be_bytes(encoded[17..21].try_into().unwrap()) as usize;
        assert_eq!(encoded.len(), 21 + declared_len);

        let (decoded_id, decoded_meta) = decode_req_open(&encoded).expect("decode req open");
        assert_eq!(decoded_id, req_id);
        assert_eq!(decoded_meta, meta);

        let res_headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            ("set-cookie".to_string(), "h2k_session=xyz; HttpOnly".to_string()),
        ];
        let res_encoded = encode_res_open(&req_id, 201, &res_headers).expect("encode res open");
        assert_eq!(res_encoded[0], FRAME_RES_OPEN);
        let decoded_res = decode_res_open(&res_encoded).expect("decode res open");
        assert_eq!(decoded_res.req_id, req_id);
        assert_eq!(decoded_res.status, 201);
        assert_eq!(decoded_res.headers, res_headers);
    }

    #[test]
    fn encodes_body_end_err_ping_pong_and_rejects_truncated_frames() {
        let req_id = [0xABu8; REQ_ID_LEN];

        let body = encode_res_body(&req_id, b"hello");
        assert_eq!(body[0], FRAME_RES_BODY);
        assert_eq!(&body[1..17], &req_id);
        assert_eq!(&body[17..], b"hello");

        let end = encode_res_end(&req_id);
        assert_eq!(end.len(), 1 + REQ_ID_LEN);
        assert_eq!(end[0], FRAME_RES_END);
        assert_eq!(decode_req_id(&end).unwrap(), req_id);

        let err = encode_res_err(&req_id, "gateway failed");
        assert_eq!(err[0], FRAME_RES_ERR);
        assert_eq!(&err[1..17], &req_id);
        assert_eq!(&err[17..], b"gateway failed");

        let ping = encode_ping(&[1, 2, 3]);
        assert_eq!(ping, vec![FRAME_PING, 1, 2, 3]);
        let pong = encode_pong(&[1, 2, 3]);
        assert_eq!(pong, vec![FRAME_PONG, 1, 2, 3]);

        assert!(decode_req_id(&[FRAME_REQ_END, 1, 2]).is_err());
        assert!(decode_req_open(&[FRAME_REQ_OPEN; 10]).is_err());
        assert!(decode_res_open(&[FRAME_RES_OPEN; 10]).is_err());
    }

    #[test]
    fn classifies_high_and_low_priority_responses() {
        use axum::http::{header, HeaderMap};

        let mut sse_headers = HeaderMap::new();
        sse_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream; charset=utf-8"),
        );
        let stream_body = Body::from_stream(futures::stream::empty::<Result<Bytes, std::io::Error>>());
        assert!(is_high_priority_response(&sse_headers, &stream_body));

        let mut upper_sse = HeaderMap::new();
        upper_sse.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("TEXT/EVENT-STREAM"),
        );
        let stream_body2 = Body::from_stream(futures::stream::empty::<Result<Bytes, std::io::Error>>());
        assert!(is_high_priority_response(&upper_sse, &stream_body2));

        let mut small_json_headers = HeaderMap::new();
        small_json_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        small_json_headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("32768"));
        assert!(is_high_priority_response(&small_json_headers, &Body::empty()));

        let mut large_json_headers = HeaderMap::new();
        large_json_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
        large_json_headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("32769"));
        assert!(!is_high_priority_response(&large_json_headers, &Body::empty()));

        let unknown_stream = Body::from_stream(futures::stream::empty::<Result<Bytes, std::io::Error>>());
        assert!(!is_high_priority_response(&HeaderMap::new(), &unknown_stream));

        assert!(is_high_priority_response(&HeaderMap::new(), &Body::from("ok")));
        assert!(!is_high_priority_response(
            &HeaderMap::new(),
            &Body::from(vec![0u8; 40_000])
        ));
    }

    #[tokio::test]
    async fn writer_prioritizes_high_lane_without_starving_low_lane() {
        let (high_tx, high_rx) = mpsc::channel::<Message>(32);
        let (low_tx, low_rx) = mpsc::channel::<Message>(32);

        for i in 0..20 {
            high_tx
                .send(Message::Text(format!("H{i}")))
                .await
                .unwrap();
        }
        for i in 0..5 {
            low_tx
                .send(Message::Text(format!("L{i}")))
                .await
                .unwrap();
        }
        drop(high_tx);
        drop(low_tx);

        let (out_tx, mut out_rx) = futures::channel::mpsc::unbounded::<Message>();
        run_ws_writer(out_tx, high_rx, low_rx).await;

        let mut sent = Vec::new();
        while let Some(msg) = out_rx.next().await {
            if let Message::Text(t) = msg {
                sent.push(t);
            }
        }

        let expected: Vec<String> = vec![
            "H0", "H1", "H2", "H3", "H4", "H5", "H6", "H7",
            "L0",
            "H8", "H9", "H10", "H11", "H12", "H13", "H14", "H15",
            "L1",
            "H16", "H17", "H18", "H19",
            "L2", "L3", "L4",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        assert_eq!(sent, expected);
    }
}
