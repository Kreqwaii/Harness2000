"""Offline and live HTTP/SSE stress test suite for Harness2000.

Runs against an isolated backend process and local mock OpenAI-compatible
provider by default, or against a running backend with --live. Writes fresh
results to TestLogs.txt in the project root on every run.
"""

import argparse
import http.server
import json
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TEST_LOG_PATH = os.path.join(ROOT, "TestLogs.txt")
DEFAULT_BACKEND_EXE = os.path.join(ROOT, "backend", "target", "debug", "harness2000.exe")
BACKEND_DIR = os.path.join(ROOT, "backend")

SECRET_API_KEY = "sk-harness-secret-key-9876543210"
EXPECTED_MASKED_KEY = "sk-h...3210"

# Constructed via ASCII escapes so source and logs contain zero literal Cyrillic.
CYRILLIC_SAMPLE = (
    "\u041f\u0440\u0438\u0432\u0435\u0442, \u043c\u0438\u0440! "
    "\u0422\u0435\u0441\u0442 \u0440\u0430\u0437\u0440\u044b\u0432\u0430 UTF-8."
)
EXPECTED_REASONING_TEXT = "Step 1: analyzing markdown.\nStep 2: verifying UTF-8 split."
EXPECTED_MARKDOWN_CYRILLIC = (
    "# Test Heading\n\n- **Bold** item and `inline_code`\n\n" + CYRILLIC_SAMPLE
)
EXPECTED_AUTO_TITLE = "Markdown UTF8 Demo"
CYRILLIC_RE = re.compile(r"[\u0400-\u04FF]")


class SuiteLogger:
    """Collects test results and writes a fresh TestLogs.txt on completion."""

    def __init__(self, log_path: str) -> None:
        self.log_path = log_path
        self.lines: list[str] = []
        self.results: list[tuple[str, bool, str]] = []
        self._lock = threading.Lock()

    def info(self, message: str) -> None:
        with self._lock:
            self.lines.append(message)
            print(message, flush=True)

    def check(self, name: str, ok: bool, detail: str = "") -> bool:
        tag = "PASS" if ok else "FAIL"
        line = f"[{tag}] {name}" + (f" - {detail}" if detail else "")
        with self._lock:
            self.results.append((name, ok, detail))
            self.lines.append(line)
            print(line, flush=True)
        return ok

    def flush_to_file(self) -> tuple[int, int]:
        passed = sum(1 for _, ok, _ in self.results if ok)
        failed = len(self.results) - passed
        summary = f"\nTOTAL: {passed} passed, {failed} failed"
        with self._lock:
            self.lines.append(summary)
            print(summary, flush=True)
            with open(self.log_path, "w", encoding="utf-8") as handle:
                handle.write("\n".join(self.lines) + "\n")
        return passed, failed


class MockProviderState:
    """Thread-safe request recorder shared across mock HTTP handler instances."""

    def __init__(self, expected_api_key: str) -> None:
        self.expected_api_key = expected_api_key
        self.lock = threading.Lock()
        self.chat_requests: list[dict] = []
        self.models_requests: int = 0
        self.active_single_slot_streams: int = 0

    def record_chat(self, headers: dict, body: dict) -> None:
        with self.lock:
            self.chat_requests.append({"headers": headers, "body": body, "ts": time.perf_counter()})

    def enter_single_slot_stream(self) -> None:
        with self.lock:
            self.active_single_slot_streams += 1

    def exit_single_slot_stream(self) -> None:
        with self.lock:
            self.active_single_slot_streams = max(0, self.active_single_slot_streams - 1)

    def has_active_single_slot_stream(self) -> bool:
        with self.lock:
            return self.active_single_slot_streams > 0

    def snapshot_chats(self) -> list[dict]:
        with self.lock:
            return list(self.chat_requests)

    def increment_models(self) -> None:
        with self.lock:
            self.models_requests += 1


class ThreadingMockHTTPServer(http.server.ThreadingHTTPServer):
    """Threaded mock OpenAI server carrying shared state."""

    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, server_address, RequestHandlerClass, state: MockProviderState):
        self.state = state
        super().__init__(server_address, RequestHandlerClass)


def _sse_chunk_bytes(delta: dict, finish_reason: str | None = None) -> bytes:
    payload = {
        "id": "chatcmpl-mock",
        "object": "chat.completion.chunk",
        "choices": [
            {
                "index": 0,
                "delta": delta,
                "finish_reason": finish_reason,
            }
        ],
    }
    return f"data: {json.dumps(payload, ensure_ascii=False)}\n\n".encode("utf-8")


class MockOpenAIHandler(http.server.BaseHTTPRequestHandler):
    """Handles /v1/models and /v1/chat/completions with deterministic edge cases."""

    protocol_version = "HTTP/1.0"

    def log_message(self, format: str, *args) -> None:
        # Silence default stderr access logs so console output stays clean.
        return

    def _send_json(self, status: int, payload: dict) -> None:
        raw = json.dumps(payload).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(raw)
        self.wfile.flush()

    def _check_auth(self) -> bool:
        auth = self.headers.get("Authorization", "")
        expected = f"Bearer {self.server.state.expected_api_key}"
        if auth != expected:
            self._send_json(401, {"error": {"message": "Unauthorized mock key"}})
            return False
        return True

    def do_GET(self) -> None:
        if self.path.rstrip("/") in ("/v1/models", "/models"):
            if not self._check_auth():
                return
            self.server.state.increment_models()
            # Unsorted and with duplicate entry to verify deduplication and sorting.
            self._send_json(
                200,
                {
                    "object": "list",
                    "data": [
                        {"id": "mock-reasoner-v1", "object": "model"},
                        {"id": "mock-fast-v1", "object": "model"},
                        {"id": "mock-alpha-v1", "object": "model"},
                        {"id": "mock-fast-v1", "object": "model"},
                    ],
                },
            )
            return
        self._send_json(404, {"error": {"message": f"Unknown GET path: {self.path}"}})

    def do_POST(self) -> None:
        if self.path.rstrip("/") not in ("/v1/chat/completions", "/chat/completions"):
            self._send_json(404, {"error": {"message": f"Unknown POST path: {self.path}"}})
            return
        if not self._check_auth():
            return

        length = int(self.headers.get("Content-Length", "0"))
        raw_body = self.rfile.read(length) if length > 0 else b"{}"
        body = json.loads(raw_body.decode("utf-8"))
        headers_dict = {k.lower(): v for k, v in self.headers.items()}
        self.server.state.record_chat(headers_dict, body)

        messages = body.get("messages") or []
        last_user = ""
        for msg in reversed(messages):
            if msg.get("role") == "user":
                last_user = str(msg.get("content", ""))
                break

        if not body.get("stream", False):
            if "[CASE:PARALLEL_429_FALLBACK]" in last_user and self.server.state.has_active_single_slot_stream():
                self._send_json(429, {"error": {"message": "Concurrent request limit reached while streaming"}})
                return

            if "[CASE:PARALLEL_SLOW_TITLE]" in last_user:
                time.sleep(0.60)

            max_tok = body.get("max_tokens")
            if max_tok is None:
                max_tok = body.get("max_completion_tokens")
            model_name = str(body.get("model", ""))
            if model_name.startswith("mock-reasoner") and max_tok is not None and int(max_tok) < 256:
                self._send_json(
                    200,
                    {
                        "id": "chatcmpl-title-truncated",
                        "object": "chat.completion",
                        "choices": [
                            {
                                "index": 0,
                                "message": {
                                    "role": "assistant",
                                    "content": "",
                                    "reasoning_content": "Thinking budget consumed small max_tokens cap.",
                                },
                                "finish_reason": "length",
                            }
                        ],
                    },
                )
                return

            self._send_json(
                200,
                {
                    "id": "chatcmpl-title",
                    "object": "chat.completion",
                    "choices": [
                        {
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": f'"{EXPECTED_AUTO_TITLE}"',
                            },
                            "finish_reason": "stop",
                        }
                    ],
                },
            )
            return

        if "[CASE:ERROR_500]" in last_user:
            self._send_json(500, {"error": {"message": "Simulated upstream 500 failure"}})
            return

        if "[CASE:DELAYED_HEADERS]" in last_user:
            # Delay HTTP status/headers to simulate slow proxies like AGYtoAPI.
            time.sleep(0.25)

        single_slot = "[CASE:PARALLEL_429_FALLBACK]" in last_user
        if single_slot:
            self.server.state.enter_single_slot_stream()

        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()

            if "[CASE:REASONING_SPLIT_UTF8]" in last_user:
                self._stream_reasoning_split_utf8()
            elif "[CASE:NO_DONE]" in last_user:
                self._stream_no_done()
            elif "[CASE:SLOW_STOP]" in last_user:
                self._stream_slow_stop()
            elif "[CASE:MULTI_TURN]" in last_user:
                self._stream_multi_turn(messages)
            elif "[CASE:PARALLEL:" in last_user:
                marker = last_user.split("[CASE:PARALLEL:", 1)[1].split("]", 1)[0]
                self._stream_parallel(marker)
            elif single_slot:
                time.sleep(0.15)
                self._stream_simple_reply(last_user)
            else:
                self._stream_simple_reply(last_user)
        finally:
            if single_slot:
                self.server.state.exit_single_slot_stream()

    def _write_flush(self, data: bytes) -> bool:
        try:
            self.wfile.write(data)
            self.wfile.flush()
            return True
        except OSError:
            return False

    def _stream_reasoning_split_utf8(self) -> None:
        # Artificial delay so waiting_response duration is measurable.
        time.sleep(0.05)
        self._write_flush(_sse_chunk_bytes({"reasoning_content": "Step 1: analyzing markdown.\n"}))
        time.sleep(0.04)
        self._write_flush(_sse_chunk_bytes({"reasoning_content": "Step 2: verifying UTF-8 split."}))
        time.sleep(0.03)
        self._write_flush(
            _sse_chunk_bytes({"content": "# Test Heading\n\n- **Bold** item and `inline_code`\n\n"})
        )
        time.sleep(0.02)

        # Split right inside the first 2-byte UTF-8 Cyrillic character (0xD0 0x9F).
        cyrillic_frame = _sse_chunk_bytes({"content": CYRILLIC_SAMPLE})
        first_cyrillic_byte = cyrillic_frame.find(b"\xd0")
        split_at = first_cyrillic_byte + 1 if first_cyrillic_byte >= 0 else len(cyrillic_frame) // 2
        self._write_flush(cyrillic_frame[:split_at])
        time.sleep(0.025)
        self._write_flush(cyrillic_frame[split_at:])
        time.sleep(0.02)
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_no_done(self) -> None:
        time.sleep(0.03)
        self._write_flush(_sse_chunk_bytes({"content": "Part one "}))
        time.sleep(0.03)
        self._write_flush(_sse_chunk_bytes({"content": "part two complete."}))
        # Intentionally close without sending [DONE].

    def _stream_slow_stop(self) -> None:
        time.sleep(0.03)
        if not self._write_flush(_sse_chunk_bytes({"reasoning_content": "Slow thinking phase..."})):
            return
        time.sleep(0.04)
        if not self._write_flush(_sse_chunk_bytes({"content": "Partial output start"})):
            return
        for idx in range(40):
            time.sleep(0.2)
            if not self._write_flush(_sse_chunk_bytes({"content": f" chunk-{idx}"})):
                return
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_multi_turn(self, messages: list[dict]) -> None:
        time.sleep(0.03)
        self._write_flush(_sse_chunk_bytes({"content": f"Turn 2 ack: msg_count={len(messages)}"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_parallel(self, tag: str) -> None:
        time.sleep(0.08)
        self._write_flush(_sse_chunk_bytes({"reasoning_content": f"thinking-{tag}"}))
        time.sleep(0.06)
        self._write_flush(_sse_chunk_bytes({"content": f"parallel-reply-{tag}"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_simple_reply(self, prompt: str) -> None:
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": f"Echo: {prompt[:40]}"}))
        self._write_flush(b"data: [DONE]\n\n")


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def http_json(
    base_url: str,
    method: str,
    path: str,
    payload: dict | None = None,
    timeout: float = 20.0,
) -> tuple[int, dict | list | None]:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    req = urllib.request.Request(base_url + path, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
            return resp.status, (json.loads(raw) if raw.strip() else None)
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        try:
            parsed = json.loads(raw) if raw.strip() else None
        except json.JSONDecodeError:
            parsed = {"raw": raw}
        return exc.code, parsed


def http_sse(
    base_url: str,
    path: str,
    payload: dict,
    timeout: float = 30.0,
    on_event=None,
) -> tuple[int, list[tuple[str, dict | str]], str | None]:
    """Posts JSON and parses an SSE stream into (status, events, transport_error)."""
    data = json.dumps(payload).encode("utf-8")
    req = urllib.request.Request(base_url + path, data=data, method="POST")
    req.add_header("Content-Type", "application/json")
    req.add_header("Accept", "text/event-stream")
    events: list[tuple[str, dict | str]] = []
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            event_name = "message"
            data_lines: list[str] = []
            while True:
                raw_line = resp.readline()
                if not raw_line:
                    break
                line = raw_line.decode("utf-8", errors="replace").rstrip("\r\n")
                if line == "":
                    if data_lines:
                        joined = "\n".join(data_lines)
                        try:
                            parsed: dict | str = json.loads(joined)
                        except json.JSONDecodeError:
                            parsed = joined
                        events.append((event_name, parsed))
                        if on_event is not None:
                            on_event(event_name, parsed)
                        event_name = "message"
                        data_lines = []
                    continue
                if line.startswith(":"):
                    continue
                if line.startswith("event:"):
                    event_name = line[6:].strip()
                elif line.startswith("data:"):
                    data_lines.append(line[5:].lstrip())
            if data_lines:
                joined = "\n".join(data_lines)
                try:
                    parsed = json.loads(joined)
                except json.JSONDecodeError:
                    parsed = joined
                events.append((event_name, parsed))
                if on_event is not None:
                    on_event(event_name, parsed)
            return resp.status, events, None
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace")
        return exc.code, events, raw
    except Exception as exc:
        return 0, events, str(exc)


def wait_for_health(base_url: str, proc: subprocess.Popen, timeout: float = 15.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return False
        try:
            status, body = http_json(base_url, "GET", "/api/health", timeout=1.5)
            if status == 200 and isinstance(body, dict) and body.get("ok") is True:
                return True
        except Exception:
            pass
        time.sleep(0.1)
    return False


def resolve_backend_command(exe_path: str, logger: SuiteLogger) -> list[str]:
    if os.path.isfile(exe_path):
        logger.info(f"Using backend binary: {exe_path}")
        return [exe_path]
    logger.info("Backend binary not found, building with cargo build...")
    proc = subprocess.run(
        ["cargo", "build"],
        cwd=BACKEND_DIR,
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"cargo build failed:\n{proc.stdout}\n{proc.stderr}")
    if not os.path.isfile(exe_path):
        raise RuntimeError(f"Expected binary after build at {exe_path}")
    return [exe_path]


def verify_stage_timings(
    logger: SuiteLogger,
    prefix: str,
    timings: dict | None,
    require_thinking: bool,
) -> None:
    if not isinstance(timings, dict):
        logger.check(f"{prefix} timings present", False, f"timings={timings!r}")
        return

    stages = timings.get("stages")
    total_ms = timings.get("total_ms")
    if not isinstance(stages, list) or not isinstance(total_ms, int):
        logger.check(f"{prefix} timings structure", False, f"timings={timings!r}")
        return

    stage_map = {s.get("stage"): s for s in stages if isinstance(s, dict)}
    expected_stages = ["building_prompt", "sending_request", "waiting_response"]
    if require_thinking:
        expected_stages.append("thinking")
    expected_stages.append("streaming")

    missing = [name for name in expected_stages if name not in stage_map]
    logger.check(
        f"{prefix} expected stages present",
        not missing,
        f"stages={[s.get('stage') for s in stages]} missing={missing}",
    )

    stage_sum = sum(int(s.get("duration_ms", 0)) for s in stages if isinstance(s, dict))
    logger.check(
        f"{prefix} total_ms >= sum(stages)",
        total_ms >= stage_sum and total_ms > 0,
        f"total_ms={total_ms} sum={stage_sum}",
    )

    if require_thinking and "thinking" in stage_map:
        t_dur = int(stage_map["thinking"].get("duration_ms", 0))
        s_dur = int(stage_map.get("streaming", {}).get("duration_ms", 0))
        w_dur = int(stage_map.get("waiting_response", {}).get("duration_ms", 0))
        logger.check(
            f"{prefix} non-zero stage delays",
            w_dur > 0 and t_dur > 0 and s_dur > 0,
            f"waiting={w_dur}ms thinking={t_dur}ms streaming={s_dur}ms",
        )


def run_offline_suite(exe_path: str, requested_port: int | None, logger: SuiteLogger) -> None:
    mock_state = MockProviderState(SECRET_API_KEY)
    mock_port = pick_free_port()
    mock_server = ThreadingMockHTTPServer(("127.0.0.1", mock_port), MockOpenAIHandler, mock_state)
    mock_thread = threading.Thread(target=mock_server.serve_forever, daemon=True)
    mock_thread.start()
    mock_base_url = f"http://127.0.0.1:{mock_port}"

    backend_port = requested_port or pick_free_port()
    base_url = f"http://127.0.0.1:{backend_port}"

    with tempfile.TemporaryDirectory(prefix="harness2000_test_") as tmpdir:
        test_db = os.path.join(tmpdir, "test_harness.db")
        test_log = os.path.join(tmpdir, "test_AppLogs.txt")
        proc_out_path = os.path.join(tmpdir, "backend_stdout.log")

        cmd = resolve_backend_command(exe_path, logger)
        env = os.environ.copy()
        env["HARNESS_HOST"] = "127.0.0.1"
        env["HARNESS_PORT"] = str(backend_port)
        env["HARNESS_DB_PATH"] = test_db
        env["HARNESS_LOG_PATH"] = test_log

        proc_out_file = open(proc_out_path, "w", encoding="utf-8")
        proc = subprocess.Popen(
            cmd,
            cwd=BACKEND_DIR,
            env=env,
            stdout=proc_out_file,
            stderr=subprocess.STDOUT,
            text=True,
        )

        try:
            healthy = wait_for_health(base_url, proc, timeout=15.0)
            logger.check("health endpoint ready", healthy, f"url={base_url}")
            if not healthy:
                proc_out_file.flush()
                with open(proc_out_path, "r", encoding="utf-8", errors="replace") as f:
                    out = f.read()
                logger.info(f"Backend failed to start. Output:\n{out}")
                return

            # 1. Provider CRUD + URL validation + /models + PUT /models
            logger.info("\n=== Provider CRUD & Models ===")
            for bad_url in ("not-a-url", "ftp://example.com", "http://bad url\n"):
                code, err_body = http_json(
                    base_url,
                    "POST",
                    "/api/providers",
                    {"name": "Bad", "base_url": bad_url, "api_key": "sk-1234567890"},
                )
                logger.check(
                    f"reject bad provider url {bad_url!r}",
                    code == 400 and isinstance(err_body, dict) and "error" in err_body,
                    f"status={code} body={err_body}",
                )

            code, p_created = http_json(
                base_url,
                "POST",
                "/api/providers",
                {"name": "MockOpenAI", "base_url": f"{mock_base_url}/", "api_key": SECRET_API_KEY},
            )
            logger.check(
                "create valid provider",
                code in (200, 201) and isinstance(p_created, dict) and bool(p_created.get("id")),
                f"status={code}",
            )
            provider_id = p_created["id"]
            logger.check(
                "provider api_key masked in response",
                p_created.get("api_key_masked") == EXPECTED_MASKED_KEY
                and p_created.get("has_api_key") is True
                and SECRET_API_KEY not in json.dumps(p_created),
                f"masked={p_created.get('api_key_masked')}",
            )

            code, p_patched = http_json(
                base_url,
                "PATCH",
                f"/api/providers/{provider_id}",
                {"name": "MockOpenAI-Renamed", "api_key": ""},
            )
            logger.check(
                "patch provider preserves key when blank",
                code == 200
                and isinstance(p_patched, dict)
                and p_patched.get("name") == "MockOpenAI-Renamed"
                and p_patched.get("has_api_key") is True
                and p_patched.get("api_key_masked") == EXPECTED_MASKED_KEY,
                f"status={code}",
            )

            code, fetched_models = http_json(base_url, "GET", f"/api/providers/{provider_id}/models")
            expected_all_models = ["mock-alpha-v1", "mock-fast-v1", "mock-reasoner-v1"]
            logger.check(
                "fetch models deduplicated and sorted",
                code == 200
                and isinstance(fetched_models, dict)
                and fetched_models.get("models") == expected_all_models,
                f"models={fetched_models}",
            )

            code, saved_models = http_json(
                base_url,
                "PUT",
                f"/api/providers/{provider_id}/models",
                {"selected_models": ["mock-reasoner-v1", "mock-fast-v1", "mock-reasoner-v1"]},
            )
            logger.check(
                "save selected models persists order and deduplicates",
                code == 200
                and isinstance(saved_models, dict)
                and saved_models.get("selected_models") == ["mock-reasoner-v1", "mock-fast-v1"],
                f"saved={saved_models}",
            )

            code, providers_list = http_json(base_url, "GET", "/api/providers")
            found_p = next((p for p in (providers_list or []) if p.get("id") == provider_id), None)
            logger.check(
                "GET /api/providers returns persisted selected_models",
                code == 200
                and found_p is not None
                and found_p.get("selected_models") == ["mock-reasoner-v1", "mock-fast-v1"],
                f"found={found_p}",
            )

            # 2. Chat creation (+ New Chat defaults) & settings update
            logger.info("\n=== Chat Creation & Settings ===")
            code, chat1 = http_json(base_url, "POST", "/api/chats", {})
            logger.check(
                "create chat defaults to first provider and first selected model",
                code in (200, 201)
                and isinstance(chat1, dict)
                and chat1.get("provider_id") == provider_id
                and chat1.get("model") == "mock-reasoner-v1"
                and chat1.get("reasoning") == "off"
                and chat1.get("status") == "idle",
                f"chat={chat1}",
            )
            chat1_id = chat1["id"]

            code, chat1_updated = http_json(
                base_url,
                "PATCH",
                f"/api/chats/{chat1_id}",
                {"model": "mock-fast-v1", "reasoning": "high"},
            )
            logger.check(
                "PATCH /api/chats/:id updates model and reasoning",
                code == 200
                and isinstance(chat1_updated, dict)
                and chat1_updated.get("model") == "mock-fast-v1"
                and chat1_updated.get("reasoning") == "high",
                f"updated={chat1_updated}",
            )

            http_json(
                base_url,
                "PATCH",
                f"/api/chats/{chat1_id}",
                {"model": "mock-reasoner-v1", "reasoning": "medium"},
            )

            # 3. Streaming chat: reasoning + markdown + split UTF-8 Cyrillic + auto-title
            logger.info("\n=== Streaming Reasoning, Split UTF-8 & Timings ===")
            status, events, err = http_sse(
                base_url,
                f"/api/chats/{chat1_id}/send",
                {"content": "[CASE:REASONING_SPLIT_UTF8] Explain markdown and split UTF-8"},
            )
            event_names = [name for name, _ in events]
            user_saved_events = [
                p for name, p in events if name == "user_saved" and isinstance(p, dict)
            ]
            thinking_parts = [
                p.get("delta", "") for name, p in events if name == "thinking" and isinstance(p, dict)
            ]
            content_parts = [
                p.get("delta", "") for name, p in events if name == "content" and isinstance(p, dict)
            ]
            title_events = [p for name, p in events if name == "title_updated" and isinstance(p, dict)]
            done_events = [p for name, p in events if name == "done" and isinstance(p, dict)]

            full_thinking = "".join(thinking_parts)
            full_content = "".join(content_parts)

            logger.check(
                "SSE stream completed with required event types",
                status == 200
                and err is None
                and "user_saved" in event_names
                and "stage" in event_names
                and "thinking" in event_names
                and "content" in event_names
                and "done" in event_names,
                f"status={status} events={set(event_names)} err={err}",
            )
            saved_user_msg = user_saved_events[0].get("message", {}) if user_saved_events else {}
            logger.check(
                "user_saved SSE payload contains persisted user message",
                saved_user_msg.get("role") == "user"
                and saved_user_msg.get("seq") == 1
                and saved_user_msg.get("content")
                == "[CASE:REASONING_SPLIT_UTF8] Explain markdown and split UTF-8",
                f"user_saved={saved_user_msg}",
            )
            logger.check(
                "streamed thinking matches expected",
                full_thinking == EXPECTED_REASONING_TEXT,
                f"len={len(full_thinking)}",
            )
            logger.check(
                "split UTF-8 Cyrillic + markdown intact without replacement char",
                full_content == EXPECTED_MARKDOWN_CYRILLIC and "\ufffd" not in full_content,
                f"len={len(full_content)} ascii={ascii(full_content)}",
            )
            logger.check(
                "auto-title SSE event emitted",
                len(title_events) == 1 and title_events[0].get("title") == EXPECTED_AUTO_TITLE,
                f"title_events={title_events}",
            )

            done_payload = done_events[-1] if done_events else {}
            done_timings = done_payload.get("timings")
            verify_stage_timings(logger, "SSE done", done_timings, require_thinking=True)

            code, chat1_detail = http_json(base_url, "GET", f"/api/chats/{chat1_id}")
            msgs1 = chat1_detail.get("messages", []) if isinstance(chat1_detail, dict) else []
            chat1_meta = chat1_detail.get("chat", {}) if isinstance(chat1_detail, dict) else {}
            logger.check(
                "chat detail persisted title, idle status, and 2 messages",
                code == 200
                and chat1_meta.get("title") == EXPECTED_AUTO_TITLE
                and chat1_meta.get("status") == "idle"
                and len(msgs1) == 2
                and msgs1[0].get("role") == "user"
                and msgs1[1].get("role") == "assistant"
                and msgs1[1].get("thinking") == EXPECTED_REASONING_TEXT
                and msgs1[1].get("content") == EXPECTED_MARKDOWN_CYRILLIC
                and msgs1[1].get("timings") == done_timings,
                f"title={chat1_meta.get('title')!r} msg_count={len(msgs1)}",
            )

            # 4. Multi-turn context verification (no thinking leaked into history)
            logger.info("\n=== Multi-Turn Context ===")
            before_req_count = len(mock_state.snapshot_chats())
            status, events2, err2 = http_sse(
                base_url,
                f"/api/chats/{chat1_id}/send",
                {"content": "[CASE:MULTI_TURN] Second turn question", "reasoning": "off"},
            )
            done2 = [p for name, p in events2 if name == "done" and isinstance(p, dict)]
            reqs_after = mock_state.snapshot_chats()[before_req_count:]
            stream_reqs = [r for r in reqs_after if r["body"].get("stream") is True]
            sent_messages = stream_reqs[-1]["body"].get("messages", []) if stream_reqs else []
            has_reasoning_effort = "reasoning_effort" in (stream_reqs[-1]["body"] if stream_reqs else {})
            logger.check(
                "turn 2 receives prior user + assistant without thinking",
                status == 200
                and err2 is None
                and len(done2) == 1
                and len(sent_messages) == 3
                and sent_messages[0].get("role") == "user"
                and sent_messages[1].get("role") == "assistant"
                and sent_messages[1].get("content") == EXPECTED_MARKDOWN_CYRILLIC
                and "thinking" not in sent_messages[1]
                and sent_messages[2].get("role") == "user"
                and not has_reasoning_effort,
                f"sent_count={len(sent_messages)} reasoning_effort_present={has_reasoning_effort}",
            )

            # 5. Rewind test
            logger.info("\n=== Rewind ===")
            code, rewind_resp = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat1_id}/rewind",
                {"message_seq": 3},
            )
            logger.check(
                "rewind to seq 3 restores text and deletes seq >= 3",
                code == 200
                and isinstance(rewind_resp, dict)
                and rewind_resp.get("restored_text") == "[CASE:MULTI_TURN] Second turn question"
                and [m.get("seq") for m in rewind_resp.get("messages", [])] == [1, 2],
                f"status={code} restored={rewind_resp.get('restored_text') if isinstance(rewind_resp, dict) else None!r} seqs={[m.get('seq') for m in rewind_resp.get('messages', [])] if isinstance(rewind_resp, dict) else None}",
            )

            code, chat1_after_rewind = http_json(base_url, "GET", f"/api/chats/{chat1_id}")
            logger.check(
                "DB state verified after rewind",
                code == 200
                and [m.get("seq") for m in chat1_after_rewind.get("messages", [])] == [1, 2],
                f"seqs={[m.get('seq') for m in chat1_after_rewind.get('messages', [])]}",
            )

            code, bad_rewind = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat1_id}/rewind",
                {"message_seq": 2},
            )
            logger.check(
                "rewind on assistant seq rejected with 400",
                code == 400,
                f"status={code} body={bad_rewind}",
            )

            # 6. Stream without [DONE]
            logger.info("\n=== EOF Without [DONE] & Upstream Error ===")
            code, chat_nodone = http_json(base_url, "POST", "/api/chats", {})
            chat_nodone_id = chat_nodone["id"]
            status, events_nd, err_nd = http_sse(
                base_url,
                f"/api/chats/{chat_nodone_id}/send",
                {"content": "[CASE:NO_DONE] EOF without DONE"},
            )
            done_nd = [p for name, p in events_nd if name == "done" and isinstance(p, dict)]
            code, detail_nd = http_json(base_url, "GET", f"/api/chats/{chat_nodone_id}")
            msgs_nd = detail_nd.get("messages", []) if isinstance(detail_nd, dict) else []
            logger.check(
                "stream without [DONE] flushes and saves full response",
                status == 200
                and err_nd is None
                and len(done_nd) == 1
                and done_nd[0].get("stopped") is False
                and len(msgs_nd) == 2
                and msgs_nd[1].get("content") == "Part one part two complete."
                and detail_nd.get("chat", {}).get("status") == "idle",
                f"content={msgs_nd[1].get('content') if len(msgs_nd) > 1 else None!r}",
            )

            # 7. Upstream 500 error recovery
            status, events_err, _ = http_sse(
                base_url,
                f"/api/chats/{chat_nodone_id}/send",
                {"content": "[CASE:ERROR_500] Trigger error"},
            )
            err_events = [p for name, p in events_err if name == "error"]
            code, detail_after_err = http_json(base_url, "GET", f"/api/chats/{chat_nodone_id}")
            logger.check(
                "upstream 500 emits SSE error and resets status to idle",
                len(err_events) >= 1
                and code == 200
                and detail_after_err.get("chat", {}).get("status") == "idle",
                f"err_events={err_events}",
            )

            # 7b. Delayed HTTP response headers belong to waiting_response, not sending_request
            logger.info("\n=== Delayed Headers Timing ===")
            code, chat_delay = http_json(base_url, "POST", "/api/chats", {})
            chat_delay_id = chat_delay["id"]
            status, events_delay, err_delay = http_sse(
                base_url,
                f"/api/chats/{chat_delay_id}/send",
                {"content": "[CASE:DELAYED_HEADERS] Proxy header latency test"},
            )
            done_delay = [p for name, p in events_delay if name == "done" and isinstance(p, dict)]
            delay_timings = done_delay[-1].get("timings", {}) if done_delay else {}
            delay_map = {
                s.get("stage"): int(s.get("duration_ms", 0))
                for s in delay_timings.get("stages", [])
                if isinstance(s, dict)
            }
            verify_stage_timings(logger, "delayed headers", delay_timings, require_thinking=False)
            sending_ms = delay_map.get("sending_request", -1)
            waiting_ms = delay_map.get("waiting_response", -1)
            logger.check(
                "delayed 200 OK headers counted under waiting_response, not sending_request",
                status == 200
                and err_delay is None
                and 0 <= sending_ms < 100
                and waiting_ms >= 200,
                f"sending_ms={sending_ms} waiting_ms={waiting_ms} stages={delay_map}",
            )

            # 8. Stop generation + 409 Conflict guard
            logger.info("\n=== Stop Generation & 409 Conflict ===")
            code, chat_stop = http_json(base_url, "POST", "/api/chats", {})
            chat_stop_id = chat_stop["id"]
            started_evt = threading.Event()
            stop_holder: dict = {}

            def on_slow_event(ev_name: str, _payload) -> None:
                if ev_name == "content":
                    started_evt.set()

            def run_slow_stream() -> None:
                stop_holder["result"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_stop_id}/send",
                    {"content": "[CASE:SLOW_STOP] Stream slowly"},
                    timeout=30.0,
                    on_event=on_slow_event,
                )

            slow_thread = threading.Thread(target=run_slow_stream, daemon=True)
            slow_thread.start()
            got_output = started_evt.wait(timeout=10.0)
            logger.check("slow stream started emitting chunks", got_output)

            # Concurrent send and rewind must return 409 Conflict.
            conflict_code, conflict_body = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat_stop_id}/send",
                {"content": "Concurrent send"},
            )
            logger.check(
                "concurrent /send on generating chat returns 409",
                conflict_code == 409,
                f"status={conflict_code} body={conflict_body}",
            )

            rewind_conflict_code, _ = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat_stop_id}/rewind",
                {"message_seq": 1},
            )
            logger.check(
                "rewind on generating chat returns 409",
                rewind_conflict_code == 409,
                f"status={rewind_conflict_code}",
            )

            stop_code, stop_resp = http_json(base_url, "POST", f"/api/chats/{chat_stop_id}/stop", {})
            slow_thread.join(timeout=10.0)
            s_status, s_events, s_err = stop_holder.get("result", (0, [], "not finished"))
            s_done = [p for name, p in s_events if name == "done" and isinstance(p, dict)]
            code, stop_detail = http_json(base_url, "GET", f"/api/chats/{chat_stop_id}")
            stop_msgs = stop_detail.get("messages", []) if isinstance(stop_detail, dict) else []
            logger.check(
                "stop interrupts active stream, sets idle, saves partial output",
                stop_code == 200
                and isinstance(stop_resp, dict)
                and stop_resp.get("stopped") is True
                and s_status == 200
                and s_err is None
                and len(s_done) == 1
                and s_done[0].get("stopped") is True
                and stop_detail.get("chat", {}).get("status") == "idle"
                and len(stop_msgs) == 2
                and stop_msgs[1].get("stopped") is True
                and "Partial output start" in stop_msgs[1].get("content", ""),
                f"stop_resp={stop_resp} saved_content={stop_msgs[1].get('content') if len(stop_msgs) > 1 else None!r}",
            )

            # 9. Parallel chats isolation
            logger.info("\n=== Parallel Chats Isolation ===")
            _, chat_a = http_json(base_url, "POST", "/api/chats", {})
            _, chat_b = http_json(base_url, "POST", "/api/chats", {})
            parallel_results: dict[str, tuple] = {}

            def run_parallel(cid: str, tag: str) -> None:
                parallel_results[cid] = http_sse(
                    base_url,
                    f"/api/chats/{cid}/send",
                    {"content": f"[CASE:PARALLEL:{tag}] Parallel test {tag}"},
                )

            ta = threading.Thread(target=run_parallel, args=(chat_a["id"], "ALPHA"))
            tb = threading.Thread(target=run_parallel, args=(chat_b["id"], "BETA"))
            ta.start()
            tb.start()
            ta.join(timeout=15.0)
            tb.join(timeout=15.0)

            _, detail_a = http_json(base_url, "GET", f"/api/chats/{chat_a['id']}")
            _, detail_b = http_json(base_url, "GET", f"/api/chats/{chat_b['id']}")
            content_a = detail_a["messages"][1]["content"] if len(detail_a.get("messages", [])) > 1 else ""
            content_b = detail_b["messages"][1]["content"] if len(detail_b.get("messages", [])) > 1 else ""
            res_a = parallel_results.get(chat_a["id"], (0, [], "missing"))
            res_b = parallel_results.get(chat_b["id"], (0, [], "missing"))
            errs_a = [p for n, p in res_a[1] if n == "error"]
            errs_b = [p for n, p in res_b[1] if n == "error"]
            logger.check(
                "parallel chats stream simultaneously without mixing histories",
                content_a == "parallel-reply-ALPHA" and content_b == "parallel-reply-BETA",
                f"A={content_a!r} (st={res_a[0]}, err={res_a[2]}, sse_err={errs_a}) B={content_b!r} (st={res_b[0]}, err={res_b[2]}, sse_err={errs_b})",
            )

            # 9b. Parallel non-blocking title generation & user-first priority + 429 post-turn fallback
            logger.info("\n=== Parallel Non-Blocking Title & Priority ===")
            _, chat_slow_t = http_json(base_url, "POST", "/api/chats", {})
            chat_slow_tid = chat_slow_t["id"]
            req_start_idx = len(mock_state.snapshot_chats())
            t_send_start = time.perf_counter()
            st_slow_t, ev_slow_t, err_slow_t = http_sse(
                base_url,
                f"/api/chats/{chat_slow_tid}/send",
                {"content": "[CASE:PARALLEL_SLOW_TITLE] Quick reply while title takes 600ms"},
            )
            turn_wall_ms = (time.perf_counter() - t_send_start) * 1000.0
            done_slow_t = [p for name, p in ev_slow_t if name == "done" and isinstance(p, dict)]

            # Wait briefly if title request is still arriving on another thread, then inspect order
            deadline_order = time.perf_counter() + 2.0
            while len(mock_state.snapshot_chats()) < req_start_idx + 2 and time.perf_counter() < deadline_order:
                time.sleep(0.01)
            pair_reqs = mock_state.snapshot_chats()[req_start_idx : req_start_idx + 2]

            logger.check(
                "user stream request reaches upstream before parallel title request",
                len(pair_reqs) == 2
                and pair_reqs[0]["body"].get("stream") is True
                and pair_reqs[1]["body"].get("stream") is False,
                f"order={[r['body'].get('stream') for r in pair_reqs]}",
            )
            logger.check(
                "SSE turn completes immediately without blocking on 600ms title task",
                st_slow_t == 200
                and err_slow_t is None
                and len(done_slow_t) == 1
                and turn_wall_ms < 350.0
                and done_slow_t[0].get("title_pending") is True,
                f"turn_wall_ms={turn_wall_ms:.1f} done={done_slow_t}",
            )

            wait_code, wait_payload = http_json(
                base_url,
                "GET",
                f"/api/chats/{chat_slow_tid}/title/wait",
                timeout=5.0,
            )
            logger.check(
                "GET /api/chats/:id/title/wait resolves auto-title once background task finishes",
                wait_code == 200
                and isinstance(wait_payload, dict)
                and wait_payload.get("title") == EXPECTED_AUTO_TITLE,
                f"status={wait_code} payload={wait_payload}",
            )

            _, chat_fb = http_json(base_url, "POST", "/api/chats", {})
            chat_fb_id = chat_fb["id"]
            st_fb, ev_fb, err_fb = http_sse(
                base_url,
                f"/api/chats/{chat_fb_id}/send",
                {"content": "[CASE:PARALLEL_429_FALLBACK] Single-slot upstream rejects parallel title"},
            )
            fb_wait_code, fb_wait_payload = http_json(
                base_url,
                "GET",
                f"/api/chats/{chat_fb_id}/title/wait",
                timeout=5.0,
            )
            logger.check(
                "when parallel title hits 429 during stream, user reply succeeds and title retries after turn",
                st_fb == 200
                and err_fb is None
                and fb_wait_code == 200
                and isinstance(fb_wait_payload, dict)
                and fb_wait_payload.get("title") == EXPECTED_AUTO_TITLE,
                f"send_status={st_fb} wait_status={fb_wait_code} payload={fb_wait_payload}",
            )

            # 10. Delete active chat stops generation and cascades messages
            logger.info("\n=== Delete Active Chat & Provider ===")
            _, chat_del = http_json(base_url, "POST", "/api/chats", {})
            chat_del_id = chat_del["id"]
            del_started = threading.Event()
            del_holder: dict = {}

            def run_del_stream() -> None:
                del_holder["result"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_del_id}/send",
                    {"content": "[CASE:SLOW_STOP] Delete while generating"},
                    timeout=15.0,
                    on_event=lambda n, _p: del_started.set() if n in ("thinking", "content") else None,
                )

            del_thread = threading.Thread(target=run_del_stream, daemon=True)
            del_thread.start()
            del_started.wait(timeout=10.0)

            del_code, _ = http_json(base_url, "DELETE", f"/api/chats/{chat_del_id}")
            del_thread.join(timeout=10.0)
            get_deleted_code, _ = http_json(base_url, "GET", f"/api/chats/{chat_del_id}")
            logger.check(
                "delete active chat stops generation and removes chat",
                del_code in (200, 204) and get_deleted_code == 404 and not del_thread.is_alive(),
                f"delete_status={del_code} get_after={get_deleted_code}",
            )

            # Delete provider leaves chat intact with null provider_id
            p_del_code, _ = http_json(base_url, "DELETE", f"/api/providers/{provider_id}")
            _, chats_after_pdel = http_json(base_url, "GET", "/api/chats")
            _, detail_after_pdel = http_json(base_url, "GET", f"/api/chats/{chat1_id}")
            logger.check(
                "delete provider succeeds and sets chat provider_id to null",
                p_del_code in (200, 204)
                and isinstance(chats_after_pdel, list)
                and detail_after_pdel.get("chat", {}).get("provider_id") is None,
                f"delete_status={p_del_code}",
            )
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            proc_out_file.close()
            mock_server.shutdown()
            mock_server.server_close()

            # 11. Verify test_AppLogs.txt before temp directory cleanup
            logger.info("\n=== Backend Log Inspection ===")
            log_exists = os.path.isfile(test_log)
            log_text = ""
            if log_exists:
                with open(test_log, "r", encoding="utf-8", errors="replace") as f:
                    log_text = f.read()
            has_unmasked_key = SECRET_API_KEY in log_text
            has_cyrillic = bool(CYRILLIC_RE.search(log_text))
            logger.check(
                "test_AppLogs.txt freshly created and non-empty",
                log_exists and len(log_text.strip()) > 0,
                f"bytes={len(log_text)}",
            )
            logger.check(
                "test_AppLogs.txt contains zero unmasked API keys",
                not has_unmasked_key,
            )
            logger.check(
                "test_AppLogs.txt contains zero Russian/Cyrillic characters",
                not has_cyrillic,
            )


def run_live_smoke(base_url: str, logger: SuiteLogger) -> None:
    logger.info(f"Running live smoke check against {base_url}")
    code, health = http_json(base_url, "GET", "/api/health", timeout=5.0)
    logger.check(
        "live /api/health",
        code == 200 and isinstance(health, dict) and health.get("ok") is True,
        f"status={code} body={health}",
    )

    code, providers = http_json(base_url, "GET", "/api/providers", timeout=5.0)
    logger.check(
        "live GET /api/providers",
        code == 200 and isinstance(providers, list),
        f"status={code} count={len(providers) if isinstance(providers, list) else 'n/a'}",
    )

    code, chats = http_json(base_url, "GET", "/api/chats", timeout=5.0)
    logger.check(
        "live GET /api/chats",
        code == 200 and isinstance(chats, list),
        f"status={code} count={len(chats) if isinstance(chats, list) else 'n/a'}",
    )


def main() -> None:
    parser = argparse.ArgumentParser(description="Harness2000 HTTP/SSE stress test suite")
    parser.add_argument(
        "--live",
        action="store_true",
        help="Run a non-destructive smoke test against an already running backend",
    )
    parser.add_argument(
        "--base-url",
        default="http://127.0.0.1:8377",
        help="Base URL for --live mode (default: http://127.0.0.1:8377)",
    )
    parser.add_argument(
        "--port",
        type=int,
        default=None,
        help="Isolated backend port for offline mode (default: auto-selected free port)",
    )
    parser.add_argument(
        "--exe",
        default=DEFAULT_BACKEND_EXE,
        help="Path to harness2000.exe for offline mode",
    )
    args = parser.parse_args()

    logger = SuiteLogger(TEST_LOG_PATH)
    try:
        if args.live:
            run_live_smoke(args.base_url.rstrip("/"), logger)
        else:
            run_offline_suite(args.exe, args.port, logger)
    except Exception as exc:
        import traceback
        logger.info(traceback.format_exc())
        logger.check("unhandled suite exception", False, str(exc))

    _, failed = logger.flush_to_file()
    sys.exit(0 if failed == 0 else 1)


if __name__ == "__main__":
    main()
