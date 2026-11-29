"""Offline and live HTTP/SSE stress test suite for Harness2000.

Runs against an isolated backend process and local mock OpenAI-compatible
provider by default, or against a running backend with --live. Writes fresh
results to TestLogs.txt in the project root on every run.
"""

import argparse
import base64
import contextlib
import ctypes
import hashlib
import http.server
import json
import os
import re
import shutil
import socket
import sqlite3
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
TEST_LOG_PATH = os.path.join(ROOT, "TestLogs.txt")
DEFAULT_BACKEND_EXE = os.environ.get("HARNESS_BIN") or os.path.join(
    ROOT, "backend", "target", "debug", "harness2000.exe"
)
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
GEMINI_FILTER_BLOCK_STUB = (
    "This request was blocked by Gemini's filters. They can occasionally trigger by mistake "
    "on safe coding, security, or biology-related queries. Please try rephrasing your prompt. "
    "You can [send feedback](https://aistudio.google.com/docs/troubleshooting#file-bug) or "
    "read more about [our policies here](https://policies.google.com/terms/generative-ai/use-policy)."
)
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
        self.mid_waiting_drop_counts: dict[str, int] = {}

    def next_mid_waiting_drop_attempt(self, key: str) -> int:
        with self.lock:
            nxt = self.mid_waiting_drop_counts.get(key, 0) + 1
            self.mid_waiting_drop_counts[key] = nxt
            return nxt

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


def _sse_tool_call_bytes(
    index: int,
    call_id: str | None = None,
    name: str | None = None,
    arguments: str | None = None,
    extra_content: dict | None = None,
    finish_reason: str | None = None,
) -> bytes:
    item: dict = {"index": index}
    if call_id is not None:
        item["id"] = call_id
        item["type"] = "function"
    fn: dict = {}
    if name is not None:
        fn["name"] = name
    if arguments is not None:
        fn["arguments"] = arguments
    if fn:
        item["function"] = fn
    if extra_content is not None:
        item["extra_content"] = extra_content
    return _sse_chunk_bytes({"tool_calls": [item]}, finish_reason=finish_reason)


def _extract_case_json(text: str, marker: str) -> dict:
    idx = text.find(marker)
    if idx < 0:
        return {}
    rest = text[idx + len(marker) :].strip()
    start = rest.find("{")
    if start < 0:
        return {}
    try:
        obj, _ = json.JSONDecoder().raw_decode(rest[start:])
        return obj if isinstance(obj, dict) else {}
    except Exception:
        return {}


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
        last_user_idx = None
        for idx in range(len(messages) - 1, -1, -1):
            if messages[idx].get("role") == "user":
                raw_content = messages[idx].get("content", "")
                if isinstance(raw_content, list):
                    candidate_text = "\n".join(
                        str(part.get("text", ""))
                        for part in raw_content
                        if isinstance(part, dict) and part.get("type") == "text"
                    )
                else:
                    candidate_text = str(raw_content or "")
                # Skip synthetic user messages injected by the backend to carry tool-returned media
                if candidate_text.lstrip().startswith("Attached media from View_Media:"):
                    continue
                last_user = candidate_text
                last_user_idx = idx
                break

        after_user_msgs = messages[last_user_idx + 1 :] if last_user_idx is not None else []
        tool_msgs = [m for m in after_user_msgs if m.get("role") == "tool"]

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

            title_reply = f'"{EXPECTED_AUTO_TITLE}"'
            if "BTW_BASE64_SANITIZE_PROBE" in last_user:
                if "data:image" in last_user or ";base64," in last_user:
                    title_reply = '"UNSANITIZED_data:image_base64_LEAK"'
                else:
                    title_reply = '"Clean BTW Sanitized Title"'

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
                                "content": title_reply,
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

        if "[CASE:INSTANT_401_FAIL]" in last_user:
            time.sleep(0.15)
            self._send_json(401, {"error": {"message": "Simulated non-retryable 401 subagent failure"}})
            return

        if "[CASE:FAIL_AFTER_BG_WAKEUP]" in last_user and len(tool_msgs) >= 1:
            time.sleep(0.35)
            self._send_json(401, {"error": {"message": "Simulated auth fail"}})
            return

        autonomy_retry_attempt = 0
        if "[CASE:AUTONOMY_RETRY_RECOVER]" in last_user:
            autonomy_retry_attempt = self.server.state.next_mid_waiting_drop_attempt(
                "AUTONOMY_RETRY_RECOVER"
            )
            if autonomy_retry_attempt == 1:
                raw = json.dumps({"error": {"message": "Rate limit 429"}}).encode("utf-8")
                self.send_response(429)
                self.send_header("Content-Type", "application/json")
                self.send_header("Retry-After", "1")
                self.send_header("Content-Length", str(len(raw)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(raw)
                self.wfile.flush()
                return
            if autonomy_retry_attempt == 2:
                self._send_json(503, {"error": {"message": "Service temporarily unavailable 503"}})
                return

        if "[CASE:RW_SCRIPT]" in last_user and (
            "[CASE:SLOW_STOP]" not in last_user
            or last_user.index("[CASE:RW_SCRIPT]") < last_user.index("[CASE:SLOW_STOP]")
        ):
            rw_params = _extract_case_json(last_user, "[CASE:RW_SCRIPT]")
            fail_round = rw_params.get("fail_on_round")
            cur_round = sum(1 for m in after_user_msgs if m.get("role") == "assistant")
            if isinstance(fail_round, int) and cur_round == fail_round:
                self._send_json(502, {"error": {"message": "Simulated upstream proxy drop mid-turn"}})
                return

        if (
            "[CASE:TASK_TRANSIENT_503_RETRY]" in last_user
            and not last_user.startswith("[Task Recovery]\n")
            and not last_user.startswith("[Final Verification]\n")
        ):
            self._send_json(
                503, {"error": {"message": "Simulated transient 503 service unavailable"}}
            )
            return

        if (
            "[CASE:TASK_RETRY_EXHAUST_5]" in last_user
            or (
                last_user.startswith("[Task Recovery]\n")
                and "[TASK_RETRY_EXHAUST_5]" in last_user
            )
        ):
            self._send_json(529, {"error": {"message": "Persistent overloaded 529"}})
            return

        if (
            "[CASE:TASK_RETRY_STOP_CANCEL]" in last_user
            and not last_user.startswith("[Task Recovery]\n")
        ):
            self._send_json(529, {"error": {"message": "Upstream overloaded (529)"}})
            return

        if (
            "[CASE:TASK_FATAL_401_PAUSE]" in last_user
            and not last_user.startswith("[Task Recovery]\n")
        ):
            self._send_json(401, {"error": {"message": "Invalid API key"}})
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

            if "REQUIRED SELF-HANDOFF STRUCTURE" in last_user:
                self._stream_compaction_handoff(last_user)
            elif "<context_compacted>" in last_user and "Context compaction complete" in last_user:
                self._stream_post_mid_turn_compact(last_user)
            elif "[CASE:AUTONOMY_RETRY_RECOVER]" in last_user:
                self._stream_autonomy_retry_recover(autonomy_retry_attempt)
            elif "[CASE:THINKING_ONLY_AFTER_TOOLS_RECOVER]" in last_user:
                self._stream_thinking_only_after_tools_recover(tool_msgs)
            elif "[CASE:FAIL_AFTER_BG_WAKEUP]" in last_user:
                self._stream_fail_after_bg_wakeup()
            elif "[Background Terminal Finished]" in last_user and "WAKE_AFTER_FAIL_OK" in last_user:
                self._stream_simple_text("RECOVERED_FROM_QUEUE_OK")
            elif "[CASE:ASYNC_SUBAGENT_FAIL_NOTIFY]" in last_user:
                self._stream_async_subagent_fail_notify(tool_msgs)
            elif "[Subagent Failed]" in last_user:
                self._stream_simple_text("PARENT_SAW_SUBAGENT_FAILURE_OK")
            elif "[CASE:AUTO_COMPACT_312K]" in last_user:
                self._stream_auto_compact_312k()
            elif last_user.startswith("[Final Verification]\n"):
                self._stream_final_verification_wakeup(last_user, tool_msgs)
            elif (
                "[CASE:TASK_GEMINI_FILTER_EXHAUST_5]" in last_user
                or (
                    last_user.startswith("[Task Recovery]\n")
                    and "[TASK_GEMINI_FILTER_EXHAUST_5]" in last_user
                )
            ):
                self._stream_simple_text(GEMINI_FILTER_BLOCK_STUB)
            elif last_user.startswith("[Task Recovery]\n"):
                self._stream_task_recovery_wakeup(tool_msgs)
            elif last_user.startswith("[Task Verification]\n"):
                self._stream_task_verification_wakeup(last_user, tool_msgs, messages)
            elif "[CASE:TASK_MID_TURN_WAKEUP_CLEARS_WAIT]" in last_user:
                self._stream_task_mid_turn_wakeup_clears_wait(tool_msgs)
            elif (
                "[Background Terminal Finished]" in last_user
                and "MID_TURN_WAIT_CLEAR_TERM" in last_user
            ):
                self._stream_simple_text("MID_TURN_WAKEUP_CONSUMED_NO_COMPLETE")
            elif (
                "[CASE:NO_TASK_FILTER_EXHAUST_3]" in last_user
                or (
                    last_user.startswith("[Content Filter Recovery]\n")
                    and any(
                        "[CASE:NO_TASK_FILTER_EXHAUST_3]" in str(m.get("content", ""))
                        for m in messages
                        if m.get("role") == "user"
                    )
                )
            ):
                self._stream_simple_text(GEMINI_FILTER_BLOCK_STUB)
            elif last_user.startswith("[Content Filter Recovery]\n"):
                self._stream_simple_text("NO_TASK_FILTER_RECOVERY_OK")
            elif "[CASE:NO_TASK_FILTER_RECOVER_ONCE]" in last_user:
                self._stream_simple_text(GEMINI_FILTER_BLOCK_STUB)
            elif "[CASE:TASK_GEMINI_FILTER_AFTER_WAIT]" in last_user:
                self._stream_task_gemini_filter_after_wait(tool_msgs)
            elif "[CASE:GEMINI_FILTER_GLITCH_ONCE]" in last_user:
                glitch_try = self.server.state.next_mid_waiting_drop_attempt(
                    "GEMINI_FILTER_GLITCH_ONCE"
                )
                if glitch_try == 1:
                    self._stream_simple_text(GEMINI_FILTER_BLOCK_STUB)
                else:
                    self._stream_simple_text("GEMINI_GLITCH_RECOVERED_OK")
            elif "[CASE:GEMINI_FILTER_QUOTED_SAFE]" in last_user:
                self.server.state.next_mid_waiting_drop_attempt("GEMINI_FILTER_QUOTED_SAFE")
                self._stream_simple_text(
                    'Added "This request was blocked by Gemini\'s filters" to the blacklist.'
                )
            elif "[CASE:TASK_WAIT_COUNTDOWN_GATING]" in last_user:
                self._stream_task_wait_countdown_case(last_user, tool_msgs)
            elif "[CASE:TASKS_WAIT_ESCAPE_HATCH]" in last_user:
                self._stream_tasks_wait_escape_hatch(tool_msgs)
            elif "[Scheduled Wakeup]" in last_user and "short_reset_wait_timer" in last_user:
                self._stream_simple_text("SHORT_TIMER_FIRED_NO_COMPLETE")
            elif "[CASE:SCHEDULE_WAKEUP_LIST_CANCEL]" in last_user:
                self._stream_schedule_wakeup_list_and_cancel(tool_msgs)
            elif "[CASE:LOOP_GUARD_8X]" in last_user:
                self._stream_loop_guard_8x(last_user, tool_msgs)
            elif "[CASE:TASK_AUTO_VERIFY_LOOP]" in last_user:
                self._stream_task_auto_verify_initial(tool_msgs)
            elif "[Scheduled Wakeup]" in last_user and "USAGE_BG_URGENT_ONE" in last_user:
                self._stream_notify_owner_urgent_case(
                    tool_msgs,
                    "Urgent manual refund approval",
                    0.07,
                    "BG_URGENT_SENT_ONE",
                )
            elif "[Scheduled Wakeup]" in last_user and "USAGE_BG_URGENT_TWO" in last_user:
                self._stream_notify_owner_urgent_case(
                    tool_msgs,
                    "Urgent deploy confirmation",
                    1.0,
                    "BG_URGENT_SENT_TWO",
                )
            elif "[CASE:USAGE_SCHEDULE_URGENT_1]" in last_user:
                self._stream_schedule_wakeup_case(
                    tool_msgs, 4, "USAGE_BG_URGENT_ONE", "USAGE_TIMER_1_SET"
                )
            elif "[CASE:USAGE_SCHEDULE_URGENT_2]" in last_user:
                self._stream_schedule_wakeup_case(
                    tool_msgs, 2, "USAGE_BG_URGENT_TWO", "USAGE_TIMER_2_SET"
                )
            elif "[CASE:USAGE_URGENT_REPLY]" in last_user:
                self._stream_simple_text("OWNER_URGENT_REPLY_ACK")
            elif "[Scheduled Wakeup]" in last_user and "Bump FunPay lots" in last_user:
                self._stream_simple_text("WOKE_BY_TIMER_OK")
            elif "[CASE:SCHEDULE_WAKEUP_FIRE]" in last_user:
                self._stream_schedule_wakeup_case(tool_msgs, 1, "Bump FunPay lots", "TIMER_SET_OK")
            elif "[CASE:SCHEDULE_WAKEUP_STOP]" in last_user:
                self._stream_schedule_wakeup_case(tool_msgs, 2, "Must cancel", "TIMER_TO_CANCEL_SET_OK")
            elif "[CASE:DELETE_TERMINAL_PURGE]" in last_user:
                self._stream_delete_terminal_purge(tool_msgs)
            elif "[CASE:MID_TURN_COMPACT]" in last_user:
                self._stream_mid_turn_compact()
            elif "[CASE:REASONING_SPLIT_UTF8]" in last_user:
                self._stream_reasoning_split_utf8()
            elif "[CASE:NO_DONE]" in last_user:
                self._stream_no_done()
            elif "[CASE:MID_WAITING_DROP_ONCE]" in last_user:
                self._stream_mid_waiting_drop_once(last_user)
            elif "[CASE:EMPTY_200_CLOSE]" in last_user:
                self._stream_empty_200_close()
            elif "[CASE:EMPTY_DONE]" in last_user:
                self._stream_empty_done()
            elif "[CASE:RW_SCRIPT]" in last_user and (
                "[CASE:SLOW_STOP]" not in last_user
                or last_user.index("[CASE:RW_SCRIPT]") < last_user.index("[CASE:SLOW_STOP]")
            ):
                self._stream_rw_script(last_user, after_user_msgs)
            elif "[CASE:SLOW_STOP]" in last_user:
                self._stream_slow_stop()
            elif "[CASE:MULTI_TURN]" in last_user:
                self._stream_multi_turn(messages)
            elif "[CASE:PROJECT_CWD_AND_OUTSIDE]" in last_user:
                self._stream_project_cwd_outside(last_user, tool_msgs)
            elif "[CASE:FILE_TOOLS_AND_SIG]" in last_user:
                self._stream_file_tools_and_sig(last_user, tool_msgs)
            elif "[CASE:SLOW_TOOL_ARGS_STAGE]" in last_user:
                self._stream_slow_tool_args_stage(last_user, tool_msgs)
            elif "[CASE:PS_STOP_GRANDCHILD]" in last_user:
                self._stream_ps_stop_grandchild(last_user, tool_msgs)
            elif "[Background Terminal Finished]" in last_user and "WAKEUP_PAYLOAD_OK" in last_user:
                self._stream_wakeup_turn2()
            elif "[CASE:BG_WAKEUP]" in last_user:
                self._stream_bg_wakeup(tool_msgs)
            elif "[CASE:MANAGE_TERMINAL]" in last_user:
                self._stream_manage_terminal(tool_msgs)
            elif "[CASE:BG_LONG_SURVIVE]" in last_user:
                self._stream_bg_long_survive(tool_msgs)
            elif "[CASE:RW_SCRIPT]" in last_user:
                self._stream_rw_script(last_user, after_user_msgs)
            elif "[CASE:SELECTIVE_BURST]" in last_user:
                self._stream_selective_burst(last_user, tool_msgs)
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

    def _stream_mid_waiting_drop_once(self, key: str) -> None:
        attempt_num = self.server.state.next_mid_waiting_drop_attempt(key)
        with contextlib.suppress(OSError):
            self.wfile.flush()
        if attempt_num == 1:
            time.sleep(0.12)
            with contextlib.suppress(OSError):
                self.connection.setsockopt(
                    socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("hh", 1, 0)
                )
                self.connection.close()
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "RECOVERED_AFTER_200_DROP_OK"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_empty_200_close(self) -> None:
        with contextlib.suppress(OSError):
            self.wfile.flush()
        time.sleep(0.02)
        # Close HTTP 200 SSE stream with zero response tokens and no [DONE].

    def _stream_empty_done(self) -> None:
        with contextlib.suppress(OSError):
            self.wfile.flush()
        time.sleep(0.02)
        self._write_flush(b"data: [DONE]\n\n")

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

    def _stream_compaction_handoff(self, last_user: str) -> None:
        focus_echo = "none"
        if "<compaction_focus>" in last_user and "</compaction_focus>" in last_user:
            focus_echo = (
                last_user.split("<compaction_focus>", 1)[1]
                .split("</compaction_focus>", 1)[0]
                .strip()
            )
        handoff_text = (
            "## 1. User Intent, Goal & Explicit Rules\n"
            f"- Primary goal: verify context compaction pipeline (HANDOFF_ANCHOR_OK, focus={focus_echo}).\n\n"
            "## 2. Current Task State & Active Plan\n"
            "- [x] Initial context turn completed.\n"
            "- [ ] Continue post-compaction verification.\n\n"
            "## 3. Codebase Map & Technical Findings\n"
            "- `backend/src/compaction.rs`: implements 256,000-token self-handoff compaction.\n\n"
            "## 4. Files Modified & Uncommitted Changes\n"
            "- None modified inside temporary test workspace.\n\n"
            "## 5. Dead Ends, Failed Attempts & Verified Traps\n"
            "- None encountered.\n\n"
            "## 6. Active Runtime State (Terminals, Subagents, Servers)\n"
            "- Isolated test backend active.\n\n"
            "## 7. Full Intentions, Mental Model & Next Steps Roadmap\n"
            "- Proceed directly with the next requested verification step."
        )
        time.sleep(0.02)
        self._write_flush(
            _sse_chunk_bytes({"reasoning_content": "Synthesizing 7-section self-handoff document."})
        )
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": handoff_text}, finish_reason="stop"))
        usage_payload = {
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "choices": [],
            "usage": {"prompt_tokens": 4200, "completion_tokens": 350, "total_tokens": 4550},
        }
        self._write_flush(f"data: {json.dumps(usage_payload)}\n\n".encode("utf-8"))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_mid_turn_compact(self) -> None:
        time.sleep(0.02)
        self._write_flush(
            _sse_chunk_bytes({"reasoning_content": "Running Grep and mid-turn Compact together."})
        )
        self._write_flush(
            _sse_tool_call_bytes(
                0,
                call_id="call_mid_grep_1",
                name="Grep",
                arguments=json.dumps({"pattern": "harness2000", "path": "Cargo.toml"}),
            )
        )
        self._write_flush(
            _sse_tool_call_bytes(
                1,
                call_id="call_mid_compact_2",
                name="Compact",
                arguments=json.dumps({"focus": "keep grep anchor"}),
                finish_reason="tool_calls",
            )
        )
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_post_mid_turn_compact(self, last_user: str = "") -> None:
        time.sleep(0.02)
        reply_text = (
            "POST_312K_AUTO_COMPACT_OK"
            if "Automatic emergency compaction triggered at 312,000 tokens" in last_user
            else "POST_MID_TURN_COMPACT_OK"
        )
        self._write_flush(
            _sse_chunk_bytes({"content": reply_text}, finish_reason="stop")
        )
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_simple_text(self, text: str) -> None:
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": text}, finish_reason="stop"))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_autonomy_retry_recover(self, attempt: int) -> None:
        time.sleep(0.02)
        if attempt == 3:
            self._write_flush(_sse_chunk_bytes({"content": "GHOST_TRUNCATED_PREFIX "}))
            return
        self._write_flush(
            _sse_chunk_bytes({"content": "CLEAN_RECOVERED_FINAL"}, finish_reason="stop")
        )
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_thinking_only_after_tools_recover(self, tool_msgs: list[dict]) -> None:
        time.sleep(0.02)
        if len(tool_msgs) == 0:
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_think_only_1",
                    name="List_Agents",
                    arguments="{}",
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        attempt = self.server.state.next_mid_waiting_drop_attempt(
            "THINKING_ONLY_AFTER_TOOLS_RECOVER"
        )
        if attempt == 1:
            self._write_flush(
                _sse_chunk_bytes(
                    {"reasoning_content": "GHOST_THINKING_ONLY_AFTER_TOOLS"},
                    finish_reason="stop",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        self._write_flush(
            _sse_chunk_bytes({"content": "RECOVERED_AFTER_THINKING_ONLY_OK"}, finish_reason="stop")
        )
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_fail_after_bg_wakeup(self) -> None:
        time.sleep(0.02)
        self._write_flush(
            _sse_tool_call_bytes(
                0,
                call_id="call_bg_fail_1",
                name="Background_Terminal",
                arguments=json.dumps(
                    {"command": "Write-Output 'WAKE_AFTER_FAIL_OK'", "wake_on_exit": True}
                ),
                finish_reason="tool_calls",
            )
        )
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_async_subagent_fail_notify(self, tool_msgs: list[dict]) -> None:
        time.sleep(0.02)
        if len(tool_msgs) == 0:
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_spawn_fail_1",
                    name="Spawn_Subagent",
                    arguments=json.dumps(
                        {
                            "name": "doomed-worker",
                            "task": "[CASE:INSTANT_401_FAIL]",
                            "wait": False,
                        }
                    ),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        self._write_flush(_sse_chunk_bytes({"content": "SPAWNED_ASYNC"}, finish_reason="stop"))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_auto_compact_312k(self) -> None:
        time.sleep(0.02)
        self._write_flush(
            _sse_tool_call_bytes(
                0,
                call_id="call_312k_find_1",
                name="Find_Files",
                arguments=json.dumps({"pattern": "Cargo.toml"}),
                finish_reason="tool_calls",
            )
        )
        usage_payload = {
            "id": "chatcmpl-mock",
            "object": "chat.completion.chunk",
            "choices": [],
            "usage": {
                "prompt_tokens": 310000,
                "completion_tokens": 5000,
                "total_tokens": 315000,
            },
        }
        self._write_flush(f"data: {json.dumps(usage_payload)}\n\n".encode("utf-8"))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_notify_owner_urgent_case(
        self, tool_msgs: list[dict], reason: str, duration_minutes: float, reply: str
    ) -> None:
        time.sleep(0.02)
        if len(tool_msgs) == 0:
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_urgent_owner_1",
                    name="Notify_Owner_Urgent",
                    arguments=json.dumps(
                        {"reason": reason, "duration_minutes": duration_minutes}
                    ),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        self._write_flush(_sse_chunk_bytes({"content": reply}, finish_reason="stop"))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_schedule_wakeup_case(
        self, tool_msgs: list[dict], delay_secs: int, reason: str, reply: str
    ) -> None:
        time.sleep(0.02)
        if len(tool_msgs) == 0:
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_sched_wake_1",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"delay_secs": delay_secs, "reason": reason}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        self._write_flush(_sse_chunk_bytes({"content": reply}, finish_reason="stop"))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_delete_terminal_purge(self, tool_msgs: list[dict]) -> None:
        time.sleep(0.02)
        if len(tool_msgs) == 0:
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_del_term_start_1",
                    name="Background_Terminal",
                    arguments=json.dumps({"command": "Start-Sleep -Seconds 45", "wake_on_exit": True}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if len(tool_msgs) == 1:
            raw_start = str(tool_msgs[0].get("content", ""))
            m_tid = re.search(r"(term-[0-9a-fA-F-]+)", raw_start)
            term_id = m_tid.group(1) if m_tid else "missing"
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_del_term_purge_2",
                    name="Delete_Terminal",
                    arguments=json.dumps({"terminal_id": term_id}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        self._write_flush(
            _sse_chunk_bytes({"content": f"TERMINAL_PURGED_OK::{tool_msgs[1].get('content', '')}"}, finish_reason="stop")
        )
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_project_cwd_outside(self, last_user: str, tool_msgs: list[dict]) -> None:
        params = _extract_case_json(last_user, "[CASE:PROJECT_CWD_AND_OUTSIDE]")
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"reasoning_content": "Inspecting project CWD and outside files."}))
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_proj_pwd",
                    name="Powershell",
                    arguments=json.dumps({"command": "(Get-Location).Path"}),
                )
            )
            self._write_flush(
                _sse_tool_call_bytes(
                    1,
                    call_id="call_outside_w",
                    name="Write_File",
                    arguments=json.dumps({"path": params.get("outside_write", ""), "content": "OUTSIDE_WRITE_OK\n"}),
                )
            )
            self._write_flush(
                _sse_tool_call_bytes(
                    2,
                    call_id="call_outside_r",
                    name="Read_File",
                    arguments=json.dumps({"path": params.get("outside_read", "")}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Project CWD and outside access verified."}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_file_tools_and_sig(self, last_user: str, tool_msgs: list[dict]) -> None:
        params = _extract_case_json(last_user, "[CASE:FILE_TOOLS_AND_SIG]")
        target_file = params.get("file", "")
        bin_file = params.get("bin", "")
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"reasoning_content": "Planning UTF-8 multi-step file operations."}))
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_sig_write_1",
                    name="Write_File",
                    arguments='{"path":',
                    extra_content={"google": {"thought_signature": "sig_123"}},
                )
            )
            time.sleep(0.015)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    arguments=json.dumps(target_file) + ',"content":',
                )
            )
            time.sleep(0.015)
            file_body = f"line1\n{CYRILLIC_SAMPLE}\nline3\nline4\n"
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    arguments=json.dumps(file_body, ensure_ascii=False) + "}",
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if len(tool_msgs) == 1:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_edit_2",
                    name="Edit_File",
                    arguments=json.dumps(
                        {"path": target_file, "target": "line3", "replacement": "line3_edited"}
                    ),
                )
            )
            self._write_flush(
                _sse_tool_call_bytes(
                    1,
                    call_id="call_bin_3",
                    name="Read_File",
                    arguments=json.dumps({"path": bin_file}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if len(tool_msgs) == 3:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_read_4",
                    name="Read_File",
                    arguments=json.dumps({"path": target_file, "start_line": 2, "end_line": 3}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Multi-step file tools completed."}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_slow_tool_args_stage(self, last_user: str, tool_msgs: list[dict]) -> None:
        params = _extract_case_json(last_user, "[CASE:SLOW_TOOL_ARGS_STAGE]")
        out_file = params.get("file", "")
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"reasoning_content": "Planning calculator steps."}))
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"content": "### Plan\n- [ ] 1. Write file"}))
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_slow_args_1",
                    name="Write_File",
                    arguments='{"path":',
                )
            )
            time.sleep(0.14)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    arguments=json.dumps(out_file) + ',"content":',
                )
            )
            time.sleep(0.14)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    arguments='"slow_tool_args_ok"}',
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Done."}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_ps_stop_grandchild(self, last_user: str, tool_msgs: list[dict]) -> None:
        params = _extract_case_json(last_user, "[CASE:PS_STOP_GRANDCHILD]")
        pid_file = params.get("pid_file", "")
        pid_tmp = pid_file + ".tmp"
        if len(tool_msgs) == 0:
            pf_esc = pid_file.replace("'", "''")
            pt_esc = pid_tmp.replace("'", "''")
            ps_cmd = (
                "$p = Start-Process -FilePath 'powershell.exe' "
                "-ArgumentList '-NoLogo','-NoProfile','-NonInteractive','-Command','Start-Sleep -Seconds 30' "
                "-PassThru -WindowStyle Hidden; "
                f"[System.IO.File]::WriteAllText('{pt_esc}', $p.Id.ToString()); "
                f"[System.IO.File]::Move('{pt_esc}', '{pf_esc}'); "
                "Start-Sleep -Seconds 30"
            )
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"reasoning_content": "Spawning grandchild powershell for stop test."}))
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_ps_stop_1",
                    name="Powershell",
                    arguments=json.dumps({"command": ps_cmd, "timeout_ms": 60000}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Powershell stop test completed."}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_bg_wakeup(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_bg_wake_1",
                    name="Background_Terminal",
                    arguments=json.dumps(
                        {
                            "command": "Write-Output 'WAKEUP_PAYLOAD_OK'; Start-Sleep -Milliseconds 300",
                            "wake_on_exit": True,
                        }
                    ),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Background wakeup task started."}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_wakeup_turn2(self) -> None:
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Autonomous wakeup handled: WAKEUP_PAYLOAD_OK"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_manage_terminal(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_mgmt_start_1",
                    name="Background_Terminal",
                    arguments=json.dumps(
                        {
                            "command": "Write-Output 'LINE_ONE'; Start-Sleep -Seconds 30",
                            "wake_on_exit": True,
                        }
                    ),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return

        first_out = str(tool_msgs[0].get("content", ""))
        m = re.search(r"term-[0-9a-fA-F]{8}", first_out)
        term_id = m.group(0) if m else "term-missing"

        if len(tool_msgs) == 1:
            time.sleep(0.45)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_mgmt_list_2",
                    name="Manage_Terminal",
                    arguments=json.dumps({"action": "list"}),
                )
            )
            self._write_flush(
                _sse_tool_call_bytes(
                    1,
                    call_id="call_mgmt_read_3",
                    name="Manage_Terminal",
                    arguments=json.dumps({"action": "read", "terminal_id": term_id}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return

        if len(tool_msgs) == 3:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_mgmt_kill_4",
                    name="Manage_Terminal",
                    arguments=json.dumps({"action": "kill", "terminal_id": term_id}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return

        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Manage_Terminal lifecycle verified."}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_bg_long_survive(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_bg_long_1",
                    name="Background_Terminal",
                    arguments=json.dumps({"command": "Start-Sleep -Seconds 60", "wake_on_exit": True}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "Long background terminal started."}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_rw_script(self, last_user: str, after_user_msgs: list[dict]) -> None:
        params = _extract_case_json(last_user, "[CASE:RW_SCRIPT]")
        steps = params.get("steps") or []
        delay_s = max(0.005, float(params.get("delay_ms", 15)) / 1000.0)
        round_idx = sum(1 for m in after_user_msgs if m.get("role") == "assistant")
        if round_idx < len(steps):
            batch = steps[round_idx]
            time.sleep(delay_s)
            if round_idx == 0 and params.get("step_thinking"):
                self._write_flush(_sse_chunk_bytes({"reasoning_content": str(params["step_thinking"])}))
            if round_idx == 0 and params.get("step_content"):
                self._write_flush(_sse_chunk_bytes({"content": str(params["step_content"])}))
            for tc_idx, call in enumerate(batch):
                self._write_flush(
                    _sse_tool_call_bytes(
                        tc_idx,
                        call_id=f"call_rw_{round_idx}_{tc_idx}",
                        name=call["name"],
                        arguments=json.dumps(call["args"], ensure_ascii=False),
                        finish_reason="tool_calls" if tc_idx == len(batch) - 1 else None,
                    )
                )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(delay_s)
        self._write_flush(_sse_chunk_bytes({"content": str(params.get("reply", "Script done."))}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_selective_burst(self, last_user: str, tool_msgs: list[dict]) -> None:
        params = _extract_case_json(last_user, "[CASE:SELECTIVE_BURST]")
        tag = str(params.get("tag", "BURST"))
        delay_s = float(params.get("delay_s", 0.04))
        if len(tool_msgs) == 0:
            time.sleep(delay_s)
            think_burst = b"".join(
                _sse_chunk_bytes({"reasoning_content": f"{tag}_T{i}|"}) for i in range(12)
            )
            self._write_flush(think_burst)
            time.sleep(0.025)
            content_burst = b"".join(
                _sse_chunk_bytes({"content": f"{tag}_C{i}|"}) for i in range(12)
            )
            self._write_flush(content_burst)
            time.sleep(0.025)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id=f"call_sel_{tag}",
                    name="List_Agents",
                    arguments=json.dumps({"all": False}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.015)
        self._write_flush(_sse_chunk_bytes({"content": f"DONE_{tag}"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_task_auto_verify_initial(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_task_add_3",
                    name="Manage_Tasks",
                    arguments=json.dumps({"action": "add", "content": "[TASK_VERIFY_MULTI_3]"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "INITIAL_WORK_DONE"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_task_verification_wakeup(
        self, last_user: str, tool_msgs: list[dict], messages: list[dict] | None = None
    ) -> None:
        prompt_head = last_user.split("<chat_tasks>", 1)[0]
        if "[TASK_NO_PROGRESS_LOOP]" in prompt_head:
            time.sleep(0.01)
            self._write_flush(_sse_chunk_bytes({"content": "NO_PROGRESS_LOOP_REPLY"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        if "[TASK_SLOW_WAKEUP_STOP]" in prompt_head:
            for idx in range(30):
                self._write_flush(_sse_chunk_bytes({"content": f"VERIFY_SLOW_{idx} "}))
                time.sleep(0.08)
            self._write_flush(b"data: [DONE]\n\n")
            return

        if "[TASK_WAIT_ESCAPE_1]" in prompt_head:
            saw_short_timer = any(
                m.get("role") == "assistant"
                and "SHORT_TIMER_FIRED_NO_COMPLETE" in str(m.get("content", ""))
                for m in (messages or [])
            )
            if not saw_short_timer:
                if len(tool_msgs) == 0:
                    time.sleep(0.02)
                    self._write_flush(
                        _sse_tool_call_bytes(
                            0,
                            call_id="call_task_wait_escape",
                            name="Manage_Tasks",
                            arguments=json.dumps({"action": "wait", "reason": "waiting timer"}),
                            finish_reason="tool_calls",
                        )
                    )
                    self._write_flush(b"data: [DONE]\n\n")
                    return
                if len(tool_msgs) == 1:
                    time.sleep(0.02)
                    self._write_flush(
                        _sse_tool_call_bytes(
                            0,
                            call_id="call_short_reset_timer",
                            name="Schedule_Wakeup",
                            arguments=json.dumps({"delay_secs": 2, "reason": "short_reset_wait_timer"}),
                            finish_reason="tool_calls",
                        )
                    )
                    self._write_flush(b"data: [DONE]\n\n")
                    return
                time.sleep(0.02)
                self._write_flush(_sse_chunk_bytes({"content": "WAIT_ESCAPE_ARMED"}))
                self._write_flush(b"data: [DONE]\n\n")
                return

            if len(tool_msgs) == 0:
                time.sleep(0.02)
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_task_wait_complete_all",
                        name="Manage_Tasks",
                        arguments=json.dumps({"action": "complete_all"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            if len(tool_msgs) == 1:
                time.sleep(0.02)
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_task_wait_cancel_timers",
                        name="Schedule_Wakeup",
                        arguments=json.dumps({"action": "cancel_all"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"content": "TASK_WAKEUP_RESUMED_AFTER_TIMER_OK"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        if "[TASK_VERIFY_MULTI_1]" in prompt_head:
            if len(tool_msgs) == 0:
                short_id = ""
                for line in prompt_head.splitlines():
                    s = line.strip()
                    if s.startswith("- [") and "[TASK_VERIFY_MULTI_1]" in s:
                        short_id = s.split("[", 1)[1].split("]", 1)[0]
                        break
                time.sleep(0.02)
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_task_complete_1",
                        name="Manage_Tasks",
                        arguments=json.dumps({"action": "complete", "task_id": short_id}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"content": "PARTIAL_VERIFY_1_DONE"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        if "[TASK_VERIFY_REOPEN_TARGET]" in prompt_head:
            saw_reopen_reply = any(
                m.get("role") == "assistant"
                and "REOPEN_TARGET_TRIGGERED_OK" in str(m.get("content", ""))
                for m in (messages or [])
            )
            if not saw_reopen_reply:
                if len(tool_msgs) == 0:
                    time.sleep(0.02)
                    self._write_flush(
                        _sse_tool_call_bytes(
                            0,
                            call_id="call_reopen_complete_all_first",
                            name="Manage_Tasks",
                            arguments=json.dumps({"action": "complete_all"}),
                            finish_reason="tool_calls",
                        )
                    )
                    self._write_flush(b"data: [DONE]\n\n")
                    return
                if len(tool_msgs) == 1:
                    short_id = ""
                    for line in prompt_head.splitlines():
                        s = line.strip()
                        if s.startswith("- [") and "[TASK_VERIFY_REOPEN_TARGET]" in s:
                            short_id = s.split("[", 1)[1].split("]", 1)[0]
                            break
                    time.sleep(0.02)
                    self._write_flush(
                        _sse_tool_call_bytes(
                            0,
                            call_id="call_reopen_single_target",
                            name="Manage_Tasks",
                            arguments=json.dumps(
                                {
                                    "action": "reopen",
                                    "task_id": short_id,
                                    "note": "Edge case failed on pass 1",
                                }
                            ),
                            finish_reason="tool_calls",
                        )
                    )
                    self._write_flush(b"data: [DONE]\n\n")
                    return
                time.sleep(0.02)
                self._write_flush(_sse_chunk_bytes({"content": "REOPEN_TARGET_TRIGGERED_OK"}))
                self._write_flush(b"data: [DONE]\n\n")
                return

        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_task_complete_all",
                    name="Manage_Tasks",
                    arguments=json.dumps({"action": "complete_all"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "ALL_TASKS_VERIFIED_DONE"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_final_verification_wakeup(
        self, last_user: str, tool_msgs: list[dict]
    ) -> None:
        if "[TASK_VERIFY_REOPEN_TARGET]" in last_user and "Pass #1" in last_user:
            if len(tool_msgs) == 0:
                short_id = ""
                for line in last_user.splitlines():
                    s = line.strip()
                    if "[TASK_VERIFY_REOPEN_TARGET]" in s and s.startswith("- ["):
                        # Format in <chat_tasks>: - [x] [short_id] [TASK_VERIFY_REOPEN_TARGET]
                        after_box = s.split("]", 1)[1].strip()
                        if after_box.startswith("[") and "]" in after_box:
                            short_id = after_box.split("[", 1)[1].split("]", 1)[0]
                            break
                time.sleep(0.02)
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_final_verify_reopen",
                        name="Manage_Tasks",
                        arguments=json.dumps(
                            {
                                "action": "reopen",
                                "task_id": short_id,
                                "note": "Edge case failed on pass 1",
                            }
                        ),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            time.sleep(0.02)
            self._write_flush(_sse_chunk_bytes({"content": "FINAL_VERIFY_PASS_1_REOPENED"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_final_verify_pass",
                    name="Manage_Tasks",
                    arguments=json.dumps(
                        {
                            "action": "verify_pass",
                            "note": "Verified build, tests, and edge cases",
                        }
                    ),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "FINAL_VERIFICATION_PASSED_OK"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_task_recovery_wakeup(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_task_recovery_complete_all",
                    name="Manage_Tasks",
                    arguments=json.dumps({"action": "complete_all"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "TASK_RECOVERY_COMPLETED_OK"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_task_wait_countdown_case(
        self, last_user: str, tool_msgs: list[dict]
    ) -> None:
        n = len(tool_msgs)
        if "[STEP:REWIND_T1]" in last_user:
            if n == 0:
                time.sleep(0.02)
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_rwt1_wait",
                        name="Manage_Tasks",
                        arguments=json.dumps({"action": "wait", "reason": "Pause snapshot T1"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            self._write_flush(_sse_chunk_bytes({"content": "REWIND_T1_WAIT_OK"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        if "[STEP:WAIT_NO_TIMER]" in last_user:
            if n == 0:
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_twcg_add",
                        name="Manage_Tasks",
                        arguments=json.dumps({"action": "add", "content": "[TASK_WAIT_TIMER_GATE]"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            if n == 1:
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_twcg_wait_1",
                        name="Manage_Tasks",
                        arguments=json.dumps({"action": "wait", "reason": "Waiting for async subagent"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            self._write_flush(_sse_chunk_bytes({"content": "WAIT_NO_TIMER_ARMED"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        if "[STEP:WAIT_WITH_TIMER]" in last_user:
            if n == 0:
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_twcg_wait_2",
                        name="Manage_Tasks",
                        arguments=json.dumps({"action": "wait", "reason": "Waiting for 120s timer"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            if n == 1:
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_twcg_timer_120",
                        name="Schedule_Wakeup",
                        arguments=json.dumps({"delay_secs": 120, "reason": "gate_timer_120"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            self._write_flush(_sse_chunk_bytes({"content": "WAIT_WITH_TIMER_ARMED"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        if "[STEP:WAIT_CLEAR_TIMER]" in last_user:
            if n == 0:
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_twcg_wait_3",
                        name="Manage_Tasks",
                        arguments=json.dumps({"action": "wait", "reason": "Waiting without timer"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            if n == 1:
                self._write_flush(
                    _sse_tool_call_bytes(
                        0,
                        call_id="call_twcg_cancel_timers",
                        name="Schedule_Wakeup",
                        arguments=json.dumps({"action": "cancel_all"}),
                        finish_reason="tool_calls",
                    )
                )
                self._write_flush(b"data: [DONE]\n\n")
                return
            self._write_flush(_sse_chunk_bytes({"content": "WAIT_TIMER_CLEARED"}))
            self._write_flush(b"data: [DONE]\n\n")
            return

        self._write_flush(_sse_chunk_bytes({"content": "WAIT_GATE_FALLBACK"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_tasks_wait_escape_hatch(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_tweh_add",
                    name="Manage_Tasks",
                    arguments=json.dumps({"action": "add", "content": "[TASK_WAIT_ESCAPE_1]"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if len(tool_msgs) == 1:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_tweh_long_timer",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"delay_secs": 120, "reason": "long_timer_120s"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        time.sleep(0.02)
        self._write_flush(_sse_chunk_bytes({"content": "INITIAL_TASK_AND_LONG_TIMER_SET"}))
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_task_mid_turn_wakeup_clears_wait(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_mtw_bg_term",
                    name="Background_Terminal",
                    arguments=json.dumps(
                        {
                            "command": "Write-Output MID_TURN_WAIT_CLEAR_TERM",
                            "wake_on_exit": True,
                        }
                    ),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if len(tool_msgs) == 1:
            # Wait long enough for the fast background terminal to finish and enqueue
            # its wakeup notice while this LLM step is still thinking, reproducing the
            # race where Manage_Tasks(wait) runs right before mid-turn wakeup drain.
            time.sleep(1.2)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_mtw_wait",
                    name="Manage_Tasks",
                    arguments=json.dumps({"action": "wait", "reason": "Waiting for bg term"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        self._stream_simple_text("MID_TURN_WAKEUP_FALLBACK")

    def _stream_task_gemini_filter_after_wait(self, tool_msgs: list[dict]) -> None:
        if len(tool_msgs) == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_gf_wait",
                    name="Manage_Tasks",
                    arguments=json.dumps({"action": "wait", "reason": "Waiting on worker"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        self._stream_simple_text(GEMINI_FILTER_BLOCK_STUB)

    def _stream_schedule_wakeup_list_and_cancel(self, tool_msgs: list[dict]) -> None:
        n = len(tool_msgs)
        if n == 0:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_swlc_add_1",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"delay_secs": 120, "reason": "timer_alpha_120"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if n == 1:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_swlc_add_2",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"delay_secs": 120, "reason": "timer_beta_120"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if n == 2:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_swlc_list_1",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"action": "list"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if n == 3:
            list_out = str(tool_msgs[2].get("content", ""))
            m = re.search(r"- \[([^\]]+)\]", list_out)
            first_tid = m.group(1) if m else ""
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_swlc_cancel_1",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"action": "cancel", "timer_id": first_tid}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if n == 4:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_swlc_list_2",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"action": "list"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if n == 5:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_swlc_cancel_all",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"action": "cancel_all"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return
        if n == 6:
            time.sleep(0.02)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id="call_swlc_list_3",
                    name="Schedule_Wakeup",
                    arguments=json.dumps({"action": "list"}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return

        list_1 = str(tool_msgs[2].get("content", ""))
        cancel_1 = str(tool_msgs[3].get("content", ""))
        list_2 = str(tool_msgs[4].get("content", ""))
        cancel_all = str(tool_msgs[5].get("content", ""))
        list_3 = str(tool_msgs[6].get("content", ""))
        summary = {
            "list_1_has_two": "Active scheduled wakeups (2):" in list_1
            and "timer_alpha_120" in list_1
            and "timer_beta_120" in list_1,
            "cancel_1_ok": "Cancelled scheduled wakeup" in cancel_1,
            "list_2_has_one": "Active scheduled wakeups (1):" in list_2,
            "cancel_all_ok": "Cancelled 1 scheduled wakeup(s)" in cancel_all,
            "list_3_empty": "No active scheduled wakeups" in list_3,
        }
        time.sleep(0.02)
        self._write_flush(
            _sse_chunk_bytes({"content": f"SCHEDULE_LIST_CANCEL_RESULT:{json.dumps(summary)}"})
        )
        self._write_flush(b"data: [DONE]\n\n")

    def _stream_loop_guard_8x(self, last_user: str, tool_msgs: list[dict]) -> None:
        params = _extract_case_json(last_user, "[CASE:LOOP_GUARD_8X]")
        target_path = str(params.get("path", ""))
        n = len(tool_msgs)
        if n < 8:
            time.sleep(0.015)
            self._write_flush(
                _sse_tool_call_bytes(
                    0,
                    call_id=f"call_loop_guard_{n}",
                    name="Read_File",
                    arguments=json.dumps({"path": target_path}),
                    finish_reason="tool_calls",
                )
            )
            self._write_flush(b"data: [DONE]\n\n")
            return

        outputs = [str(m.get("content", "")) for m in tool_msgs[:8]]
        summary = {
            "count": n,
            "no_warn_before_5": all("[LOOP GUARD" not in out for out in outputs[:4]),
            "warn_at_5": "[LOOP GUARD WARNING]" in outputs[4],
            "warn_at_6": "[LOOP GUARD WARNING]" in outputs[5],
            "warn_at_7": "[LOOP GUARD WARNING]" in outputs[6],
            "stop_at_8": "[LOOP GUARD STOPPED]" in outputs[7],
        }
        time.sleep(0.02)
        self._write_flush(
            _sse_chunk_bytes({"content": f"LOOP_GUARD_RESULT:{json.dumps(summary)}"})
        )
        self._write_flush(b"data: [DONE]\n\n")


def _rmtree_force(path: str) -> None:
    if not os.path.exists(path):
        return
    last_exc: Exception | None = None
    for _ in range(20):
        for root, dirs, files in os.walk(path, topdown=False):
            for name in files:
                fp = os.path.join(root, name)
                try:
                    os.chmod(fp, stat.S_IWRITE | stat.S_IREAD)
                except OSError:
                    pass
            for name in dirs:
                dp = os.path.join(root, name)
                try:
                    os.chmod(dp, stat.S_IWRITE | stat.S_IREAD | stat.S_IEXEC)
                except OSError:
                    pass
        try:
            shutil.rmtree(path, ignore_errors=False)
            return
        except PermissionError as exc:
            last_exc = exc
            time.sleep(0.1)
    if last_exc is not None:
        raise last_exc


@contextlib.contextmanager
def temp_dir_force(prefix: str):
    path = tempfile.mkdtemp(prefix=prefix)
    try:
        yield path
    finally:
        _rmtree_force(path)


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
    extra_headers: dict[str, str] | None = None,
) -> tuple[int, dict | list | None]:
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    req = urllib.request.Request(base_url + path, data=data, method=method)
    if data is not None:
        req.add_header("Content-Type", "application/json")
    if extra_headers:
        for k, v in extra_headers.items():
            req.add_header(k, v)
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


def http_bytes(
    base_url: str,
    path: str,
    timeout: float = 20.0,
) -> tuple[int, dict[str, str], bytes]:
    req = urllib.request.Request(base_url + path, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            headers = {k.lower(): v for k, v in resp.headers.items()}
            return resp.status, headers, resp.read()
    except urllib.error.HTTPError as exc:
        headers = {k.lower(): v for k, v in exc.headers.items()}
        return exc.code, headers, exc.read()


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


PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
STILL_ACTIVE = 259


def is_pid_alive(pid: int) -> bool:
    if pid <= 0:
        return False
    if sys.platform != "win32":
        try:
            os.kill(pid, 0)
            return True
        except OSError:
            return False
    kernel32 = ctypes.windll.kernel32
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, int(pid))
    if not handle:
        return False
    try:
        exit_code = ctypes.c_ulong(0)
        ok = kernel32.GetExitCodeProcess(handle, ctypes.byref(exit_code))
        if not ok:
            return False
        return exit_code.value == STILL_ACTIVE
    finally:
        kernel32.CloseHandle(handle)


def wait_pid_dead(pid: int, timeout: float = 2.0) -> bool:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if not is_pid_alive(pid):
            return True
        time.sleep(0.05)
    return not is_pid_alive(pid)


class GlobalEventsSubscriber:
    """Background SSE listener for GET /api/events."""

    def __init__(self, base_url: str, path: str = "/api/events") -> None:
        self.base_url = base_url
        self.path = path
        self.events: list[tuple[str, dict | str]] = []
        self._cond = threading.Condition()
        self._stop = threading.Event()
        self._connected = threading.Event()
        self._resp = None
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self, timeout: float = 5.0) -> bool:
        self._thread.start()
        return self._connected.wait(timeout=timeout)

    def stop(self) -> None:
        self._stop.set()
        resp = self._resp
        if resp is not None:
            try:
                resp.close()
            except Exception:
                pass
        self._thread.join(timeout=2.0)

    def _run(self) -> None:
        while not self._stop.is_set():
            try:
                req = urllib.request.Request(self.base_url + self.path, method="GET")
                req.add_header("Accept", "text/event-stream")
                with urllib.request.urlopen(req, timeout=15.0) as resp:
                    self._resp = resp
                    self._connected.set()
                    event_name = "message"
                    data_lines: list[str] = []
                    while not self._stop.is_set():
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
                                with self._cond:
                                    self.events.append((event_name, parsed))
                                    self._cond.notify_all()
                                event_name = "message"
                                data_lines = []
                            continue
                        if line.startswith(":"):
                            continue
                        if line.startswith("event:"):
                            event_name = line[6:].strip()
                        elif line.startswith("data:"):
                            data_lines.append(line[5:].lstrip())
            except Exception:
                if not self._stop.is_set():
                    time.sleep(0.1)
            finally:
                self._resp = None

    def wait_for(self, predicate, timeout: float = 8.0):
        deadline = time.monotonic() + timeout
        with self._cond:
            while True:
                for ev_name, payload in self.events:
                    if predicate(ev_name, payload):
                        return ev_name, payload
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return None
                self._cond.wait(timeout=remaining)

    def snapshot(self) -> list[tuple[str, dict | str]]:
        with self._cond:
            return list(self.events)


def verify_stage_timings(
    logger: SuiteLogger,
    prefix: str,
    timings: dict | None,
    require_thinking: bool,
    require_running_tool: bool = False,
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
    if require_running_tool:
        expected_stages.append("running_tool")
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

    with (
        temp_dir_force(prefix="harness2000_test_") as tmpdir,
        temp_dir_force(prefix="harness_proj_a_") as raw_dir_a,
        temp_dir_force(prefix="harness_outside_b_") as raw_dir_b,
    ):
        dir_a = os.path.realpath(raw_dir_a)
        dir_b = os.path.realpath(raw_dir_b)
        test_db = os.path.join(tmpdir, "test_harness.db")
        test_snapshots_dir = os.path.join(tmpdir, "test_harness_snapshots")
        test_attachments_dir = os.path.join(tmpdir, "test_harness_attachments")
        test_log = os.path.join(tmpdir, "test_AppLogs.txt")
        test_config_dir = os.path.join(tmpdir, "test_config")
        proc_out_path = os.path.join(tmpdir, "backend_stdout.log")
        events_sub: GlobalEventsSubscriber | None = None

        cmd = resolve_backend_command(exe_path, logger)
        env = os.environ.copy()
        env["HARNESS_HOST"] = "127.0.0.1"
        env["HARNESS_PORT"] = str(backend_port)
        env["HARNESS_DB_PATH"] = test_db
        env["HARNESS_ATTACHMENTS_DIR"] = test_attachments_dir
        env["HARNESS_LOG_PATH"] = test_log
        env["HARNESS_CONFIG_DIR"] = test_config_dir
        env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
        env["HARNESS_DISABLE_USAGE_GUARD"] = "1"
        env["HARNESS_TASK_RETRY_BACKOFF_MS"] = "350,150,150,150,150"
        env["HARNESS_FILTER_WAKEUP_DELAY_MS"] = "200"
        env["NO_PROXY"] = "127.0.0.1,localhost,127.0.0.2,::1"
        env["no_proxy"] = "127.0.0.1,localhost,127.0.0.2,::1"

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

            logger.check(
                "startup auto-creates config/rules and config/skills directories",
                os.path.isdir(os.path.join(test_config_dir, "rules"))
                and os.path.isdir(os.path.join(test_config_dir, "skills")),
                f"config_dir={test_config_dir}",
            )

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
                "turn 2 receives system prompt + prior user + assistant without thinking",
                status == 200
                and err2 is None
                and len(done2) == 1
                and len(sent_messages) == 4
                and sent_messages[0].get("role") == "system"
                and sent_messages[1].get("role") == "user"
                and sent_messages[2].get("role") == "assistant"
                and sent_messages[2].get("content") == EXPECTED_MARKDOWN_CYRILLIC
                and "thinking" not in sent_messages[2]
                and sent_messages[3].get("role") == "user"
                and not has_reasoning_effort,
                f"sent_count={len(sent_messages)} roles={[m.get('role') for m in sent_messages]} reasoning_effort_present={has_reasoning_effort}",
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
                timeout=25.0,
            )
            step_resets_nd = [p for name, p in events_nd if name == "step_reset" and isinstance(p, dict)]
            err_events_nd = [p for name, p in events_nd if name == "error" and isinstance(p, dict)]
            done_nd = [p for name, p in events_nd if name == "done" and isinstance(p, dict)]
            code, detail_nd = http_json(base_url, "GET", f"/api/chats/{chat_nodone_id}")
            logger.check(
                "stream without [DONE] retries with step_reset, emits SSE error, and resets status to idle",
                status == 200
                and err_nd is None
                and len(step_resets_nd) == 5
                and len(err_events_nd) == 1
                and "[DONE]" in str(err_events_nd[0].get("message", ""))
                and len(done_nd) == 0
                and detail_nd.get("chat", {}).get("status") == "idle",
                f"step_resets={len(step_resets_nd)} err_events={err_events_nd} done={done_nd}",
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

            # Rewind while generating must return 409 Conflict.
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
            _, immediate_stop_detail = http_json(base_url, "GET", f"/api/chats/{chat_stop_id}")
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
                and isinstance(immediate_stop_detail, dict)
                and immediate_stop_detail.get("chat", {}).get("status") == "idle"
                and immediate_stop_detail.get("live_turn") is None
                and s_status == 200
                and s_err is None
                and len(s_done) == 1
                and s_done[0].get("stopped") is True
                and stop_detail.get("chat", {}).get("status") == "idle"
                and len(stop_msgs) == 2
                and stop_msgs[1].get("stopped") is True
                and "Partial output start" in stop_msgs[1].get("content", ""),
                f"stop_resp={stop_resp} immediate_status={immediate_stop_detail.get('chat', {}).get('status') if isinstance(immediate_stop_detail, dict) else None} saved_content={stop_msgs[1].get('content') if len(stop_msgs) > 1 else None!r}",
            )

            # 8b. Smart Steer Interrupt (mid-stream abort, clean active-tool finish, non-destructive subagent wait break)
            logger.info("\n=== Smart Steer Interrupt ===")
            _, chat_steer = http_json(base_url, "POST", "/api/chats", {})
            chat_steer_id = chat_steer["id"]
            steer_stream_started = threading.Event()
            steer_t1_holder: dict = {}

            def run_steer_t1() -> None:
                steer_t1_holder["result"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_steer_id}/send",
                    {"content": "[CASE:SLOW_STOP] Long stream before steer"},
                    timeout=20.0,
                    on_event=lambda ev, _p: steer_stream_started.set() if ev == "content" else None,
                )

            t_steer_1 = threading.Thread(target=run_steer_t1, daemon=True)
            t_steer_1.start()
            steer_stream_started.wait(timeout=10.0)

            t_steer_start_ts = time.monotonic()
            st2_code, st2_events, st2_err = http_sse(
                base_url,
                f"/api/chats/{chat_steer_id}/send",
                {"content": "Steer mid-stream redirect"},
                timeout=15.0,
            )
            steer_elapsed_ms = (time.monotonic() - t_steer_start_ts) * 1000.0
            t_steer_1.join(timeout=10.0)
            _, steer_detail = http_json(base_url, "GET", f"/api/chats/{chat_steer_id}")
            steer_msgs = steer_detail.get("messages", []) if isinstance(steer_detail, dict) else []
            logger.check(
                "smart steer aborts active LLM stream immediately, preserves partial turn, and completes new turn",
                st2_code == 200
                and st2_err is None
                and steer_elapsed_ms < 2500.0
                and len(steer_msgs) == 4
                and steer_msgs[0].get("role") == "user"
                and steer_msgs[1].get("role") == "assistant"
                and steer_msgs[1].get("stopped") is True
                and "Partial output start" in steer_msgs[1].get("content", "")
                and steer_msgs[2].get("role") == "user"
                and steer_msgs[2].get("content") == "Steer mid-stream redirect"
                and steer_msgs[3].get("role") == "assistant"
                and steer_msgs[3].get("stopped") is False
                and "Steer mid-stream redirect" in steer_msgs[3].get("content", ""),
                f"st2={st2_code} elapsed_ms={steer_elapsed_ms:.1f} msgs={[(m.get('role'), m.get('stopped'), m.get('content', '')[:30]) for m in steer_msgs]}",
            )

            with tempfile.TemporaryDirectory(prefix="h2k_steer_smart_") as steer_dir:
                _, steer_proj = http_json(
                    base_url, "POST", "/api/projects", {"name": "SteerProj", "path": steer_dir}
                )
                steer_proj_id = steer_proj["id"]
                try:
                    # Smart tool completion: active Powershell tool finishes cleanly, step 2 of Turn 1 is skipped
                    _, chat_tool_steer = http_json(
                        base_url, "POST", "/api/chats", {"project_id": steer_proj_id}
                    )
                    cts_id = chat_tool_steer["id"]
                    tool_marker_path = os.path.join(steer_dir, "active_tool_done.txt")
                    skipped_step_path = os.path.join(steer_dir, "should_not_run_step2.txt")
                    tool_steer_script = {
                        "steps": [
                            [
                                {
                                    "name": "Powershell",
                                    "args": {
                                        "command": "Start-Sleep -Milliseconds 350; Set-Content -Path 'active_tool_done.txt' -Value 'CLEAN_FINISH' -NoNewline"
                                    },
                                }
                            ],
                            [
                                {
                                    "name": "Write_File",
                                    "args": {"path": "should_not_run_step2.txt", "content": "BAD"},
                                }
                            ],
                        ],
                        "reply": "Unreachable turn 1 reply",
                    }
                    tool_started_evt = threading.Event()
                    t_tool_1 = threading.Thread(
                        target=lambda: http_sse(
                            base_url,
                            f"/api/chats/{cts_id}/send",
                            {"content": "[CASE:RW_SCRIPT] " + json.dumps(tool_steer_script)},
                            timeout=20.0,
                            on_event=lambda ev, _p: tool_started_evt.set()
                            if ev == "tool_call_start"
                            else None,
                        ),
                        daemon=True,
                    )
                    t_tool_1.start()
                    tool_started_evt.wait(timeout=10.0)
                    time.sleep(0.05)

                    cts2_code, _, cts2_err = http_sse(
                        base_url,
                        f"/api/chats/{cts_id}/send",
                        {"content": "Follow-up right after active tool"},
                        timeout=20.0,
                    )
                    t_tool_1.join(timeout=10.0)
                    _, cts_detail = http_json(base_url, "GET", f"/api/chats/{cts_id}")
                    cts_msgs = cts_detail.get("messages", []) if isinstance(cts_detail, dict) else []
                    tool_file_val = (
                        open(tool_marker_path, "r", encoding="utf-8").read()
                        if os.path.isfile(tool_marker_path)
                        else ""
                    )
                    logger.check(
                        "smart steer lets in-flight tool finish cleanly without running next tool step",
                        cts2_code == 200
                        and cts2_err is None
                        and tool_file_val == "CLEAN_FINISH"
                        and not os.path.exists(skipped_step_path)
                        and len(cts_msgs) == 4
                        and cts_msgs[2].get("content") == "Follow-up right after active tool"
                        and "Follow-up right after active tool" in cts_msgs[3].get("content", ""),
                        f"cts2={cts2_code} tool_val={tool_file_val!r} step2_exists={os.path.exists(skipped_step_path)} msgs={len(cts_msgs)}",
                    )

                    # Smart subagent wait=true interrupt: unblocks @main immediately while subagent keeps running & notifies on finish
                    _, chat_sub_steer = http_json(
                        base_url, "POST", "/api/chats", {"project_id": steer_proj_id}
                    )
                    css_id = chat_sub_steer["id"]
                    survivor_file = os.path.join(steer_dir, "survivor_sub.txt")
                    sub_inner_script = {
                        "steps": [
                            [
                                {
                                    "name": "Powershell",
                                    "args": {
                                        "command": "Start-Sleep -Milliseconds 500; Set-Content -Path 'survivor_sub.txt' -Value 'SUB_SURVIVED' -NoNewline"
                                    },
                                }
                            ]
                        ],
                        "reply": "Subagent survivor finished report.",
                    }
                    main_wait_script = {
                        "steps": [
                            [
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "survivor",
                                        "task": "[CASE:RW_SCRIPT] " + json.dumps(sub_inner_script),
                                        "wait": True,
                                    },
                                }
                            ]
                        ],
                        "reply": "Main finished waiting normally.",
                    }
                    spawn_started_evt = threading.Event()
                    t_sub_1 = threading.Thread(
                        target=lambda: http_sse(
                            base_url,
                            f"/api/chats/{css_id}/send",
                            {"content": "[CASE:RW_SCRIPT] " + json.dumps(main_wait_script)},
                            timeout=20.0,
                            on_event=lambda ev, _p: spawn_started_evt.set()
                            if ev == "tool_call_start"
                            else None,
                        ),
                        daemon=True,
                    )
                    t_sub_1.start()
                    spawn_started_evt.wait(timeout=10.0)
                    # Wait until @survivor exists and is generating
                    deadline_sub = time.monotonic() + 5.0
                    while time.monotonic() < deadline_sub:
                        _, sw_info = http_json(base_url, "GET", f"/api/chats/{css_id}/subagents")
                        if any(
                            s.get("agent_name") == "survivor"
                            for s in (sw_info.get("subagents", []) if isinstance(sw_info, dict) else [])
                        ):
                            break
                        time.sleep(0.03)

                    css2_code, _, css2_err = http_sse(
                        base_url,
                        f"/api/chats/{css_id}/send",
                        {"content": "Break wait on main without killing survivor"},
                        timeout=15.0,
                    )
                    t_sub_1.join(timeout=10.0)

                    # Wait for @survivor to finish its 500ms job and auto-notify @main
                    survived_and_notified = False
                    deadline_surv = time.monotonic() + 8.0
                    while time.monotonic() < deadline_surv:
                        _, d_css = http_json(base_url, "GET", f"/api/chats/{css_id}")
                        msgs_now = d_css.get("messages", []) if isinstance(d_css, dict) else []
                        has_report = any(
                            "Subagent @survivor Finished Task" in m.get("content", "")
                            for m in msgs_now
                        )
                        if os.path.isfile(survivor_file) and has_report and d_css.get("chat", {}).get("status") == "idle":
                            survived_and_notified = True
                            break
                        time.sleep(0.05)

                    surv_val = (
                        open(survivor_file, "r", encoding="utf-8").read()
                        if os.path.isfile(survivor_file)
                        else ""
                    )
                    logger.check(
                        "smart steer breaks Spawn_Subagent(wait=true) immediately without killing subagent and preserves completion wakeup",
                        css2_code == 200
                        and css2_err is None
                        and surv_val == "SUB_SURVIVED"
                        and survived_and_notified,
                        f"css2={css2_code} surv_val={surv_val!r} notified={survived_and_notified}",
                    )
                finally:
                    http_json(base_url, "DELETE", f"/api/projects/{steer_proj_id}")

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

            # 9c. Projects CRUD + CWD Propagation + Unrestricted Disk Access
            logger.info("\n=== Projects CRUD, CWD & Outside Disk Access ===")
            code, proj_created = http_json(base_url, "POST", "/api/projects", {"path": dir_a})
            proj_id = proj_created.get("id", "") if isinstance(proj_created, dict) else ""
            logger.check(
                "POST /api/projects creates project with normalized dir A path",
                code in (200, 201)
                and isinstance(proj_created, dict)
                and bool(proj_id)
                and os.path.normcase(os.path.abspath(proj_created.get("path", "")))
                == os.path.normcase(os.path.abspath(dir_a)),
                f"status={code} proj={proj_created}",
            )

            code_dup, proj_dup = http_json(
                base_url,
                "POST",
                "/api/projects",
                {"path": f" {dir_a}{os.sep} "},
            )
            logger.check(
                "POST /api/projects deduplicates existing path cleanly",
                code_dup in (200, 201)
                and isinstance(proj_dup, dict)
                and proj_dup.get("id") == proj_id,
                f"status={code_dup} dup_id={proj_dup.get('id') if isinstance(proj_dup, dict) else None}",
            )

            code_patch_p, proj_renamed = http_json(
                base_url,
                "PATCH",
                f"/api/projects/{proj_id}",
                {"name": "Workspace A"},
            )
            logger.check(
                "PATCH /api/projects/:id renames project",
                code_patch_p == 200
                and isinstance(proj_renamed, dict)
                and proj_renamed.get("name") == "Workspace A",
                f"status={code_patch_p} proj={proj_renamed}",
            )

            code_chat_p, chat_proj = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"project_id": proj_id},
            )
            chat_proj_id = chat_proj.get("id", "") if isinstance(chat_proj, dict) else ""
            logger.check(
                "POST /api/chats attaches project_id",
                code_chat_p in (200, 201)
                and isinstance(chat_proj, dict)
                and chat_proj.get("project_id") == proj_id,
                f"status={code_chat_p} chat={chat_proj}",
            )

            outside_read_path = os.path.join(dir_b, "outside_read.txt")
            outside_write_path = os.path.join(dir_b, "outside_write.txt")
            with open(outside_read_path, "w", encoding="utf-8") as f:
                f.write("OUTSIDE_READ_OK\n")

            req_idx_proj = len(mock_state.snapshot_chats())
            prompt_proj = "[CASE:PROJECT_CWD_AND_OUTSIDE] " + json.dumps(
                {"outside_read": outside_read_path, "outside_write": outside_write_path}
            )
            st_p, ev_p, err_p = http_sse(
                base_url,
                f"/api/chats/{chat_proj_id}/send",
                {"content": prompt_proj, "reasoning": "medium"},
            )
            reqs_proj = [
                r
                for r in mock_state.snapshot_chats()[req_idx_proj:]
                if r["body"].get("stream") is True
            ]
            sys_content = ""
            if reqs_proj and reqs_proj[0]["body"].get("messages"):
                first_msg = reqs_proj[0]["body"]["messages"][0]
                if first_msg.get("role") == "system":
                    sys_content = str(first_msg.get("content", ""))

            _, detail_proj = http_json(base_url, "GET", f"/api/chats/{chat_proj_id}")
            proj_msgs = detail_proj.get("messages", []) if isinstance(detail_proj, dict) else []
            proj_blocks = proj_msgs[-1].get("blocks", []) if proj_msgs else []
            tool_blocks_p = {
                b.get("id"): b for b in proj_blocks if isinstance(b, dict) and b.get("type") == "tool_call"
            }

            pwd_out = str(tool_blocks_p.get("call_proj_pwd", {}).get("result", ""))
            outside_w_ok = (
                not tool_blocks_p.get("call_outside_w", {}).get("is_error", True)
                and os.path.isfile(outside_write_path)
                and open(outside_write_path, "r", encoding="utf-8").read() == "OUTSIDE_WRITE_OK\n"
            )
            outside_r_out = str(tool_blocks_p.get("call_outside_r", {}).get("result", ""))

            logger.check(
                "system message includes project dir A path",
                st_p == 200 and err_p is None and dir_a.lower() in sys_content.lower(),
                f"dir_a={dir_a!r} sys_snippet={sys_content[:200]!r}",
            )
            logger.check(
                "Powershell Get-Location returns project dir A",
                not tool_blocks_p.get("call_proj_pwd", {}).get("is_error", True)
                and dir_a.lower() in pwd_out.lower(),
                f"pwd_out={pwd_out!r}",
            )
            logger.check(
                "Read_File and Write_File access outside dir B without sandbox block",
                outside_w_ok
                and not tool_blocks_p.get("call_outside_r", {}).get("is_error", True)
                and "OUTSIDE_READ_OK" in outside_r_out,
                f"outside_w_ok={outside_w_ok} outside_r={outside_r_out!r}",
            )

            # Verify DELETE /api/projects/:id on a temporary project clears chat.project_id
            with tempfile.TemporaryDirectory(prefix="harness_proj_del_") as tmp_del_dir:
                _, p_tmp = http_json(base_url, "POST", "/api/projects", {"path": tmp_del_dir})
                p_tmp_id = p_tmp["id"]
                _, c_tmp = http_json(base_url, "POST", "/api/chats", {"project_id": p_tmp_id})
                del_p_code, _ = http_json(base_url, "DELETE", f"/api/projects/{p_tmp_id}")
                _, c_tmp_after = http_json(base_url, "GET", f"/api/chats/{c_tmp['id']}")
                logger.check(
                    "DELETE /api/projects/:id removes project and sets chat project_id to null",
                    del_p_code in (200, 204)
                    and c_tmp_after.get("chat", {}).get("project_id") is None,
                    f"status={del_p_code} project_id={c_tmp_after.get('chat', {}).get('project_id')}",
                )

            # 9d. Multi-step File Tools + extra_content Echo + Chronological Blocks + Running tool Timing
            logger.info("\n=== Multi-Step File Tools, extra_content & Chronological Blocks ===")
            target_utf8_file = os.path.join(dir_a, "utf8_multi.txt")
            binary_nul_file = os.path.join(dir_b, "binary_nul.bin")
            with open(binary_nul_file, "wb") as bf:
                bf.write(b"ELF\x00\x01\x02\x03binary")

            req_idx_ft = len(mock_state.snapshot_chats())
            prompt_ft = "[CASE:FILE_TOOLS_AND_SIG] " + json.dumps(
                {"file": target_utf8_file, "bin": binary_nul_file}
            )
            st_ft, ev_ft, err_ft = http_sse(
                base_url,
                f"/api/chats/{chat_proj_id}/send",
                {"content": prompt_ft, "reasoning": "medium"},
            )
            ev_ft_names = [n for n, _ in ev_ft]
            done_ft = [p for n, p in ev_ft if n == "done" and isinstance(p, dict)]
            ft_timings = done_ft[-1].get("timings") if done_ft else None
            verify_stage_timings(
                logger,
                "multi-step tool turn",
                ft_timings,
                require_thinking=True,
                require_running_tool=True,
            )

            reqs_ft = [
                r
                for r in mock_state.snapshot_chats()[req_idx_ft:]
                if r["body"].get("stream") is True
            ]
            second_req_msgs = reqs_ft[1]["body"].get("messages", []) if len(reqs_ft) >= 2 else []
            first_hdrs = {
                str(k).lower(): v for k, v in (reqs_ft[0].get("headers", {}) if reqs_ft else {}).items()
            }
            session_id_ok = first_hdrs.get("x-session-id") == chat_proj_id
            sig_echo_ok = False
            tool_id_match_ok = False
            reasoning_echo_ok = False
            for idx_m, m_item in enumerate(second_req_msgs):
                if m_item.get("role") == "assistant" and isinstance(m_item.get("tool_calls"), list):
                    if m_item.get("reasoning_content") == "Planning UTF-8 multi-step file operations.":
                        reasoning_echo_ok = True
                    for tc in m_item["tool_calls"]:
                        if (
                            tc.get("id") == "call_sig_write_1"
                            and tc.get("extra_content") == {"google": {"thought_signature": "sig_123"}}
                        ):
                            sig_echo_ok = True
                            if idx_m + 1 < len(second_req_msgs):
                                next_m = second_req_msgs[idx_m + 1]
                                if (
                                    next_m.get("role") == "tool"
                                    and next_m.get("tool_call_id") == "call_sig_write_1"
                                ):
                                    tool_id_match_ok = True

            logger.check(
                "2nd LLM request sends X-Session-Id, intra-turn reasoning_content, extra_content, and tool_call_id",
                st_ft == 200
                and err_ft is None
                and "tool_call_start" in ev_ft_names
                and "tool_call_result" in ev_ft_names
                and session_id_ok
                and reasoning_echo_ok
                and sig_echo_ok
                and tool_id_match_ok,
                f"len_reqs={len(reqs_ft)} session_id_ok={session_id_ok} reasoning_echo_ok={reasoning_echo_ok} sig_echo_ok={sig_echo_ok} tool_id_match_ok={tool_id_match_ok}",
            )

            _, detail_ft = http_json(base_url, "GET", f"/api/chats/{chat_proj_id}")
            ft_msgs = detail_ft.get("messages", []) if isinstance(detail_ft, dict) else []
            ft_last_blocks = ft_msgs[-1].get("blocks", []) if ft_msgs else []
            ft_block_types = [b.get("type") for b in ft_last_blocks if isinstance(b, dict)]
            ft_tool_map = {
                b.get("id"): b for b in ft_last_blocks if isinstance(b, dict) and b.get("type") == "tool_call"
            }

            with open(target_utf8_file, "r", encoding="utf-8") as tf:
                final_disk_text = tf.read()
            read_ranged_out = str(ft_tool_map.get("call_read_4", {}).get("result", ""))
            bin_err_out = str(ft_tool_map.get("call_bin_3", {}).get("result", ""))

            logger.check(
                "MessageDto.blocks preserves chronological thinking -> tool_call -> content order",
                ft_block_types
                == ["thinking", "tool_call", "tool_call", "tool_call", "tool_call", "content"]
                and ft_tool_map.get("call_sig_write_1", {}).get("extra_content")
                == {"google": {"thought_signature": "sig_123"}},
                f"block_types={ft_block_types}",
            )
            logger.check(
                "Write_File UTF-8 Cyrillic + Edit_File exact patch + Read_File line range + binary NUL reject",
                CYRILLIC_SAMPLE in final_disk_text
                and "line3_edited" in final_disk_text
                and not ft_tool_map.get("call_edit_2", {}).get("is_error", True)
                and ft_tool_map.get("call_bin_3", {}).get("is_error") is True
                and "binary" in bin_err_out.lower()
                and not ft_tool_map.get("call_read_4", {}).get("is_error", True)
                and f"2: {CYRILLIC_SAMPLE}" in read_ranged_out
                and "3: line3_edited" in read_ranged_out
                and "1: line1" not in read_ranged_out
                and "4: line4" not in read_ranged_out,
                f"bin_err={bin_err_out!r} ranged={read_ranged_out!r}",
            )

            # 9d-bis. Real-time per-tool SSE completion (fast Read_File must NOT wait on slow sibling Powershell)
            rt_result_times: dict[str, float] = {}
            rt_t0 = time.perf_counter()

            def on_rt_sse(ev_name: str, ev_payload) -> None:
                if ev_name == "tool_call_result" and isinstance(ev_payload, dict):
                    cid = str(ev_payload.get("id", ""))
                    if cid:
                        rt_result_times[cid] = (time.perf_counter() - rt_t0) * 1000.0

            p_rt_batch = "[CASE:RW_SCRIPT] " + json.dumps(
                {
                    "steps": [
                        [
                            {"name": "Read_File", "args": {"path": target_utf8_file}},
                            {
                                "name": "Powershell",
                                "args": {"command": "Start-Sleep -Milliseconds 700; Write-Output 'slow_done'"},
                            },
                        ]
                    ],
                    "reply": "rt_batch_ok",
                }
            )
            st_rt, _, err_rt = http_sse(
                base_url,
                f"/api/chats/{chat_proj_id}/send",
                {"content": p_rt_batch, "reasoning": "off"},
                on_event=on_rt_sse,
            )
            t_fast_read_ms = rt_result_times.get("call_rw_0_0", 99999.0)
            t_slow_ps_ms = rt_result_times.get("call_rw_0_1", 0.0)
            rt_lead_ms = t_slow_ps_ms - t_fast_read_ms
            logger.check(
                "fast Read_File emits tool_call_result immediately without waiting on slow parallel sibling",
                st_rt == 200
                and err_rt is None
                and "call_rw_0_0" in rt_result_times
                and "call_rw_0_1" in rt_result_times
                and rt_lead_ms >= 350.0,
                f"t_read_ms={t_fast_read_ms:.1f} t_ps_ms={t_slow_ps_ms:.1f} lead_ms={rt_lead_ms:.1f}",
            )

            # 9d-ter. Stage transitions out of Streaming immediately when slow tool_calls deltas begin
            slow_args_file = os.path.join(dir_a, "slow_args_stage.txt")
            sa_t0 = time.perf_counter()
            sa_running_tool_ms: float | None = None
            sa_tool_start_ms: float | None = None

            def on_sa_sse(ev_name: str, ev_payload) -> None:
                nonlocal sa_running_tool_ms, sa_tool_start_ms
                now_ms = (time.perf_counter() - sa_t0) * 1000.0
                if (
                    ev_name == "stage"
                    and isinstance(ev_payload, dict)
                    and ev_payload.get("stage") == "running_tool"
                    and sa_running_tool_ms is None
                ):
                    sa_running_tool_ms = now_ms
                elif ev_name == "tool_call_start" and sa_tool_start_ms is None:
                    sa_tool_start_ms = now_ms

            st_sa, ev_sa, err_sa = http_sse(
                base_url,
                f"/api/chats/{chat_proj_id}/send",
                {
                    "content": "[CASE:SLOW_TOOL_ARGS_STAGE] " + json.dumps({"file": slow_args_file}),
                    "reasoning": "medium",
                },
                on_event=on_sa_sse,
            )
            done_sa = [p for n, p in ev_sa if n == "done" and isinstance(p, dict)]
            sa_stages = (
                done_sa[-1].get("timings", {}).get("stages", [])
                if done_sa and isinstance(done_sa[-1].get("timings"), dict)
                else []
            )
            first_stream_dur = next(
                (int(s.get("duration_ms", 0)) for s in sa_stages if isinstance(s, dict) and s.get("stage") == "streaming"),
                99999,
            )
            first_tool_dur = next(
                (int(s.get("duration_ms", 0)) for s in sa_stages if isinstance(s, dict) and s.get("stage") == "running_tool"),
                0,
            )
            sa_stage_lead_ms = (
                (sa_tool_start_ms - sa_running_tool_ms)
                if sa_running_tool_ms is not None and sa_tool_start_ms is not None
                else -1.0
            )
            logger.check(
                "slow tool_calls argument streaming switches stage from Streaming to RunningTool immediately",
                st_sa == 200
                and err_sa is None
                and sa_stage_lead_ms >= 200.0
                and first_stream_dur < 150
                and first_tool_dur >= 240,
                f"lead_ms={sa_stage_lead_ms:.1f} first_stream_ms={first_stream_dur} first_tool_ms={first_tool_dur}",
            )

            # 9e. Powershell Stop + Job Object Child Tree Termination
            logger.info("\n=== Powershell Stop & Job Object Child Tree Kill ===")
            _, chat_ps = http_json(base_url, "POST", "/api/chats", {"project_id": proj_id})
            chat_ps_id = chat_ps["id"]
            pid_file = os.path.join(tmpdir, "grandchild.pid")
            ps_holder: dict = {}

            def run_ps_stop() -> None:
                ps_holder["result"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_ps_id}/send",
                    {
                        "content": "[CASE:PS_STOP_GRANDCHILD] " + json.dumps({"pid_file": pid_file}),
                        "reasoning": "medium",
                    },
                    timeout=30.0,
                )

            ps_thread = threading.Thread(target=run_ps_stop, daemon=True)
            ps_thread.start()

            grandchild_pid = 0
            pid_deadline = time.monotonic() + 10.0
            while time.monotonic() < pid_deadline:
                if os.path.isfile(pid_file):
                    try:
                        raw_pid = open(pid_file, "r", encoding="utf-8").read().strip()
                        if raw_pid.isdigit():
                            grandchild_pid = int(raw_pid)
                            break
                    except OSError:
                        pass
                time.sleep(0.05)

            pid_alive_before_stop = is_pid_alive(grandchild_pid)
            logger.check(
                "grandchild powershell spawned and alive before stop",
                grandchild_pid > 0 and pid_alive_before_stop,
                f"grandchild_pid={grandchild_pid} alive={pid_alive_before_stop}",
            )

            t_stop_start = time.perf_counter()
            ps_stop_code, ps_stop_resp = http_json(
                base_url, "POST", f"/api/chats/{chat_ps_id}/stop", {}
            )
            ps_thread.join(timeout=8.0)
            stop_elapsed_ms = (time.perf_counter() - t_stop_start) * 1000.0
            ps_st, ps_ev, ps_err = ps_holder.get("result", (0, [], "not finished"))
            ps_done = [p for n, p in ps_ev if n == "done" and isinstance(p, dict)]
            pid_dead_after_stop = wait_pid_dead(grandchild_pid, timeout=2.0)

            _, detail_ps = http_json(base_url, "GET", f"/api/chats/{chat_ps_id}")
            ps_msgs = detail_ps.get("messages", []) if isinstance(detail_ps, dict) else []
            ps_blocks = ps_msgs[-1].get("blocks", []) if ps_msgs else []
            ps_tool_blocks = [b for b in ps_blocks if isinstance(b, dict) and b.get("type") == "tool_call"]
            logger.check(
                "stop kills grandchild tree promptly and persists [Stopped by user] tool result",
                ps_stop_code == 200
                and isinstance(ps_stop_resp, dict)
                and ps_stop_resp.get("stopped") is True
                and ps_st == 200
                and ps_err is None
                and not ps_thread.is_alive()
                and len(ps_done) == 1
                and ps_done[0].get("stopped") is True
                and stop_elapsed_ms < 5000.0
                and pid_dead_after_stop
                and len(ps_msgs) == 2
                and ps_msgs[1].get("stopped") is True
                and len(ps_tool_blocks) == 1
                and ps_tool_blocks[0].get("result") == "[Stopped by user]"
                and ps_tool_blocks[0].get("is_error") is True,
                f"elapsed_ms={stop_elapsed_ms:.1f} pid_dead={pid_dead_after_stop} blocks={ps_tool_blocks}",
            )

            # Subsequent turn in same chat must succeed with valid tool_call_id history
            req_idx_ps_next = len(mock_state.snapshot_chats())
            st_ps_next, ev_ps_next, err_ps_next = http_sse(
                base_url,
                f"/api/chats/{chat_ps_id}/send",
                {"content": "[CASE:MULTI_TURN] Followup after tool stop", "reasoning": "off"},
            )
            done_ps_next = [p for n, p in ev_ps_next if n == "done" and isinstance(p, dict)]
            reqs_ps_next = [
                r
                for r in mock_state.snapshot_chats()[req_idx_ps_next:]
                if r["body"].get("stream") is True
            ]
            followup_msgs = reqs_ps_next[-1]["body"].get("messages", []) if reqs_ps_next else []
            paired_stopped_tool = any(
                m.get("role") == "tool"
                and m.get("tool_call_id") == "call_ps_stop_1"
                and m.get("content") == "[Stopped by user]"
                for m in followup_msgs
            )
            logger.check(
                "subsequent message after stopped tool turn succeeds with intact tool_call_id history",
                st_ps_next == 200
                and err_ps_next is None
                and len(done_ps_next) == 1
                and done_ps_next[0].get("stopped") is False
                and paired_stopped_tool,
                f"status={st_ps_next} paired_stopped_tool={paired_stopped_tool}",
            )

            # 9f. Background_Terminal + Manage_Terminal + Autonomous Wakeup vs Manual Kill
            logger.info("\n=== Background Terminal, Manage_Terminal & Autonomous Wakeup ===")
            # Manage_Terminal(list / read / kill) inside a turn
            _, chat_mgmt = http_json(base_url, "POST", "/api/chats", {"project_id": proj_id})
            chat_mgmt_id = chat_mgmt["id"]
            st_mg, ev_mg, err_mg = http_sse(
                base_url,
                f"/api/chats/{chat_mgmt_id}/send",
                {"content": "[CASE:MANAGE_TERMINAL] Manage background terminal", "reasoning": "off"},
                timeout=30.0,
            )
            done_mg = [p for n, p in ev_mg if n == "done" and isinstance(p, dict)]
            _, detail_mg = http_json(base_url, "GET", f"/api/chats/{chat_mgmt_id}")
            mg_msgs = detail_mg.get("messages", []) if isinstance(detail_mg, dict) else []
            mg_blocks = mg_msgs[-1].get("blocks", []) if mg_msgs else []
            mg_tools = {
                b.get("id"): b for b in mg_blocks if isinstance(b, dict) and b.get("type") == "tool_call"
            }
            mg_start_out = str(mg_tools.get("call_mgmt_start_1", {}).get("result", ""))
            mg_term_match = re.search(r"term-[0-9a-fA-F]{8}", mg_start_out)
            mg_term_id = mg_term_match.group(0) if mg_term_match else ""
            mg_list_out = str(mg_tools.get("call_mgmt_list_2", {}).get("result", ""))
            mg_read_out = str(mg_tools.get("call_mgmt_read_3", {}).get("result", ""))
            mg_kill_ok = not mg_tools.get("call_mgmt_kill_4", {}).get("is_error", True)
            _, mg_terms_after = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_mgmt_id}")
            mg_term_entry = (
                next((t for t in (mg_terms_after or []) if t.get("id") == mg_term_id), None)
                if isinstance(mg_terms_after, list)
                else None
            )
            logger.check(
                "Manage_Terminal list, read, and kill work inside a turn",
                st_mg == 200
                and err_mg is None
                and len(done_mg) == 1
                and bool(mg_term_id)
                and mg_term_id in mg_list_out
                and "LINE_ONE" in mg_read_out
                and mg_kill_ok
                and mg_term_entry is not None
                and mg_term_entry.get("status") == "killed"
                and wait_pid_dead(int(mg_term_entry.get("pid", 0)), timeout=2.0),
                f"term_id={mg_term_id} list_ok={mg_term_id in mg_list_out} read={mg_read_out!r} entry={mg_term_entry}",
            )
            if mg_term_id:
                http_json(base_url, "DELETE", f"/api/terminals/{mg_term_id}")

            # Case A: Autonomous Wakeup on natural exit
            events_sub = GlobalEventsSubscriber(base_url)
            sub_connected = events_sub.start(timeout=5.0)
            logger.check("GET /api/events SSE subscriber connected", sub_connected)

            _, chat_wake = http_json(base_url, "POST", "/api/chats", {"project_id": proj_id})
            chat_wake_id = chat_wake["id"]
            req_idx_wake = len(mock_state.snapshot_chats())
            st_wk, ev_wk, err_wk = http_sse(
                base_url,
                f"/api/chats/{chat_wake_id}/send",
                {"content": "[CASE:BG_WAKEUP] Run background task with wakeup", "reasoning": "off"},
            )
            done_wk = [p for n, p in ev_wk if n == "done" and isinstance(p, dict)]

            term_exited_ev = events_sub.wait_for(
                lambda n, p: n == "terminal_updated"
                and isinstance(p, dict)
                and p.get("chat_id") == chat_wake_id
                and p.get("status") == "exited"
                and "WAKEUP_PAYLOAD_OK" in str(p.get("output_tail", "")),
                timeout=8.0,
            )
            wakeup_done_ev = events_sub.wait_for(
                lambda n, p: n == "wakeup_turn_event"
                and isinstance(p, dict)
                and p.get("chat_id") == chat_wake_id
                and p.get("event") == "done",
                timeout=8.0,
            )

            wake_reqs = [
                r
                for r in mock_state.snapshot_chats()[req_idx_wake:]
                if r["body"].get("stream") is True
            ]
            wake_turn2_prompt_ok = any(
                any(
                    m.get("role") == "user" and "WAKEUP_PAYLOAD_OK" in str(m.get("content", ""))
                    for m in r["body"].get("messages", [])
                )
                for r in wake_reqs
            )

            _, detail_wake = http_json(base_url, "GET", f"/api/chats/{chat_wake_id}")
            wake_msgs = detail_wake.get("messages", []) if isinstance(detail_wake, dict) else []
            wake_user_msg = next(
                (
                    m
                    for m in wake_msgs
                    if m.get("role") == "user"
                    and m.get("wakeup_source")
                    and "WAKEUP_PAYLOAD_OK" in str(m.get("content", ""))
                ),
                None,
            )
            wake_assistant_turn2 = (
                wake_msgs[-1]
                if wake_msgs
                and wake_msgs[-1].get("role") == "assistant"
                and "Autonomous wakeup handled: WAKEUP_PAYLOAD_OK" in str(wake_msgs[-1].get("content", ""))
                else None
            )

            logger.check(
                "Case A: natural background exit emits terminal_updated exited + wakeup_turn_event done",
                st_wk == 200
                and err_wk is None
                and len(done_wk) == 1
                and term_exited_ev is not None
                and wakeup_done_ev is not None,
                f"term_exited={term_exited_ev is not None} wakeup_done={wakeup_done_ev is not None}",
            )
            logger.check(
                "Case A: autonomous Turn 2 received WAKEUP_PAYLOAD_OK and persisted wakeup_source + reply",
                wake_turn2_prompt_ok
                and wake_user_msg is not None
                and wake_assistant_turn2 is not None,
                f"msg_count={len(wake_msgs)} wakeup_source={wake_user_msg.get('wakeup_source') if wake_user_msg else None!r}",
            )

            if term_exited_ev and isinstance(term_exited_ev[1], dict) and term_exited_ev[1].get("id"):
                http_json(base_url, "DELETE", f"/api/terminals/{term_exited_ev[1]['id']}")

            # Case B: Manual UI Kill Suppresses Wakeup + Delete Chat Leaves Terminal Alive
            _, chat_surv = http_json(base_url, "POST", "/api/chats", {"project_id": proj_id})
            chat_surv_id = chat_surv["id"]
            st_sv, ev_sv, err_sv = http_sse(
                base_url,
                f"/api/chats/{chat_surv_id}/send",
                {"content": "[CASE:BG_LONG_SURVIVE] Start 60s terminal", "reasoning": "off"},
            )
            done_sv = [p for n, p in ev_sv if n == "done" and isinstance(p, dict)]
            _, terms_sv = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_surv_id}")
            surv_term = (
                next((t for t in (terms_sv or []) if t.get("status") == "running"), None)
                if isinstance(terms_sv, list)
                else None
            )
            surv_term_id = surv_term.get("id", "") if surv_term else ""
            surv_pid = int(surv_term.get("pid", 0)) if surv_term else 0

            del_surv_code, _ = http_json(base_url, "DELETE", f"/api/chats/{chat_surv_id}")
            _, terms_after_chat_del = http_json(base_url, "GET", "/api/terminals")
            still_running = (
                next(
                    (
                        t
                        for t in (terms_after_chat_del or [])
                        if t.get("id") == surv_term_id and t.get("status") == "running"
                    ),
                    None,
                )
                if isinstance(terms_after_chat_del, list)
                else None
            )
            logger.check(
                "Case B: DELETE /api/chats/:id leaves running background terminal alive",
                st_sv == 200
                and err_sv is None
                and len(done_sv) == 1
                and del_surv_code in (200, 204)
                and bool(surv_term_id)
                and still_running is not None
                and is_pid_alive(surv_pid),
                f"term_id={surv_term_id} still_running={still_running is not None} pid_alive={is_pid_alive(surv_pid)}",
            )

            req_count_before_ui_kill = len(mock_state.snapshot_chats())
            ui_kill_code, _ = http_json(base_url, "DELETE", f"/api/terminals/{surv_term_id}")
            surv_pid_dead = wait_pid_dead(surv_pid, timeout=2.0)
            time.sleep(0.65)
            req_count_after_ui_kill = len(mock_state.snapshot_chats())
            logger.check(
                "Case B: DELETE /api/terminals/:id kills OS process and suppresses autonomous wakeup",
                ui_kill_code in (200, 204)
                and surv_pid_dead
                and req_count_after_ui_kill == req_count_before_ui_kill,
                f"kill_status={ui_kill_code} pid_dead={surv_pid_dead} llm_reqs_before={req_count_before_ui_kill} after={req_count_after_ui_kill}",
            )

            # 9g. Rewind Filesystem, Isolation, Ignored/Outside & Background Terminal Rollback
            logger.info("\n=== Rewind Filesystem & Terminal Rollback ===")
            with (
                temp_dir_force(prefix="harness_rewind_proj_") as raw_rw_proj,
                temp_dir_force(prefix="harness_rewind_out_") as raw_rw_out,
            ):
                rw_proj = os.path.realpath(raw_rw_proj)
                rw_out = os.path.realpath(raw_rw_out)
                rw_term_cleanup_ids: list[tuple[str, int]] = []
                try:
                    with open(os.path.join(rw_proj, ".gitignore"), "w", encoding="utf-8", newline="\n") as f:
                        f.write("*.env\n")
                    rw_env_file = os.path.join(rw_proj, ".env")
                    with open(rw_env_file, "w", encoding="utf-8", newline="\n") as f:
                        f.write("SECRET=ORIGINAL\n")
                    rw_base_file = os.path.join(rw_proj, "base.txt")
                    with open(rw_base_file, "wb") as f:
                        f.write(b"orig-1\r\norig-2\r\n")
                    rw_keep_file = os.path.join(rw_proj, "keep.txt")
                    with open(rw_keep_file, "w", encoding="utf-8", newline="\n") as f:
                        f.write("untouched\n")

                    code_prw, proj_rw = http_json(base_url, "POST", "/api/projects", {"path": rw_proj})
                    proj_rw_id = proj_rw["id"]
                    _, chat_rw1 = http_json(base_url, "POST", "/api/chats", {"project_id": proj_rw_id})
                    _, chat_rw2 = http_json(base_url, "POST", "/api/chats", {"project_id": proj_rw_id})
                    chat_rw1_id = chat_rw1["id"]
                    chat_rw2_id = chat_rw2["id"]

                    rw_t1_file = os.path.join(rw_proj, "chat1_t1.txt")
                    rw_a_file = os.path.join(rw_proj, "a.txt")
                    rw_b_file = os.path.join(rw_proj, "b.txt")
                    rw_ps_nested = os.path.join(rw_proj, "ps_sub", "nested.txt")

                    # Turn 1 (seq=1) in chat_rw1: create chat1_t1.txt and edit base.txt
                    p_rw1_t1 = "[CASE:RW_SCRIPT] " + json.dumps(
                        {
                            "steps": [
                                [
                                    {"name": "Write_File", "args": {"path": rw_t1_file, "content": "turn1-content\n"}},
                                    {"name": "Edit_File", "args": {"path": rw_base_file, "target": "orig-2", "replacement": "t1-2"}},
                                ]
                            ],
                            "reply": "rw1 turn1 ok",
                        }
                    )
                    st_rw1_1, _, err_rw1_1 = http_sse(
                        base_url, f"/api/chats/{chat_rw1_id}/send", {"content": p_rw1_t1, "reasoning": "off"}
                    )

                    # Turn 1 (seq=1) in chat_rw2: create b.txt in same shared project
                    p_rw2_t1 = "[CASE:RW_SCRIPT] " + json.dumps(
                        {
                            "steps": [[{"name": "Write_File", "args": {"path": rw_b_file, "content": "from-chat-2\n"}}]],
                            "reply": "rw2 turn1 ok",
                        }
                    )
                    st_rw2_1, _, err_rw2_1 = http_sse(
                        base_url, f"/api/chats/{chat_rw2_id}/send", {"content": p_rw2_t1, "reasoning": "off"}
                    )

                    # Turn 2 (seq=3) in chat_rw1: write a.txt, edit base.txt, overwrite .env, and run Powershell to add ps_sub/nested.txt & delete chat1_t1.txt
                    ps_t2_cmd = (
                        "New-Item -ItemType Directory -Force 'ps_sub' | Out-Null; "
                        "Set-Content -Path 'ps_sub/nested.txt' -Value 'ps_t2' -NoNewline; "
                        "Remove-Item -Force 'chat1_t1.txt'"
                    )
                    p_rw1_t2 = "[CASE:RW_SCRIPT] " + json.dumps(
                        {
                            "steps": [
                                [
                                    {"name": "Write_File", "args": {"path": rw_a_file, "content": "from-chat1-turn2\n"}},
                                    {"name": "Edit_File", "args": {"path": rw_base_file, "target": "t1-2", "replacement": "t2-2"}},
                                    {"name": "Write_File", "args": {"path": rw_env_file, "content": "SECRET=LEAKED\n"}},
                                ],
                                [
                                    {"name": "Powershell", "args": {"command": ps_t2_cmd}},
                                ],
                            ],
                            "reply": "rw1 turn2 ok",
                        }
                    )
                    st_rw1_2, _, err_rw1_2 = http_sse(
                        base_url, f"/api/chats/{chat_rw1_id}/send", {"content": p_rw1_t2, "reasoning": "off"}
                    )

                    # Subsequent manual edit on disk must also be unconditionally reverted on rewind
                    with open(rw_a_file, "w", encoding="utf-8") as f:
                        f.write("manual-edit-after-turn2")
                    with open(rw_base_file, "wb") as f:
                        f.write(b"manual-trash\n")

                    code_rwt2, resp_rwt2 = http_json(
                        base_url, "POST", f"/api/chats/{chat_rw1_id}/rewind", {"message_seq": 3}
                    )
                    base_bytes_t2 = open(rw_base_file, "rb").read() if os.path.isfile(rw_base_file) else b""
                    t1_restored = (
                        open(rw_t1_file, "r", encoding="utf-8").read() == "turn1-content\n"
                        if os.path.isfile(rw_t1_file)
                        else False
                    )
                    env_restored = (
                        open(rw_env_file, "r", encoding="utf-8").read() == "SECRET=ORIGINAL\n"
                        if os.path.isfile(rw_env_file)
                        else False
                    )
                    b_intact = (
                        open(rw_b_file, "r", encoding="utf-8").read() == "from-chat-2\n"
                        if os.path.isfile(rw_b_file)
                        else False
                    )
                    keep_intact = (
                        open(rw_keep_file, "r", encoding="utf-8").read() == "untouched\n"
                        if os.path.isfile(rw_keep_file)
                        else False
                    )
                    logger.check(
                        "rewind to turn 2 isolates Chat 2 b.txt, reverts Write/Edit/Powershell/ignored/manual edits, restores deleted files",
                        code_prw in (200, 201)
                        and st_rw1_1 == 200 and err_rw1_1 is None
                        and st_rw2_1 == 200 and err_rw2_1 is None
                        and st_rw1_2 == 200 and err_rw1_2 is None
                        and code_rwt2 == 200
                        and isinstance(resp_rwt2, dict)
                        and [m.get("seq") for m in resp_rwt2.get("messages", [])] == [1, 2]
                        and not os.path.exists(rw_a_file)
                        and not os.path.exists(rw_ps_nested)
                        and not os.path.exists(os.path.join(rw_proj, "ps_sub"))
                        and t1_restored
                        and base_bytes_t2 == b"orig-1\r\nt1-2\r\n"
                        and env_restored
                        and b_intact
                        and keep_intact,
                        f"code={code_rwt2} base={base_bytes_t2!r} a_exists={os.path.exists(rw_a_file)} t1={t1_restored} env={env_restored} b={b_intact}",
                    )

                    code_rwt1, _ = http_json(
                        base_url, "POST", f"/api/chats/{chat_rw1_id}/rewind", {"message_seq": 1}
                    )
                    base_bytes_t1 = open(rw_base_file, "rb").read() if os.path.isfile(rw_base_file) else b""
                    logger.check(
                        "rewind to turn 1 restores initial CRLF bytes and still preserves Chat 2 b.txt",
                        code_rwt1 == 200
                        and not os.path.exists(rw_t1_file)
                        and base_bytes_t1 == b"orig-1\r\norig-2\r\n"
                        and os.path.isfile(rw_b_file)
                        and open(rw_b_file, "r", encoding="utf-8").read() == "from-chat-2\n",
                        f"code={code_rwt1} base={base_bytes_t1!r} t1_exists={os.path.exists(rw_t1_file)} b_exists={os.path.isfile(rw_b_file)}",
                    )

                    # Project-less chat outside-project Layer 2 rollback & backup cleanup on chat delete
                    out_existing = os.path.join(rw_out, "outside_existing.txt")
                    out_created = os.path.join(rw_out, "outside_created.txt")
                    out_safe = os.path.join(rw_out, "outside_safe.txt")
                    with open(out_existing, "wb") as f:
                        f.write(b"BEFORE_OUTSIDE\r\n")
                    with open(out_safe, "w", encoding="utf-8", newline="\n") as f:
                        f.write("SAFE\n")

                    _, chat_noproj = http_json(base_url, "POST", "/api/chats", {})
                    chat_noproj_id = chat_noproj["id"]
                    p_noproj = "[CASE:RW_SCRIPT] " + json.dumps(
                        {
                            "steps": [
                                [
                                    {"name": "Write_File", "args": {"path": out_existing, "content": "AFTER_OUTSIDE"}},
                                    {"name": "Write_File", "args": {"path": out_created, "content": "NEW_OUTSIDE"}},
                                ]
                            ],
                            "reply": "noproj ok",
                        }
                    )
                    st_np, _, err_np = http_sse(
                        base_url, f"/api/chats/{chat_noproj_id}/send", {"content": p_noproj, "reasoning": "off"}
                    )
                    with open(out_existing, "w", encoding="utf-8") as f:
                        f.write("MANUAL_OUTSIDE")

                    noproj_backup_dir = os.path.join(test_snapshots_dir, "backups", chat_noproj_id)
                    backup_dir_existed = os.path.isdir(noproj_backup_dir)
                    code_rw_np, _ = http_json(
                        base_url, "POST", f"/api/chats/{chat_noproj_id}/rewind", {"message_seq": 1}
                    )
                    del_np_code, _ = http_json(base_url, "DELETE", f"/api/chats/{chat_noproj_id}")
                    logger.check(
                        "project-less chat reverts outside-project files via Layer 2 and cleans backup dir on DELETE",
                        st_np == 200 and err_np is None
                        and backup_dir_existed
                        and code_rw_np == 200
                        and open(out_existing, "rb").read() == b"BEFORE_OUTSIDE\r\n"
                        and not os.path.exists(out_created)
                        and open(out_safe, "r", encoding="utf-8").read() == "SAFE\n"
                        and del_np_code in (200, 204)
                        and not os.path.exists(noproj_backup_dir),
                        f"rw={code_rw_np} existed={backup_dir_existed} cleanup={not os.path.exists(noproj_backup_dir)}",
                    )

                    # Background terminal kill on rewind: keeps earlier-turn terminal alive, releases file lock, suppresses wakeup
                    _, chat_rwt = http_json(base_url, "POST", "/api/chats", {"project_id": proj_rw_id})
                    chat_rwt_id = chat_rwt["id"]
                    p_term_t1 = "[CASE:RW_SCRIPT] " + json.dumps(
                        {
                            "steps": [
                                [
                                    {
                                        "name": "Background_Terminal",
                                        "args": {"command": "Start-Sleep -Seconds 60", "wake_on_exit": True},
                                    }
                                ]
                            ],
                            "reply": "term1 started",
                        }
                    )
                    st_tt1, _, err_tt1 = http_sse(
                        base_url, f"/api/chats/{chat_rwt_id}/send", {"content": p_term_t1, "reasoning": "off"}
                    )
                    _, terms_t1 = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_rwt_id}")
                    term1_id = terms_t1[0]["id"] if isinstance(terms_t1, list) and terms_t1 else ""
                    term1_pid = int(terms_t1[0]["pid"]) if isinstance(terms_t1, list) and terms_t1 else 0
                    if term1_id:
                        rw_term_cleanup_ids.append((term1_id, term1_pid))

                    locked_file = os.path.join(rw_proj, "locked_by_t2.txt")
                    locked_ps = locked_file.replace("'", "''")
                    lock_cmd = (
                        f"$f = [System.IO.File]::Open('{locked_ps}', 'Create', 'ReadWrite', 'None'); "
                        f"$f.Write([byte[]](65,66), 0, 2); $f.Flush(); Start-Sleep -Seconds 60"
                    )
                    p_term_t2 = "[CASE:RW_SCRIPT] " + json.dumps(
                        {
                            "steps": [
                                [
                                    {
                                        "name": "Background_Terminal",
                                        "args": {"command": lock_cmd, "wake_on_exit": True},
                                    }
                                ]
                            ],
                            "reply": "term2 started",
                        }
                    )
                    st_tt2, _, err_tt2 = http_sse(
                        base_url, f"/api/chats/{chat_rwt_id}/send", {"content": p_term_t2, "reasoning": "off"}
                    )

                    term2_id = ""
                    term2_pid = 0
                    lock_ready_deadline = time.monotonic() + 6.0
                    while time.monotonic() < lock_ready_deadline:
                        _, terms_both = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_rwt_id}")
                        if isinstance(terms_both, list):
                            t2 = next((t for t in terms_both if t.get("id") != term1_id and t.get("status") == "running"), None)
                            if t2 is not None:
                                term2_id = t2["id"]
                                term2_pid = int(t2["pid"])
                        if term2_id and os.path.isfile(locked_file) and os.path.getsize(locked_file) >= 2:
                            break
                        time.sleep(0.05)
                    if term2_id:
                        rw_term_cleanup_ids.append((term2_id, term2_pid))

                    llm_reqs_before_rwt = len(mock_state.snapshot_chats())
                    code_rwt_kill, _ = http_json(
                        base_url, "POST", f"/api/chats/{chat_rwt_id}/rewind", {"message_seq": 3}
                    )
                    removed_ev = (
                        events_sub.wait_for(
                            lambda n, p: n == "terminal_removed"
                            and isinstance(p, dict)
                            and p.get("id") == term2_id,
                            timeout=5.0,
                        )
                        if events_sub is not None and term2_id
                        else None
                    )
                    t2_dead = wait_pid_dead(term2_pid, timeout=3.0) if term2_pid else False
                    time.sleep(0.55)
                    llm_reqs_after_rwt = len(mock_state.snapshot_chats())
                    _, terms_after_rw = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_rwt_id}")
                    t1_still_running = (
                        isinstance(terms_after_rw, list)
                        and any(t.get("id") == term1_id and t.get("status") == "running" for t in terms_after_rw)
                    )
                    logger.check(
                        "rewind kills later-turn terminal first, emits terminal_removed, suppresses wakeup, deletes locked file, keeps earlier terminal alive",
                        st_tt1 == 200 and err_tt1 is None
                        and st_tt2 == 200 and err_tt2 is None
                        and bool(term1_id) and bool(term2_id)
                        and code_rwt_kill == 200
                        and t2_dead
                        and removed_ev is not None
                        and not os.path.exists(locked_file)
                        and t1_still_running
                        and is_pid_alive(term1_pid)
                        and llm_reqs_after_rwt == llm_reqs_before_rwt,
                        f"rw={code_rwt_kill} t2_dead={t2_dead} removed={removed_ev is not None} locked_gone={not os.path.exists(locked_file)} t1_alive={t1_still_running} reqs={llm_reqs_before_rwt}->{llm_reqs_after_rwt}",
                    )

                    # Cleanup terminals and verify DELETE /api/projects/:id removes shadow git repo
                    for tid, tpid in rw_term_cleanup_ids:
                        http_json(base_url, "DELETE", f"/api/terminals/{tid}")
                        if tpid:
                            wait_pid_dead(tpid, timeout=2.0)
                    rw_term_cleanup_ids.clear()

                    proj_repo_path = os.path.join(test_snapshots_dir, "projects", proj_rw_id)
                    proj_repo_existed = os.path.isdir(proj_repo_path)
                    del_prw_code, _ = http_json(base_url, "DELETE", f"/api/projects/{proj_rw_id}")
                    logger.check(
                        "DELETE /api/projects/:id removes shadow git repo from snapshots_dir",
                        proj_repo_existed and del_prw_code in (200, 204) and not os.path.exists(proj_repo_path),
                        f"existed={proj_repo_existed} del_status={del_prw_code} gone={not os.path.exists(proj_repo_path)}",
                    )
                finally:
                    for tid, tpid in rw_term_cleanup_ids:
                        try:
                            http_json(base_url, "DELETE", f"/api/terminals/{tid}")
                            if tpid:
                                wait_pid_dead(tpid, timeout=2.0)
                        except Exception:
                            pass

            # 9b. Config Rules, Skills, Project Overrides & Hot-Reload
            logger.info("\n=== Config Rules, Skills & Hot-Reload ===")
            with temp_dir_force(prefix="harness_proj_custom_") as raw_proj_custom:
                proj_custom_dir = os.path.realpath(raw_proj_custom)
                rules_global_dir = os.path.join(test_config_dir, "rules")
                skills_global_dir = os.path.join(test_config_dir, "skills")
                os.makedirs(os.path.join(skills_global_dir, "alpha-skill"), exist_ok=True)
                os.makedirs(os.path.join(skills_global_dir, "override-skill"), exist_ok=True)
                os.makedirs(os.path.join(proj_custom_dir, ".agents", "rules"), exist_ok=True)
                os.makedirs(
                    os.path.join(proj_custom_dir, ".agents", "skills", "override-skill"),
                    exist_ok=True,
                )

                global_always_path = os.path.join(rules_global_dir, "[1]global_always.md")
                global_cond_path = os.path.join(rules_global_dir, "global_cond.md")
                alpha_skill_path = os.path.join(skills_global_dir, "alpha-skill", "SKILL.md")

                with open(global_always_path, "w", encoding="utf-8") as f:
                    f.write("---\ntrigger: always_on\ndescription: Global always\n---\nGLOBAL_ALWAYS_V1\n")
                with open(global_cond_path, "w", encoding="utf-8") as f:
                    f.write(
                        "---\ntrigger: model_decision\ndescription: Conditional global guidance\n---\nCONDITIONAL_RULE_SECRET_BODY\n"
                    )
                with open(os.path.join(rules_global_dir, "disabled.mdOFF"), "w", encoding="utf-8") as f:
                    f.write("---\ntrigger: always_on\n---\nDISABLED_RULE_SHOULD_NOT_LOAD\n")
                with open(alpha_skill_path, "w", encoding="utf-8") as f:
                    f.write(
                        "---\nname: alpha-skill\ndescription: >-\n  Alpha folded\n  skill description\n---\nALPHA_SKILL_INSTRUCTIONS\n"
                    )
                with open(
                    os.path.join(skills_global_dir, "override-skill", "SKILL.md"),
                    "w",
                    encoding="utf-8",
                ) as f:
                    f.write("---\nname: override-skill\ndescription: Global override desc\n---\nGlobal body\n")

                with open(os.path.join(proj_custom_dir, "AGENTS.md"), "w", encoding="utf-8") as f:
                    f.write("PROJECT_AGENTS_MD_BODY\n")
                with open(
                    os.path.join(proj_custom_dir, ".agents", "rules", "proj_local.md"),
                    "w",
                    encoding="utf-8",
                ) as f:
                    f.write("PROJECT_LOCAL_RULE_BODY\n")
                with open(
                    os.path.join(proj_custom_dir, ".agents", "skills", "override-skill", "SKILL.md"),
                    "w",
                    encoding="utf-8",
                ) as f:
                    f.write("---\nname: override-skill\ndescription: Project local override desc\n---\nProject body\n")

                pc_code, proj_custom = http_json(
                    base_url, "POST", "/api/projects", {"path": proj_custom_dir}
                )
                proj_custom_id = proj_custom["id"] if isinstance(proj_custom, dict) else ""
                _, chat_custom = http_json(
                    base_url, "POST", "/api/chats", {"project_id": proj_custom_id}
                )
                chat_custom_id = chat_custom["id"]

                try:
                    req_idx_cust1 = len(mock_state.snapshot_chats())
                    cust1_spec = {
                        "steps": [
                            [
                                {"name": "Read_File", "args": {"path": global_cond_path}},
                                {"name": "Read_File", "args": {"path": alpha_skill_path}},
                            ]
                        ],
                        "reply": "Customizations turn 1 ok.",
                    }
                    st_c1, events_c1, err_c1 = http_sse(
                        base_url,
                        f"/api/chats/{chat_custom_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(cust1_spec)}"},
                    )
                    done_c1 = [p for n, p in events_c1 if n == "done"]
                    c1_reqs = [
                        r
                        for r in mock_state.snapshot_chats()[req_idx_cust1:]
                        if r["body"].get("stream") is True
                    ]
                    sys_prompt_1 = (
                        str(c1_reqs[0]["body"]["messages"][0].get("content", ""))
                        if c1_reqs and c1_reqs[0]["body"].get("messages")
                        else ""
                    )
                    tool_outputs_1 = "\n".join(
                        str(m.get("content", ""))
                        for r in c1_reqs
                        for m in r["body"].get("messages", [])
                        if m.get("role") == "tool"
                    )
                    logger.check(
                        "turn 1 injects always_on rules, project AGENTS.md/.agents, and overrides skill without disabled files",
                        pc_code in (200, 201)
                        and st_c1 == 200
                        and err_c1 is None
                        and len(done_c1) == 1
                        and "<always_on_rules>" in sys_prompt_1
                        and "GLOBAL_ALWAYS_V1" in sys_prompt_1
                        and "PROJECT_AGENTS_MD_BODY" in sys_prompt_1
                        and "PROJECT_LOCAL_RULE_BODY" in sys_prompt_1
                        and "DISABLED_RULE_SHOULD_NOT_LOAD" not in sys_prompt_1
                        and "<available_rules>" in sys_prompt_1
                        and "Conditional global guidance" in sys_prompt_1
                        and "CONDITIONAL_RULE_SECRET_BODY" not in sys_prompt_1
                        and "<available_skills>" in sys_prompt_1
                        and "Alpha folded skill description" in sys_prompt_1
                        and "Project local override desc" in sys_prompt_1
                        and "Global override desc" not in sys_prompt_1,
                        f"len(c1_reqs)={len(c1_reqs)}",
                    )
                    logger.check(
                        "Read_File accesses model_decision rule and SKILL.md via injected paths",
                        "CONDITIONAL_RULE_SECRET_BODY" in tool_outputs_1
                        and "ALPHA_SKILL_INSTRUCTIONS" in tool_outputs_1,
                        f"tool_outputs_len={len(tool_outputs_1)}",
                    )

                    # Modify global rule and add a new skill on disk without restarting backend
                    with open(global_always_path, "w", encoding="utf-8") as f:
                        f.write("---\ntrigger: always_on\n---\nGLOBAL_ALWAYS_V2_HOT_RELOAD\n")
                    os.makedirs(os.path.join(skills_global_dir, "beta-hot"), exist_ok=True)
                    with open(
                        os.path.join(skills_global_dir, "beta-hot", "SKILL.md"),
                        "w",
                        encoding="utf-8",
                    ) as f:
                        f.write("---\nname: beta-hot\ndescription: Newly added hot skill\n---\nBeta body\n")

                    req_idx_cust2 = len(mock_state.snapshot_chats())
                    st_c2, events_c2, err_c2 = http_sse(
                        base_url,
                        f"/api/chats/{chat_custom_id}/send",
                        {"content": "Verify hot reload on next turn"},
                    )
                    done_c2 = [p for n, p in events_c2 if n == "done"]
                    c2_reqs = [
                        r
                        for r in mock_state.snapshot_chats()[req_idx_cust2:]
                        if r["body"].get("stream") is True
                    ]
                    sys_prompt_2 = (
                        str(c2_reqs[0]["body"]["messages"][0].get("content", ""))
                        if c2_reqs and c2_reqs[0]["body"].get("messages")
                        else ""
                    )
                    logger.check(
                        "hot-reload picks up edited rule and new skill on next turn without restart",
                        st_c2 == 200
                        and err_c2 is None
                        and len(done_c2) == 1
                        and "GLOBAL_ALWAYS_V2_HOT_RELOAD" in sys_prompt_2
                        and "GLOBAL_ALWAYS_V1" not in sys_prompt_2
                        and "beta-hot" in sys_prompt_2
                        and "Newly added hot skill" in sys_prompt_2,
                        f"len(c2_reqs)={len(c2_reqs)}",
                    )
                finally:
                    if proj_custom_id:
                        http_json(base_url, "DELETE", f"/api/projects/{proj_custom_id}")

            # 9b. Image Attachments: multi-image, image-only, LLM payload, rewind & delete cleanup
            logger.info("\n=== Image Attachments Lifecycle ===")
            png_b64 = (
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="
            )
            gif_b64 = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7"
            png_bytes = base64.b64decode(png_b64)
            gif_bytes = base64.b64decode(gif_b64)

            _, chat_img = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "medium"},
            )
            chat_img_id = chat_img["id"]

            empty_st, events_empty, _ = http_sse(
                base_url,
                f"/api/chats/{chat_img_id}/send",
                {"content": "   ", "images": []},
            )
            logger.check(
                "reject whitespace message with zero images",
                empty_st == 400 and len(events_empty) == 0,
                f"status={empty_st}",
            )

            req_idx_img1 = len(mock_state.snapshot_chats())
            st_img1, events_img1, err_img1 = http_sse(
                base_url,
                f"/api/chats/{chat_img_id}/send",
                {
                    "content": "Inspect both screenshots",
                    "images": [
                        {
                            "filename": "screen1.png",
                            "mime_type": "image/png",
                            "data_base64": f"data:image/png;base64,{png_b64}",
                        },
                        {
                            "filename": "anim.gif",
                            "mime_type": "image/gif",
                            "data_base64": gif_b64,
                        },
                    ],
                },
            )
            user_saved_img1 = [p for n, p in events_img1 if n == "user_saved"]
            user_msg_1 = (
                user_saved_img1[0].get("message", {})
                if user_saved_img1 and isinstance(user_saved_img1[0], dict)
                else {}
            )
            saved_imgs_1 = user_msg_1.get("images", []) if isinstance(user_msg_1, dict) else []
            done_img1 = [p for n, p in events_img1 if n == "done"]
            img1_reqs = [
                r
                for r in mock_state.snapshot_chats()[req_idx_img1:]
                if r["body"].get("stream") is True
            ]
            img1_user_content = None
            if img1_reqs:
                for m in img1_reqs[0]["body"].get("messages", []):
                    if m.get("role") == "user":
                        img1_user_content = m.get("content")
                        break

            img1_get_ok = False
            if len(saved_imgs_1) == 2:
                st_b1, hdr_b1, raw_b1 = http_bytes(base_url, saved_imgs_1[0]["url"])
                st_b2, hdr_b2, raw_b2 = http_bytes(base_url, saved_imgs_1[1]["url"])
                img1_get_ok = (
                    st_b1 == 200
                    and hdr_b1.get("content-type") == "image/png"
                    and hdr_b1.get("x-content-type-options") == "nosniff"
                    and raw_b1 == png_bytes
                    and st_b2 == 200
                    and hdr_b2.get("content-type") == "image/gif"
                    and hdr_b2.get("x-content-type-options") == "nosniff"
                    and raw_b2 == gif_bytes
                )

            logger.check(
                "multi-image message saves attachments, serves exact bytes, and sends OpenAI image_url parts",
                st_img1 == 200
                and err_img1 is None
                and len(done_img1) == 1
                and len(saved_imgs_1) == 2
                and saved_imgs_1[0].get("filename") == "screen1.png"
                and saved_imgs_1[0].get("mime_type") == "image/png"
                and saved_imgs_1[1].get("filename") == "anim.gif"
                and saved_imgs_1[1].get("mime_type") == "image/gif"
                and img1_get_ok
                and isinstance(img1_user_content, list)
                and len(img1_user_content) == 3
                and isinstance(img1_user_content[0], dict)
                and img1_user_content[0].get("type") == "text"
                and str(img1_user_content[0].get("text", "")).startswith("Inspect both screenshots")
                and img1_user_content[1]
                == {"type": "image_url", "image_url": {"url": f"data:image/png;base64,{png_b64}"}}
                and img1_user_content[2]
                == {"type": "image_url", "image_url": {"url": f"data:image/gif;base64,{gif_b64}"}},
                f"status={st_img1} saved_len={len(saved_imgs_1)} get_ok={img1_get_ok}",
            )

            # Turn 2: empty-text image-only message
            req_idx_img2 = len(mock_state.snapshot_chats())
            st_img2, events_img2, err_img2 = http_sse(
                base_url,
                f"/api/chats/{chat_img_id}/send",
                {
                    "content": "",
                    "images": [
                        {
                            "filename": "shot2.png",
                            "mime_type": "image/png",
                            "data_base64": png_b64,
                        }
                    ],
                },
            )
            user_saved_img2 = [p for n, p in events_img2 if n == "user_saved"]
            user_msg_2 = (
                user_saved_img2[0].get("message", {})
                if user_saved_img2 and isinstance(user_saved_img2[0], dict)
                else {}
            )
            saved_imgs_2 = user_msg_2.get("images", []) if isinstance(user_msg_2, dict) else []
            done_img2 = [p for n, p in events_img2 if n == "done"]
            img2_reqs = [
                r
                for r in mock_state.snapshot_chats()[req_idx_img2:]
                if r["body"].get("stream") is True
            ]
            img2_user_msgs = (
                [m for m in img2_reqs[0]["body"].get("messages", []) if m.get("role") == "user"]
                if img2_reqs
                else []
            )
            _, chat_img_detail = http_json(base_url, "GET", f"/api/chats/{chat_img_id}")
            detail_msgs = (
                chat_img_detail.get("messages", [])
                if isinstance(chat_img_detail, dict)
                else []
            )

            logger.check(
                "image-only message with empty content succeeds and sends single image_url part",
                st_img2 == 200
                and err_img2 is None
                and len(done_img2) == 1
                and len(saved_imgs_2) == 1
                and user_msg_2.get("content") == ""
                and len(img2_user_msgs) == 2
                and isinstance(img2_user_msgs[1].get("content"), list)
                and {"type": "image_url", "image_url": {"url": f"data:image/png;base64,{png_b64}"}}
                in img2_user_msgs[1].get("content")
                and all(
                    p.get("type") == "image_url"
                    or (p.get("type") == "text" and str(p.get("text", "")).startswith("<active_agents>"))
                    for p in img2_user_msgs[1].get("content")
                )
                and len(detail_msgs) == 4
                and len(detail_msgs[0].get("images", [])) == 2
                and len(detail_msgs[2].get("images", [])) == 1,
                f"status={st_img2} detail_count={len(detail_msgs)}",
            )

            # Rewind to Turn 2 (seq 3): returns restored_images, deletes turn-2 file, keeps turn-1 files
            rw_img_code, rw_img_resp = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat_img_id}/rewind",
                {"message_seq": 3},
            )
            restored_imgs = (
                rw_img_resp.get("restored_images", [])
                if isinstance(rw_img_resp, dict)
                else []
            )
            turn1_still_st, _, _ = (
                http_bytes(base_url, saved_imgs_1[0]["url"])
                if saved_imgs_1
                else (0, {}, b"")
            )
            turn2_gone_st, _, _ = (
                http_bytes(base_url, saved_imgs_2[0]["url"])
                if saved_imgs_2
                else (0, {}, b"")
            )
            logger.check(
                "rewind restores turn-2 image payload, removes rewound attachment, and preserves turn-1 attachments",
                rw_img_code == 200
                and isinstance(rw_img_resp, dict)
                and rw_img_resp.get("restored_text") == ""
                and len(restored_imgs) == 1
                and restored_imgs[0].get("filename") == "shot2.png"
                and restored_imgs[0].get("mime_type") == "image/png"
                and restored_imgs[0].get("data_base64") == png_b64
                and turn1_still_st == 200
                and turn2_gone_st == 404,
                f"rw_code={rw_img_code} t1_st={turn1_still_st} t2_st={turn2_gone_st}",
            )

            # Fresh chat with image-only first message triggers auto-title & deletes disk folder on DELETE
            _, chat_img_title = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "medium"},
            )
            chat_img_title_id = chat_img_title["id"]
            req_idx_ititle = len(mock_state.snapshot_chats())
            st_ititle, events_ititle, err_ititle = http_sse(
                base_url,
                f"/api/chats/{chat_img_title_id}/send",
                {
                    "content": "",
                    "images": [
                        {
                            "filename": "first_only.png",
                            "mime_type": "image/png",
                            "data_base64": png_b64,
                        }
                    ],
                },
            )
            title_updated = False
            for _ in range(20):
                _, chat_ititle_detail = http_json(base_url, "GET", f"/api/chats/{chat_img_title_id}")
                if (
                    isinstance(chat_ititle_detail, dict)
                    and chat_ititle_detail.get("chat", {}).get("title") == EXPECTED_AUTO_TITLE
                ):
                    title_updated = True
                    break
                time.sleep(0.1)
            title_reqs = [
                r
                for r in mock_state.snapshot_chats()[req_idx_ititle:]
                if r["body"].get("stream") is False
            ]

            chat_img_dir = os.path.join(test_attachments_dir, chat_img_title_id)
            dir_existed_before_del = os.path.isdir(chat_img_dir)
            del_img_code, _ = http_json(base_url, "DELETE", f"/api/chats/{chat_img_title_id}")
            dir_removed_after_del = not os.path.exists(chat_img_dir)

            title_has_image = False
            if title_reqs:
                for m in title_reqs[0]["body"].get("messages", []):
                    c = m.get("content")
                    if m.get("role") == "user" and isinstance(c, list):
                        title_has_image = any(
                            isinstance(p, dict) and p.get("type") == "image_url" for p in c
                        )

            logger.check(
                "image-only first message generates auto-title and DELETE chat cleans attachment directory",
                st_ititle == 200
                and err_ititle is None
                and any(n == "done" for n, _ in events_ititle)
                and len(title_reqs) >= 1
                and title_has_image
                and title_updated
                and dir_existed_before_del
                and del_img_code in (200, 204)
                and dir_removed_after_del,
                f"title_ok={title_updated} has_img={title_has_image} before={dir_existed_before_del} after_gone={dir_removed_after_del}",
            )

            # Video-only user message sends data:video/mp4;base64 and generates title via filename without uploading raw video
            mp4_bytes = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isommp41"
            mp4_b64 = base64.b64encode(mp4_bytes).decode("ascii")
            _, chat_vid = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
            )
            chat_vid_id = chat_vid["id"]
            req_idx_vid = len(mock_state.snapshot_chats())
            st_vid, events_vid, err_vid = http_sse(
                base_url,
                f"/api/chats/{chat_vid_id}/send",
                {
                    "content": "",
                    "images": [
                        {
                            "filename": "clip.mp4",
                            "mime_type": "video/mp4",
                            "data_base64": mp4_b64,
                        }
                    ],
                },
            )
            vid_title_updated = False
            for _ in range(20):
                _, chat_vid_detail = http_json(base_url, "GET", f"/api/chats/{chat_vid_id}")
                if (
                    isinstance(chat_vid_detail, dict)
                    and chat_vid_detail.get("chat", {}).get("title") == EXPECTED_AUTO_TITLE
                ):
                    vid_title_updated = True
                    break
                time.sleep(0.1)
            vid_snaps = mock_state.snapshot_chats()[req_idx_vid:]
            vid_stream_reqs = [r for r in vid_snaps if r["body"].get("stream") is True]
            vid_title_reqs = [r for r in vid_snaps if r["body"].get("stream") is False]
            vid_llm_has_data_uri = False
            if vid_stream_reqs:
                for m in vid_stream_reqs[0]["body"].get("messages", []):
                    c = m.get("content")
                    if m.get("role") == "user" and isinstance(c, list):
                        vid_llm_has_data_uri = any(
                            isinstance(p, dict)
                            and p.get("type") == "image_url"
                            and p.get("image_url", {}).get("url") == f"data:video/mp4;base64,{mp4_b64}"
                            for p in c
                        )
            vid_title_has_media = False
            vid_title_uses_filename = False
            if vid_title_reqs:
                for m in vid_title_reqs[0]["body"].get("messages", []):
                    c = m.get("content")
                    if m.get("role") == "user":
                        if isinstance(c, list):
                            vid_title_has_media = any(
                                isinstance(p, dict) and p.get("type") == "image_url" for p in c
                            )
                        elif isinstance(c, str) and "clip.mp4" in c:
                            vid_title_uses_filename = True
            _, _ = http_json(base_url, "DELETE", f"/api/chats/{chat_vid_id}")
            logger.check(
                "video-only user message sends video data URI to LLM and titles from filename without video upload",
                st_vid == 200
                and err_vid is None
                and any(n == "done" for n, _ in events_vid)
                and vid_llm_has_data_uri
                and len(vid_title_reqs) >= 1
                and not vid_title_has_media
                and vid_title_uses_filename
                and vid_title_updated,
                f"st={st_vid} llm_vid={vid_llm_has_data_uri} title_reqs={len(vid_title_reqs)} title_media={vid_title_has_media} fname={vid_title_uses_filename} updated={vid_title_updated}",
            )

            # 9c. View_Image Tool: original resolution, SSE image payload, multi-turn history & rewind cleanup
            logger.info("\n=== View_Image Tool Lifecycle ===")
            with temp_dir_force(prefix="harness_view_img_") as raw_view_dir:
                view_img_file = os.path.join(raw_view_dir, "capture.png")
                view_bad_file = os.path.join(raw_view_dir, "unsupported.bmp")
                with open(view_img_file, "wb") as f:
                    f.write(png_bytes)
                with open(view_bad_file, "wb") as f:
                    f.write(b"BM\x00\x00\x00\x00")

                _, chat_vimg = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                )
                chat_vimg_id = chat_vimg["id"]

                vimg_spec = {
                    "steps": [
                        [
                            {"name": "View_Image", "args": {"path": view_img_file}},
                            {"name": "View_Image", "args": {"path": view_bad_file}},
                        ]
                    ],
                    "reply": "Inspected screenshot via View_Image.",
                }
                req_idx_vi1 = len(mock_state.snapshot_chats())
                st_vi1, events_vi1, err_vi1 = http_sse(
                    base_url,
                    f"/api/chats/{chat_vimg_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(vimg_spec)}"},
                )
                vi1_tool_results = [
                    p for n, p in events_vi1 if n == "tool_call_result" and isinstance(p, dict)
                ]
                vi1_ok_res = next(
                    (p for p in vi1_tool_results if p.get("id") == "call_rw_0_0"), {}
                )
                vi1_bad_res = next(
                    (p for p in vi1_tool_results if p.get("id") == "call_rw_0_1"), {}
                )
                vi1_img_dto = vi1_ok_res.get("image") if isinstance(vi1_ok_res, dict) else None
                vi1_img_url = vi1_img_dto.get("url", "") if isinstance(vi1_img_dto, dict) else ""

                vi1_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_vi1:]
                    if r["body"].get("stream") is True
                ]
                has_view_image_schema = (
                    len(vi1_reqs) >= 1
                    and any(
                        t.get("function", {}).get("name") == "View_Media"
                        for t in (vi1_reqs[0]["body"].get("tools") or [])
                    )
                )
                step2_msgs = vi1_reqs[1]["body"].get("messages", []) if len(vi1_reqs) >= 2 else []
                step2_injected_ok = (
                    len(step2_msgs) >= 6
                    and step2_msgs[2].get("role") == "assistant"
                    and step2_msgs[3].get("role") == "tool"
                    and step2_msgs[4].get("role") == "tool"
                    and step2_msgs[5].get("role") == "user"
                    and isinstance(step2_msgs[5].get("content"), list)
                    and any(
                        isinstance(p, dict)
                        and p.get("type") == "image_url"
                        and p.get("image_url", {}).get("url") == f"data:image/png;base64,{png_b64}"
                        for p in step2_msgs[5]["content"]
                    )
                )

                vi_get_st, _, vi_get_bytes = (
                    http_bytes(base_url, vi1_img_url) if vi1_img_url else (0, {}, b"")
                )
                _, chat_vimg_detail = http_json(base_url, "GET", f"/api/chats/{chat_vimg_id}")
                vimg_msgs = (
                    chat_vimg_detail.get("messages", [])
                    if isinstance(chat_vimg_detail, dict)
                    else []
                )
                asst_vimg_blocks = vimg_msgs[1].get("blocks", []) if len(vimg_msgs) >= 2 else []
                persisted_tool_block = next(
                    (
                        b
                        for b in asst_vimg_blocks
                        if isinstance(b, dict)
                        and b.get("type") == "tool_call"
                        and b.get("name") == "View_Image"
                        and not b.get("is_error")
                    ),
                    {},
                )
                logger.check(
                    "View_Image loads original image, rejects BMP, injects image_url, and serves attachment",
                    st_vi1 == 200
                    and err_vi1 is None
                    and has_view_image_schema
                    and vi1_ok_res.get("is_error") is False
                    and "1x1" in str(vi1_ok_res.get("result", ""))
                    and isinstance(vi1_img_dto, dict)
                    and vi1_img_dto.get("filename") == "capture.png"
                    and vi1_img_dto.get("mime_type") == "image/png"
                    and vi1_bad_res.get("is_error") is True
                    and "Unsupported media format" in str(vi1_bad_res.get("result", ""))
                    and step2_injected_ok
                    and vi_get_st == 200
                    and vi_get_bytes == png_bytes
                    and len(vimg_msgs) == 2
                    and vimg_msgs[1].get("images") == []
                    and persisted_tool_block.get("image") == vi1_img_dto,
                    f"st={st_vi1} step2={step2_injected_ok} get={vi_get_st}",
                )

                # Delete source file on disk and verify Turn 2 still restores image from AttachmentStore
                os.remove(view_img_file)
                req_idx_vi2 = len(mock_state.snapshot_chats())
                st_vi2, events_vi2, err_vi2 = http_sse(
                    base_url,
                    f"/api/chats/{chat_vimg_id}/send",
                    {"content": "Follow up after deleting source file"},
                )
                vi2_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_vi2:]
                    if r["body"].get("stream") is True
                ]
                vi2_msgs = vi2_reqs[0]["body"].get("messages", []) if vi2_reqs else []
                turn2_kept_tool_image = any(
                    m.get("role") == "user"
                    and isinstance(m.get("content"), list)
                    and any(
                        isinstance(p, dict)
                        and p.get("type") == "image_url"
                        and p.get("image_url", {}).get("url") == f"data:image/png;base64,{png_b64}"
                        for p in m["content"]
                    )
                    for m in vi2_msgs
                )
                logger.check(
                    "Turn 2 preserves View_Image context even after source file is removed",
                    st_vi2 == 200
                    and err_vi2 is None
                    and any(n == "done" for n, _ in events_vi2)
                    and turn2_kept_tool_image,
                    f"st={st_vi2} kept={turn2_kept_tool_image}",
                )

                # Rewind to Turn 1: does not restore assistant View_Image into user composer, removes file
                rw_vi_code, rw_vi_resp = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_vimg_id}/rewind",
                    {"message_seq": 1},
                )
                vi_after_rw_st, _, _ = (
                    http_bytes(base_url, vi1_img_url) if vi1_img_url else (0, {}, b"")
                )
                logger.check(
                    "Rewind deletes View_Image attachment from DB/disk without restoring to user composer",
                    rw_vi_code == 200
                    and isinstance(rw_vi_resp, dict)
                    and rw_vi_resp.get("restored_images") == []
                    and vi_after_rw_st == 404,
                    f"rw={rw_vi_code} after_st={vi_after_rw_st}",
                )

            # 9g. Live Turn Snapshot Hydration & /api/events Reconnect Sync
            logger.info("\n=== Live Turn Snapshot Hydration & /api/events Reconnect ===")
            _, chat_live = http_json(base_url, "POST", "/api/chats", {})
            chat_live_id = chat_live["id"]
            live_started = threading.Event()
            live_holder: dict = {}

            def run_live_turn() -> None:
                live_holder["result"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_live_id}/send",
                    {"content": "[CASE:SLOW_STOP] Live snapshot mid-turn check"},
                    timeout=15.0,
                    on_event=lambda n, _p: live_started.set() if n == "content" else None,
                )

            live_thread = threading.Thread(target=run_live_turn, daemon=True)
            live_thread.start()
            live_started.wait(timeout=10.0)

            late_sub = GlobalEventsSubscriber(base_url)
            after_sub = None
            try:
                late_connected = late_sub.start(timeout=5.0)
                sync_match = late_sub.wait_for(
                    lambda ev_n, p: ev_n == "active_turns_sync"
                    and isinstance(p, dict)
                    and any(
                        isinstance(t, dict) and t.get("chat_id") == chat_live_id
                        for t in p.get("turns", [])
                    ),
                    timeout=5.0,
                )
                mid_code, mid_detail = http_json(base_url, "GET", f"/api/chats/{chat_live_id}")
                mid_lt = mid_detail.get("live_turn") if isinstance(mid_detail, dict) else None
                sync_turns = sync_match[1].get("turns", []) if sync_match and isinstance(sync_match[1], dict) else []
                late_turn = next(
                    (t for t in sync_turns if isinstance(t, dict) and t.get("chat_id") == chat_live_id),
                    None,
                )
                direct_seqs = [
                    p.get("seq")
                    for ev_n, p in events_sub.events
                    if ev_n == "turn_event"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_live_id
                    and isinstance(p.get("seq"), int)
                ]
                logger.check(
                    "mid-turn reconnect receives active_turns_sync, monotonic turn_events, and GET /api/chats/:id live_turn",
                    late_connected
                    and sync_match is not None
                    and late_turn is not None
                    and late_turn.get("last_seq", 0) > 0
                    and mid_code == 200
                    and isinstance(mid_lt, dict)
                    and mid_lt.get("chat_id") == chat_live_id
                    and mid_lt.get("last_seq", 0) > 0
                    and (bool(mid_lt.get("thinking")) or bool(mid_lt.get("content")))
                    and len(direct_seqs) >= 2
                    and direct_seqs == sorted(set(direct_seqs)),
                    f"late={late_turn is not None} mid_lt={mid_lt} seqs={direct_seqs[:6]}",
                )

                http_json(base_url, "POST", f"/api/chats/{chat_live_id}/stop", {})
                live_thread.join(timeout=8.0)

                after_code, after_detail = http_json(base_url, "GET", f"/api/chats/{chat_live_id}")
                after_sub = GlobalEventsSubscriber(base_url)
                after_connected = after_sub.start(timeout=5.0)
                after_sync = after_sub.wait_for(
                    lambda ev_n, p: ev_n == "active_turns_sync" and isinstance(p, dict),
                    timeout=5.0,
                )
                after_turns = after_sync[1].get("turns", []) if after_sync and isinstance(after_sync[1], dict) else []
                cleared_in_sync = not any(
                    isinstance(t, dict) and t.get("chat_id") == chat_live_id
                    for t in after_turns
                )
                logger.check(
                    "completed turn clears live_turn from GET /api/chats/:id and active_turns_sync",
                    after_code == 200
                    and isinstance(after_detail, dict)
                    and after_detail.get("live_turn") is None
                    and after_detail.get("chat", {}).get("status") == "idle"
                    and after_connected
                    and after_sync is not None
                    and cleared_in_sync,
                    f"after_code={after_code} live_turn={after_detail.get('live_turn') if isinstance(after_detail, dict) else None}",
                )
            finally:
                late_sub.stop()
                if after_sub is not None:
                    after_sub.stop()

            # 9h. Native Grep & Find_Files Tools
            logger.info("\n=== Grep & Find_Files Tools ===")
            with temp_dir_force(prefix="harness_search_") as raw_search_dir:
                search_proj_dir = os.path.realpath(raw_search_dir)
                os.makedirs(os.path.join(search_proj_dir, "src"), exist_ok=True)
                os.makedirs(os.path.join(search_proj_dir, "ignored_dir"), exist_ok=True)
                with open(os.path.join(search_proj_dir, ".gitignore"), "w", encoding="utf-8") as f:
                    f.write("ignored_dir/\n*.log\n")
                with open(os.path.join(search_proj_dir, "src", "app.rs"), "w", encoding="utf-8") as f:
                    f.write('fn run_app() { let key = "NEEDLE_ALPHA"; }\n')
                with open(os.path.join(search_proj_dir, "src", "notes.md"), "w", encoding="utf-8") as f:
                    f.write("needle_beta lowercase\n")
                with open(os.path.join(search_proj_dir, "ignored_dir", "skip.rs"), "w", encoding="utf-8") as f:
                    f.write("NEEDLE_IGNORED\n")
                with open(os.path.join(search_proj_dir, "debug.log"), "w", encoding="utf-8") as f:
                    f.write("NEEDLE_LOG\n")
                with open(os.path.join(search_proj_dir, "src", "blob.bin"), "wb") as f:
                    f.write(b"NEEDLE_BIN\x00\x01\x02")

                _, proj_srch = http_json(
                    base_url, "POST", "/api/projects", {"path": search_proj_dir}
                )
                proj_srch_id = proj_srch["id"]
                _, chat_srch = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {
                        "project_id": proj_srch_id,
                        "provider_id": provider_id,
                        "model": "mock-fast-v1",
                        "reasoning_level": "off",
                    },
                )
                chat_srch_id = chat_srch["id"]

                try:
                    search_spec = {
                        "steps": [
                            [
                                {"name": "Find_Files", "args": {"pattern": "*.rs"}},
                                {"name": "Find_Files", "args": {"pattern": "notes"}},
                                {
                                    "name": "Grep",
                                    "args": {
                                        "pattern": "needle_[a-z]+",
                                        "case_insensitive": True,
                                    },
                                },
                                {
                                    "name": "Grep",
                                    "args": {"pattern": "NEEDLE_IGNORED", "no_ignore": True},
                                },
                                {
                                    "name": "Grep",
                                    "args": {"pattern": "NEEDLE_LOG", "path": "debug.log"},
                                },
                            ]
                        ],
                        "reply": "Native search tools verified.",
                    }
                    req_idx_srch = len(mock_state.snapshot_chats())
                    st_srch, events_srch, err_srch = http_sse(
                        base_url,
                        f"/api/chats/{chat_srch_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(search_spec)}"},
                    )
                    srch_results = {
                        p.get("id"): p
                        for n, p in events_srch
                        if n == "tool_call_result" and isinstance(p, dict)
                    }
                    srch_reqs = [
                        r
                        for r in mock_state.snapshot_chats()[req_idx_srch:]
                        if r["body"].get("stream") is True
                    ]
                    srch_tool_names = (
                        [
                            t.get("function", {}).get("name")
                            for t in (srch_reqs[0]["body"].get("tools") or [])
                        ]
                        if srch_reqs
                        else []
                    )

                    find_rs_out = str(srch_results.get("call_rw_0_0", {}).get("result", ""))
                    find_sub_out = str(srch_results.get("call_rw_0_1", {}).get("result", ""))
                    grep_out = str(srch_results.get("call_rw_0_2", {}).get("result", ""))
                    grep_noign_out = str(srch_results.get("call_rw_0_3", {}).get("result", ""))
                    grep_single_out = str(srch_results.get("call_rw_0_4", {}).get("result", ""))

                    all_srch_ok = all(
                        srch_results.get(f"call_rw_0_{i}", {}).get("is_error") is False
                        for i in range(5)
                    )
                    logger.check(
                        "Find_Files and Grep respect .gitignore, skip binaries, support globs/regex/no_ignore",
                        st_srch == 200
                        and err_srch is None
                        and "Grep" in srch_tool_names
                        and "Find_Files" in srch_tool_names
                        and all_srch_ok
                        and "src/app.rs" in find_rs_out
                        and "skip.rs" not in find_rs_out
                        and "src/notes.md" in find_sub_out
                        and "src/app.rs:1:" in grep_out
                        and "src/notes.md:1:" in grep_out
                        and "NEEDLE_IGNORED" not in grep_out
                        and "NEEDLE_LOG" not in grep_out
                        and "NEEDLE_BIN" not in grep_out
                        and "ignored_dir/skip.rs:1:" in grep_noign_out
                        and "debug.log:1:" in grep_single_out,
                        f"st={st_srch} all_ok={all_srch_ok}",
                    )
                finally:
                    http_json(base_url, "DELETE", f"/api/projects/{proj_srch_id}")

            # 9z. Multi-Agent Swarm: Nested Spawn, Rule Inheritance, Peer Messaging, Side-Chat, Cascade Stop & Swarm Rewind
            logger.info("\n=== Multi-Agent Swarm, Peer Messaging, Cascade Stop & Swarm Rewind ===")
            with temp_dir_force(prefix="harness_swarm_proj_") as raw_swarm_dir:
                swarm_dir = os.path.realpath(raw_swarm_dir)
                seed_file = os.path.join(swarm_dir, "seed.txt")
                with open(seed_file, "w", encoding="utf-8") as sf:
                    sf.write("SEED_VALUE_42\n")

                swarm_rule_path = os.path.join(test_config_dir, "rules", "swarm_rule.md")
                with open(swarm_rule_path, "w", encoding="utf-8") as rf:
                    rf.write("---\ntrigger: always_on\ndescription: Global swarm rule\n---\nSWARM_GLOBAL_RULE_99\n")

                _, proj_swarm = http_json(
                    base_url, "POST", "/api/projects", {"path": swarm_dir, "name": "SwarmProj"}
                )
                proj_swarm_id = proj_swarm["id"]

                try:
                    _, chat_swarm = http_json(
                        base_url,
                        "POST",
                        "/api/chats",
                        {"project_id": proj_swarm_id, "model": "mock-reasoner-v1", "reasoning": "high"},
                    )
                    swarm_root_id = chat_swarm["id"]

                    # Nested sync delegation: @main -> @architect -> @scout (read_only=True, can_spawn=False)
                    scout_script = {
                        "steps": [
                            [
                                {"name": "Read_File", "args": {"path": "seed.txt"}},
                                {"name": "List_Agents", "args": {}},
                                {"name": "Write_File", "args": {"path": "forbidden.txt", "content": "bad"}},
                                {"name": "Spawn_Subagent", "args": {"name": "illegal", "task": "nope"}},
                            ]
                        ],
                        "reply": "SCOUT_REPORT_OK",
                    }
                    architect_script = {
                        "steps": [
                            [
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "scout",
                                        "role": "Read-only file scout",
                                        "model": "mock-fast-v1",
                                        "reasoning": "off",
                                        "read_only": True,
                                        "can_spawn": False,
                                        "wait": True,
                                        "task": "[CASE:RW_SCRIPT] " + json.dumps(scout_script),
                                    },
                                }
                            ]
                        ],
                        "reply": "ARCHITECT_SYNTHESIS_OK",
                    }
                    main_nested_script = {
                        "steps": [
                            [
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "architect",
                                        "role": "Lead system architect",
                                        "model": "mock-fast-v1",
                                        "reasoning": "low",
                                        "include_rules": True,
                                        "wait": True,
                                        "task": "[CASE:RW_SCRIPT] " + json.dumps(architect_script),
                                    },
                                }
                            ]
                        ],
                        "reply": "MAIN_DELEGATION_DONE",
                    }

                    req_before_swarm = len(mock_state.snapshot_chats())
                    st_sw, ev_sw, err_sw = http_sse(
                        base_url,
                        f"/api/chats/{swarm_root_id}/send",
                        {"content": "[CASE:RW_SCRIPT] " + json.dumps(main_nested_script)},
                        timeout=30.0,
                    )
                    sw_reqs = [
                        r for r in mock_state.snapshot_chats()[req_before_swarm:]
                        if r["body"].get("stream") is True
                    ]
                    sw_tool_res = {
                        p.get("id"): p
                        for name, p in ev_sw
                        if name == "tool_call_result" and isinstance(p, dict)
                    }
                    main_spawn_out = str(sw_tool_res.get("call_rw_0_0", {}).get("result", ""))

                    # Verify opt-in rule inheritance (include_rules=True on @architect, default False on @scout)
                    # and <active_agents> placement in final user message rather than system prompt
                    all_sw_sys_prompts = [
                        (r["body"].get("messages") or [{}])[0].get("content", "")
                        for r in sw_reqs
                    ]
                    arch_sys_prompts = [
                        sp
                        for sp in all_sw_sys_prompts
                        if "Identity: You are subagent `@architect`" in sp
                    ]
                    scout_sys_prompts = [
                        sp
                        for sp in all_sw_sys_prompts
                        if "Identity: You are subagent `@scout`" in sp
                    ]
                    arch_rules_ok = len(arch_sys_prompts) >= 1 and all(
                        "SWARM_GLOBAL_RULE_99" in sp
                        and "<always_on_rules>" in sp
                        and "<agent_network>" in sp
                        and sp.index("<always_on_rules>") < sp.index("<agent_network>")
                        for sp in arch_sys_prompts
                    )
                    scout_no_rules_ok = len(scout_sys_prompts) >= 1 and all(
                        "<agent_network>" in sp and "SWARM_GLOBAL_RULE_99" not in sp
                        for sp in scout_sys_prompts
                    )
                    no_active_in_sys_ok = len(all_sw_sys_prompts) >= 3 and all(
                        "Active agents in this session:" not in sp for sp in all_sw_sys_prompts
                    )
                    sub_user_tail_reqs = [
                        r
                        for r in sw_reqs
                        if "Identity: You are subagent"
                        in (r["body"].get("messages") or [{}])[0].get("content", "")
                        and (r["body"].get("messages") or [{}])[-1].get("role") == "user"
                    ]
                    active_in_user_tail_ok = len(sub_user_tail_reqs) >= 2 and all(
                        "<active_agents>" in str((r["body"].get("messages") or [{}])[-1].get("content", ""))
                        and "</active_agents>"
                        in str((r["body"].get("messages") or [{}])[-1].get("content", ""))
                        and "Active agents in this session:"
                        in str((r["body"].get("messages") or [{}])[-1].get("content", ""))[
                            str((r["body"].get("messages") or [{}])[-1].get("content", "")).index(
                                "<active_agents>"
                            ) : str((r["body"].get("messages") or [{}])[-1].get("content", "")).index(
                                "</active_agents>"
                            )
                        ]
                        for r in sub_user_tail_reqs
                    )
                    inherited_rules_ok = (
                        arch_rules_ok
                        and scout_no_rules_ok
                        and no_active_in_sys_ok
                        and active_in_user_tail_ok
                    )
                    logger.check(
                        "subagent include_rules opt-in ordering (<always_on_rules> before <agent_network>) and <active_agents> in user tail",
                        inherited_rules_ok,
                        f"arch_ok={arch_rules_ok} scout_ok={scout_no_rules_ok} no_sys_active={no_active_in_sys_ok} user_tail_active={active_in_user_tail_ok}",
                    )

                    code_sub_api, swarm_topo = http_json(
                        base_url, "GET", f"/api/chats/{swarm_root_id}/subagents"
                    )
                    sub_list = swarm_topo.get("subagents", []) if isinstance(swarm_topo, dict) else []
                    arch_node = next((s for s in sub_list if s.get("agent_name") == "architect"), None)
                    scout_node = next((s for s in sub_list if s.get("agent_name") == "scout"), None)

                    _, root_chats_only = http_json(base_url, "GET", "/api/chats")
                    sub_ids_set = {s.get("id") for s in sub_list}
                    no_subs_in_root_list = all(
                        c.get("id") not in sub_ids_set for c in (root_chats_only or [])
                    )

                    scout_detail = {}
                    if scout_node:
                        _, scout_detail = http_json(base_url, "GET", f"/api/chats/{scout_node['id']}")
                    scout_blocks = (
                        (scout_detail.get("messages") or [{}, {}])[-1].get("blocks", [])
                        if isinstance(scout_detail, dict)
                        else []
                    )
                    scout_tool_blocks = [b for b in scout_blocks if b.get("type") == "tool_call"]

                    logger.check(
                        "nested Spawn_Subagent (@main -> @architect -> @scout), rule inheritance & read_only/can_spawn enforcement",
                        st_sw == 200
                        and err_sw is None
                        and "ARCHITECT_SYNTHESIS_OK" in main_spawn_out
                        and inherited_rules_ok
                        and code_sub_api == 200
                        and arch_node is not None
                        and scout_node is not None
                        and arch_node.get("parent_chat_id") == swarm_root_id
                        and scout_node.get("parent_chat_id") == arch_node.get("id")
                        and arch_node.get("model") == "mock-fast-v1"
                        and no_subs_in_root_list
                        and not os.path.exists(os.path.join(swarm_dir, "forbidden.txt"))
                        and len(scout_tool_blocks) == 4
                        and scout_tool_blocks[0].get("is_error") is False
                        and scout_tool_blocks[1].get("is_error") is False
                        and scout_tool_blocks[2].get("is_error") is True
                        and scout_tool_blocks[3].get("is_error") is True,
                        f"subs={[s.get('agent_name') for s in sub_list]} inherited={inherited_rules_ok}",
                    )

                    # Manual side-chat message directly from user to @architect
                    arch_id = arch_node["id"]
                    st_manual, ev_manual, err_manual = http_sse(
                        base_url,
                        f"/api/chats/{arch_id}/send",
                        {"content": "Direct manual question in side chat"},
                    )
                    _, arch_after_manual = http_json(base_url, "GET", f"/api/chats/{arch_id}")
                    arch_msgs = arch_after_manual.get("messages", []) if isinstance(arch_after_manual, dict) else []
                    logger.check(
                        "manual user message in subagent side chat streams and preserves @handle title",
                        st_manual == 200
                        and err_manual is None
                        and arch_after_manual.get("chat", {}).get("title") == "@architect"
                        and any(
                            m.get("role") == "user"
                            and m.get("wakeup_source") is None
                            and m.get("content") == "Direct manual question in side chat"
                            for m in arch_msgs
                        ),
                        f"arch_msg_count={len(arch_msgs)}",
                    )

                    # Async background swarm (wait=False) + peer-to-peer Send_Agent_Message (@coder -> @reviewer -> @main)
                    reviewer_wakeup_script = {
                        "steps": [
                            [
                                {"name": "Read_File", "args": {"path": "peer_artifact.txt"}},
                                {
                                    "name": "Send_Agent_Message",
                                    "args": {
                                        "to": "main",
                                        "message": "PEER_CHAIN_VERIFIED_OK",
                                        "wait": False,
                                    },
                                },
                            ]
                        ],
                        "reply": "Reviewer notified main.",
                    }
                    coder_async_script = {
                        "steps": [
                            [
                                {
                                    "name": "Write_File",
                                    "args": {"path": "peer_artifact.txt", "content": "CODER_DATA_777\n"},
                                },
                                {
                                    "name": "Send_Agent_Message",
                                    "args": {
                                        "to": "@reviewer",
                                        "message": "[CASE:RW_SCRIPT] " + json.dumps(reviewer_wakeup_script),
                                        "wait": False,
                                    },
                                },
                            ]
                        ],
                        "reply": "Coder sent artifact to reviewer.",
                    }
                    async_launch_script = {
                        "steps": [
                            [
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "reviewer",
                                        "task": "Stand by for @coder.",
                                        "wait": True,
                                    },
                                },
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "coder",
                                        "task": "[CASE:RW_SCRIPT] " + json.dumps(coder_async_script),
                                        "wait": False,
                                    },
                                },
                            ]
                        ],
                        "reply": "Launched async coder and reviewer.",
                    }

                    st_peer, _, err_peer = http_sse(
                        base_url,
                        f"/api/chats/{swarm_root_id}/send",
                        {"content": "[CASE:RW_SCRIPT] " + json.dumps(async_launch_script)},
                        timeout=30.0,
                    )

                    # Poll until @main receives the autonomous wakeup from @reviewer and finishes its reply
                    peer_settled = False
                    deadline_peer = time.monotonic() + 12.0
                    while time.monotonic() < deadline_peer:
                        _, root_det = http_json(base_url, "GET", f"/api/chats/{swarm_root_id}")
                        _, topo_now = http_json(base_url, "GET", f"/api/chats/{swarm_root_id}/subagents")
                        r_msgs = root_det.get("messages", []) if isinstance(root_det, dict) else []
                        has_rev_wakeup = any(
                            m.get("wakeup_source") == "agent:reviewer"
                            and "PEER_CHAIN_VERIFIED_OK" in m.get("content", "")
                            for m in r_msgs
                        )
                        all_idle = root_det.get("chat", {}).get("status") == "idle" and all(
                            s.get("status") == "idle"
                            for s in (topo_now.get("subagents", []) if isinstance(topo_now, dict) else [])
                        )
                        if has_rev_wakeup and all_idle and r_msgs and r_msgs[-1].get("role") == "assistant":
                            peer_settled = True
                            break
                        time.sleep(0.08)

                    _, topo_after_peer = http_json(
                        base_url, "GET", f"/api/chats/{swarm_root_id}/subagents"
                    )
                    edge_pairs = {
                        (e.get("sender_name"), e.get("recipient_name"))
                        for e in (topo_after_peer.get("messages", []) if isinstance(topo_after_peer, dict) else [])
                    }
                    logger.check(
                        "async peer-to-peer Send_Agent_Message (@coder -> @reviewer -> @main) wakes idle recipients",
                        st_peer == 200
                        and err_peer is None
                        and peer_settled
                        and ("coder", "reviewer") in edge_pairs
                        and ("reviewer", "main") in edge_pairs,
                        f"settled={peer_settled} edges={edge_pairs}",
                    )

                    # Cascade Stop: spawn a slow background subagent, then stop the root chat
                    slow_spawn_script = {
                        "steps": [
                            [
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "slow-worker",
                                        "task": "[CASE:SLOW_STOP] Long subagent task",
                                        "wait": False,
                                    },
                                }
                            ]
                        ],
                        "reply": "Spawned slow worker.",
                    }
                    http_sse(
                        base_url,
                        f"/api/chats/{swarm_root_id}/send",
                        {"content": "[CASE:RW_SCRIPT] " + json.dumps(slow_spawn_script)},
                    )

                    slow_running = False
                    deadline_slow = time.monotonic() + 8.0
                    while time.monotonic() < deadline_slow:
                        _, t_slow = http_json(base_url, "GET", f"/api/chats/{swarm_root_id}/subagents")
                        sw_node = next(
                            (
                                s
                                for s in (t_slow.get("subagents", []) if isinstance(t_slow, dict) else [])
                                if s.get("agent_name") == "slow-worker"
                            ),
                            None,
                        )
                        if sw_node and sw_node.get("status") == "generating":
                            slow_running = True
                            break
                        time.sleep(0.05)

                    rw_while_sub_busy, _ = http_json(
                        base_url, "POST", f"/api/chats/{swarm_root_id}/rewind", {"message_seq": 1}
                    )
                    stop_cas_code, stop_cas_body = http_json(
                        base_url, "POST", f"/api/chats/{swarm_root_id}/stop", {}
                    )

                    all_stopped_idle = False
                    deadline_idle = time.monotonic() + 6.0
                    while time.monotonic() < deadline_idle:
                        _, t_after_stop = http_json(
                            base_url, "GET", f"/api/chats/{swarm_root_id}/subagents"
                        )
                        if all(
                            s.get("status") == "idle"
                            for s in (
                                t_after_stop.get("subagents", [])
                                if isinstance(t_after_stop, dict)
                                else []
                            )
                        ):
                            all_stopped_idle = True
                            break
                        time.sleep(0.05)

                    logger.check(
                        "cascade POST /stop on root chat halts running subagents and blocks rewind while busy",
                        slow_running
                        and rw_while_sub_busy == 409
                        and stop_cas_code == 200
                        and isinstance(stop_cas_body, dict)
                        and stop_cas_body.get("stopped") is True
                        and all_stopped_idle,
                        f"slow_running={slow_running} rw_busy={rw_while_sub_busy} stop={stop_cas_body}",
                    )

                    # Swarm Rewind: Turn 1 spawns @keep-sub (writes turn1.txt); Turn 2 edits turn1.txt via @keep-sub & spawns @temp-sub (writes turn2.txt)
                    _, chat_sw_rw = http_json(
                        base_url, "POST", "/api/chats", {"project_id": proj_swarm_id}
                    )
                    sw_rw_id = chat_sw_rw["id"]

                    t1_sub_script = {
                        "steps": [
                            [
                                {
                                    "name": "Write_File",
                                    "args": {"path": "sub_shared.txt", "content": "TURN_1_STATE\n"},
                                }
                            ]
                        ],
                        "reply": "Turn 1 sub done.",
                    }
                    t1_main_script = {
                        "steps": [
                            [
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "keep-sub",
                                        "task": "[CASE:RW_SCRIPT] " + json.dumps(t1_sub_script),
                                        "wait": True,
                                    },
                                }
                            ]
                        ],
                        "reply": "Turn 1 root done.",
                    }
                    http_sse(
                        base_url,
                        f"/api/chats/{sw_rw_id}/send",
                        {"content": "[CASE:RW_SCRIPT] " + json.dumps(t1_main_script)},
                    )

                    t2_keep_msg_script = {
                        "steps": [
                            [
                                {
                                    "name": "Write_File",
                                    "args": {"path": "sub_shared.txt", "content": "TURN_2_MUTATED\n"},
                                }
                            ]
                        ],
                        "reply": "Mutated in turn 2.",
                    }
                    t2_temp_sub_script = {
                        "steps": [
                            [
                                {
                                    "name": "Write_File",
                                    "args": {"path": "sub_temp_turn2.txt", "content": "TEMP_TURN_2\n"},
                                }
                            ]
                        ],
                        "reply": "Created temp file in turn 2.",
                    }
                    t2_main_script = {
                        "steps": [
                            [
                                {
                                    "name": "Send_Agent_Message",
                                    "args": {
                                        "to": "@keep-sub",
                                        "message": "[CASE:RW_SCRIPT] " + json.dumps(t2_keep_msg_script),
                                        "wait": True,
                                    },
                                },
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "temp-sub",
                                        "task": "[CASE:RW_SCRIPT] " + json.dumps(t2_temp_sub_script),
                                        "wait": True,
                                    },
                                },
                            ]
                        ],
                        "reply": "Turn 2 root done.",
                    }
                    http_sse(
                        base_url,
                        f"/api/chats/{sw_rw_id}/send",
                        {"content": "[CASE:RW_SCRIPT] " + json.dumps(t2_main_script)},
                    )

                    shared_path = os.path.join(swarm_dir, "sub_shared.txt")
                    temp_t2_path = os.path.join(swarm_dir, "sub_temp_turn2.txt")
                    pre_rewind_ok = (
                        os.path.isfile(temp_t2_path)
                        and open(shared_path, "r", encoding="utf-8").read() == "TURN_2_MUTATED\n"
                    )

                    rw_sw_code, _ = http_json(
                        base_url, "POST", f"/api/chats/{sw_rw_id}/rewind", {"message_seq": 3}
                    )
                    _, topo_after_rw = http_json(
                        base_url, "GET", f"/api/chats/{sw_rw_id}/subagents"
                    )
                    rem_subs = topo_after_rw.get("subagents", []) if isinstance(topo_after_rw, dict) else []
                    keep_after = rem_subs[0] if len(rem_subs) == 1 else None
                    keep_msgs_after = []
                    if keep_after:
                        _, kd = http_json(base_url, "GET", f"/api/chats/{keep_after['id']}")
                        keep_msgs_after = kd.get("messages", []) if isinstance(kd, dict) else []

                    restored_shared = (
                        open(shared_path, "r", encoding="utf-8").read()
                        if os.path.isfile(shared_path)
                        else ""
                    )

                    logger.check(
                        "Rewind rolls back subagent file edits, prunes turn-2 subagents, and trims earlier subagent history",
                        pre_rewind_ok
                        and rw_sw_code == 200
                        and not os.path.exists(temp_t2_path)
                        and restored_shared == "TURN_1_STATE\n"
                        and len(rem_subs) == 1
                        and rem_subs[0].get("agent_name") == "keep-sub"
                        and len(keep_msgs_after) == 2,
                        f"rw_code={rw_sw_code} restored={restored_shared!r} rem_subs={[s.get('agent_name') for s in rem_subs]} keep_msgs={len(keep_msgs_after)}",
                    )
                finally:
                    if os.path.exists(swarm_rule_path):
                        os.remove(swarm_rule_path)
                    http_json(base_url, "DELETE", f"/api/projects/{proj_swarm_id}")

            # =====================================================================
            # Section A: Edit_File Multi-Edit (edits array)
            # =====================================================================
            logger.info("\n=== Section A: Edit_File Multi-Edit ===")
            with temp_dir_force(prefix="harness_sec_a_") as raw_sec_a_dir:
                sec_a_dir = os.path.realpath(raw_sec_a_dir)
                multi_path = os.path.join(sec_a_dir, "multi.txt")
                with open(multi_path, "w", encoding="utf-8", newline="\n") as f:
                    f.write("alpha\nbeta\ngamma\ndelta\n")

                _, chat_sec_a = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                )
                chat_a_id = chat_sec_a["id"]

                a1_spec = {
                    "steps": [
                        [
                            {
                                "name": "Edit_File",
                                "args": {
                                    "path": multi_path,
                                    "edits": [
                                        {"target": "alpha", "replacement": "ALPHA"},
                                        {"target": "ALPHA\nbeta", "replacement": "ALPHA_BETA"},
                                        {"target": "delta", "replacement": "DELTA_2"},
                                    ],
                                },
                            }
                        ]
                    ],
                    "reply": "Applied 3 sequential edits.",
                }
                st_a1, events_a1, err_a1 = http_sse(
                    base_url,
                    f"/api/chats/{chat_a_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(a1_spec)}"},
                )
                a1_res = next(
                    (p for n, p in events_a1 if n == "tool_call_result" and isinstance(p, dict)),
                    {},
                )
                with open(multi_path, "r", encoding="utf-8") as f:
                    a1_disk = f.read()
                with contextlib.closing(sqlite3.connect(test_db)) as db_conn:
                    a1_backup_rows = db_conn.execute(
                        "SELECT COUNT(*) FROM turn_file_backups WHERE chat_id = ? AND seq = 1",
                        (chat_a_id,),
                    ).fetchone()[0]
                logger.check(
                    "Edit_File edits array applies 3 sequential edits with single backup row",
                    st_a1 == 200
                    and err_a1 is None
                    and a1_res.get("is_error") is False
                    and "3 edit(s)" in str(a1_res.get("result", ""))
                    and a1_disk == "ALPHA_BETA\ngamma\nDELTA_2\n"
                    and a1_backup_rows == 1,
                    f"st={st_a1} backups={a1_backup_rows} disk={a1_disk!r} res={a1_res}",
                )

                # Turn 2: Edit #2 fails -> atomic error, zero partial modification, zero new backup row
                a2_spec = {
                    "steps": [
                        [
                            {
                                "name": "Edit_File",
                                "args": {
                                    "path": multi_path,
                                    "edits": [
                                        {"target": "ALPHA_BETA", "replacement": "BROKEN_PARTIAL"},
                                        {"target": "MISSING_TARGET_XYZ", "replacement": "NOOP"},
                                    ],
                                },
                            }
                        ]
                    ],
                    "reply": "Reported failed multi-edit.",
                }
                st_a2, events_a2, err_a2 = http_sse(
                    base_url,
                    f"/api/chats/{chat_a_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(a2_spec)}"},
                )
                a2_res = next(
                    (p for n, p in events_a2 if n == "tool_call_result" and isinstance(p, dict)),
                    {},
                )
                with open(multi_path, "r", encoding="utf-8") as f:
                    a2_disk = f.read()
                with contextlib.closing(sqlite3.connect(test_db)) as db_conn:
                    a2_backup_rows = db_conn.execute(
                        "SELECT COUNT(*) FROM turn_file_backups WHERE chat_id = ? AND seq = 3",
                        (chat_a_id,),
                    ).fetchone()[0]
                logger.check(
                    "Edit_File multi-edit failure leaves disk untouched with no partial edits",
                    st_a2 == 200
                    and err_a2 is None
                    and a2_res.get("is_error") is True
                    and "Edit #2 failed" in str(a2_res.get("result", ""))
                    and a2_disk == "ALPHA_BETA\ngamma\nDELTA_2\n"
                    and a2_backup_rows == 0,
                    f"st={st_a2} backups={a2_backup_rows} disk={a2_disk!r} res={a2_res}",
                )

            # =====================================================================
            # Section B: Move_File & Delete_File + Lightweight Rewind
            # =====================================================================
            logger.info("\n=== Section B: Move_File, Delete_File & Lightweight Rewind ===")
            with temp_dir_force(prefix="harness_sec_b_") as raw_sec_b_dir:
                sec_b_dir = os.path.realpath(raw_sec_b_dir)
                src_doc_path = os.path.join(sec_b_dir, "src_doc.txt")
                moved_doc_path = os.path.join(sec_b_dir, "nested", "sub", "moved_doc.txt")
                doomed_path = os.path.join(sec_b_dir, "doomed.txt")
                src_bytes = b"MOVE_ME_BYTES\r\n"
                doomed_bytes = b"DELETE_ME_BYTES\r\n"
                with open(src_doc_path, "wb") as f:
                    f.write(src_bytes)
                with open(doomed_path, "wb") as f:
                    f.write(doomed_bytes)

                _, proj_b = http_json(
                    base_url, "POST", "/api/projects", {"name": "Proj Sec B", "path": sec_b_dir}
                )
                proj_b_id = proj_b["id"]
                try:
                    _, chat_b = http_json(
                        base_url,
                        "POST",
                        "/api/chats",
                        {
                            "provider_id": provider_id,
                            "model": "mock-fast-v1",
                            "reasoning_level": "off",
                            "project_id": proj_b_id,
                        },
                    )
                    chat_b_id = chat_b["id"]

                    b_spec = {
                        "steps": [
                            [
                                {
                                    "name": "Move_File",
                                    "args": {
                                        "source": "src_doc.txt",
                                        "destination": "nested/sub/moved_doc.txt",
                                    },
                                },
                                {
                                    "name": "Delete_File",
                                    "args": {"path": "doomed.txt"},
                                },
                            ]
                        ],
                        "reply": "Moved and deleted files.",
                    }
                    st_b1, events_b1, err_b1 = http_sse(
                        base_url,
                        f"/api/chats/{chat_b_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(b_spec)}"},
                    )
                    b_results = [
                        p for n, p in events_b1 if n == "tool_call_result" and isinstance(p, dict)
                    ]
                    moved_bytes = (
                        open(moved_doc_path, "rb").read() if os.path.isfile(moved_doc_path) else b""
                    )
                    with contextlib.closing(sqlite3.connect(test_db)) as db_conn:
                        b_snap_rows = db_conn.execute(
                            "SELECT COUNT(*) FROM turn_snapshots WHERE chat_id = ?",
                            (chat_b_id,),
                        ).fetchone()[0]
                        b_backup_rows = db_conn.execute(
                            "SELECT COUNT(*) FROM turn_file_backups WHERE chat_id = ? AND seq = 1",
                            (chat_b_id,),
                        ).fetchone()[0]
                    logger.check(
                        "Move_File & Delete_File succeed without triggering Shadow-Git (0 turn_snapshots)",
                        st_b1 == 200
                        and err_b1 is None
                        and len(b_results) == 2
                        and all(r.get("is_error") is False for r in b_results)
                        and not os.path.exists(src_doc_path)
                        and moved_bytes == src_bytes
                        and not os.path.exists(doomed_path)
                        and b_snap_rows == 0
                        and b_backup_rows >= 3,
                        f"st={st_b1} snap={b_snap_rows} backups={b_backup_rows}",
                    )

                    rw_b_code, _ = http_json(
                        base_url,
                        "POST",
                        f"/api/chats/{chat_b_id}/rewind",
                        {"message_seq": 1},
                    )
                    restored_src = (
                        open(src_doc_path, "rb").read() if os.path.isfile(src_doc_path) else b""
                    )
                    restored_doomed = (
                        open(doomed_path, "rb").read() if os.path.isfile(doomed_path) else b""
                    )
                    logger.check(
                        "Rewind restores moved & deleted files byte-for-byte and removes empty dest dirs",
                        rw_b_code == 200
                        and restored_src == src_bytes
                        and not os.path.exists(moved_doc_path)
                        and not os.path.exists(os.path.join(sec_b_dir, "nested", "sub"))
                        and not os.path.exists(os.path.join(sec_b_dir, "nested"))
                        and restored_doomed == doomed_bytes,
                        f"rw={rw_b_code} src_ok={restored_src == src_bytes} nested_exists={os.path.exists(os.path.join(sec_b_dir, 'nested'))} doomed_ok={restored_doomed == doomed_bytes}",
                    )
                finally:
                    http_json(base_url, "DELETE", f"/api/projects/{proj_b_id}")

            # =====================================================================
            # Section C: Powershell detached: true
            # =====================================================================
            logger.info("\n=== Section C: Powershell Detached Process ===")
            with temp_dir_force(prefix="harness_sec_c_") as raw_sec_c_dir:
                sec_c_dir = os.path.realpath(raw_sec_c_dir)
                sleeper_py = os.path.join(sec_c_dir, "sleeper.py")
                pid_file = os.path.join(sec_c_dir, "child_pid.txt")
                with open(sleeper_py, "w", encoding="utf-8") as f:
                    f.write(
                        "import os, time\n"
                        f"with open({pid_file!r}, 'w', encoding='utf-8') as out:\n"
                        "    out.write(str(os.getpid()))\n"
                        "time.sleep(30)\n"
                    )

                _, chat_c = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                )
                chat_c_id = chat_c["id"]

                ps_cmd = f"& '{sys.executable}' '{sleeper_py}'"
                c_spec = {
                    "steps": [
                        [
                            {
                                "name": "Powershell",
                                "args": {"command": ps_cmd, "detached": True},
                            }
                        ]
                    ],
                    "reply": "Detached sleeper launched.",
                }
                ps_pid = 0
                child_pid = 0
                try:
                    t_c0 = time.monotonic()
                    st_c, events_c, err_c = http_sse(
                        base_url,
                        f"/api/chats/{chat_c_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(c_spec)}"},
                        timeout=15.0,
                    )
                    c_elapsed = time.monotonic() - t_c0
                    c_res = next(
                        (p for n, p in events_c if n == "tool_call_result" and isinstance(p, dict)),
                        {},
                    )
                    c_res_text = str(c_res.get("result", ""))
                    m_pid = re.search(r"PID:\s*(\d+)", c_res_text)
                    ps_pid = int(m_pid.group(1)) if m_pid else 0

                    deadline_c = time.monotonic() + 2.0
                    while time.monotonic() < deadline_c and not os.path.isfile(pid_file):
                        time.sleep(0.05)
                    if os.path.isfile(pid_file):
                        try:
                            child_pid = int(open(pid_file, "r", encoding="utf-8").read().strip())
                        except Exception:
                            child_pid = 0

                    ps_alive_after_done = is_pid_alive(ps_pid) if ps_pid else False
                    child_alive_after_done = is_pid_alive(child_pid) if child_pid else False
                    logger.check(
                        "Powershell detached=true returns quickly and spawned PID survives past turn done",
                        st_c == 200
                        and err_c is None
                        and any(n == "done" for n, _ in events_c)
                        and c_elapsed < 10.0
                        and c_res.get("is_error") is False
                        and "Detached process running" in c_res_text
                        and ps_pid > 0
                        and child_pid > 0
                        and ps_alive_after_done
                        and child_alive_after_done,
                        f"st={st_c} elapsed={c_elapsed:.2f}s ps_pid={ps_pid} child_pid={child_pid} alive=({ps_alive_after_done},{child_alive_after_done})",
                    )
                finally:
                    for kill_pid in (child_pid, ps_pid):
                        if kill_pid > 0 and is_pid_alive(kill_pid):
                            subprocess.run(
                                ["taskkill", "/F", "/T", "/PID", str(kill_pid)],
                                capture_output=True,
                                check=False,
                            )
                            wait_pid_dead(kill_pid, timeout=3.0)

            # =====================================================================
            # Section D: Full 16-Tool Schema & Spawn_Subagent include_rules Check
            # =====================================================================
            logger.info("\n=== Section D: Tool Schemas & include_rules ===")
            _, chat_d = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
            )
            req_idx_d = len(mock_state.snapshot_chats())
            st_d, _, err_d = http_sse(
                base_url,
                f"/api/chats/{chat_d['id']}/send",
                {"content": "Inspect tool definitions"},
            )
            d_reqs = [
                r
                for r in mock_state.snapshot_chats()[req_idx_d:]
                if r["body"].get("stream") is True
            ]
            raw_tools_d = d_reqs[0]["body"].get("tools") or [] if d_reqs else []
            tools_map_d = {
                t["function"]["name"]: t["function"]
                for t in raw_tools_d
                if isinstance(t, dict) and isinstance(t.get("function"), dict)
            }
            expected_core_tools = {
                "Read_File",
                "Write_File",
                "Edit_File",
                "Move_File",
                "Delete_File",
                "View_Media",
                "Grep",
                "Find_Files",
                "Powershell",
                "Background_Terminal",
                "Manage_Terminal",
                "Ask_Choice",
                "Spawn_Subagent",
                "Send_Agent_Message",
                "List_Agents",
                "Read_Agent_Chat",
                "Stop_Subagent",
                "Delete_Subagent",
            }
            sub_props = tools_map_d.get("Spawn_Subagent", {}).get("parameters", {}).get("properties", {})
            ps_props = tools_map_d.get("Powershell", {}).get("parameters", {}).get("properties", {})
            edit_props = tools_map_d.get("Edit_File", {}).get("parameters", {}).get("properties", {})
            move_props = tools_map_d.get("Move_File", {}).get("parameters", {}).get("properties", {})
            del_props = tools_map_d.get("Delete_File", {}).get("parameters", {}).get("properties", {})
            choice_props = tools_map_d.get("Ask_Choice", {}).get("parameters", {}).get("properties", {})
            logger.check(
                "Root chat tool schemas expose all 18 tools and new parameters (include_rules, delete, detached, edits, etc.)",
                st_d == 200
                and err_d is None
                and expected_core_tools.issubset(set(tools_map_d.keys()))
                and sub_props.get("include_rules", {}).get("type") == "boolean"
                and sub_props.get("include_rules", {}).get("default") is False
                and sub_props.get("delete", {}).get("type") == "boolean"
                and sub_props.get("delete", {}).get("default") is False
                and sub_props.get("no_tools", {}).get("type") == "boolean"
                and sub_props.get("no_tools", {}).get("default") is False
                and sub_props.get("attach_files", {}).get("type") == "array"
                and sub_props.get("attach_commands", {}).get("type") == "array"
                and ps_props.get("detached", {}).get("type") == "boolean"
                and ps_props.get("detached", {}).get("default") is False
                and edit_props.get("edits", {}).get("type") == "array"
                and {"source", "destination", "overwrite"}.issubset(set(move_props.keys()))
                and {"path", "recursive"}.issubset(set(del_props.keys()))
                and choice_props.get("question", {}).get("type") == "string"
                and choice_props.get("options", {}).get("type") == "array",
                f"tools={sorted(tools_map_d.keys())} include_rules={sub_props.get('include_rules')}",
            )

            # =====================================================================
            # Section E: View_Media (PDF, WAV, MP4)
            # =====================================================================
            logger.info("\n=== Section E: View_Media (PDF, WAV, MP4) ===")
            with temp_dir_force(prefix="harness_sec_e_") as raw_sec_e_dir:
                sec_e_dir = os.path.realpath(raw_sec_e_dir)
                pdf_bytes = b"%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\ntrailer<</Root 1 0 R>>\n%%EOF\n"
                wav_bytes = (
                    b"RIFF"
                    + struct.pack("<I", 40)
                    + b"WAVEfmt "
                    + struct.pack("<IHHIIHH", 16, 1, 1, 8000, 8000, 1, 8)
                    + b"data"
                    + struct.pack("<I", 4)
                    + b"\x00\x00\x00\x00"
                )
                mp4_bytes = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00isomiso2mp41"

                pdf_path = os.path.join(sec_e_dir, "doc.pdf")
                wav_path = os.path.join(sec_e_dir, "clip.wav")
                mp4_path = os.path.join(sec_e_dir, "vid.mp4")
                for p_media, b_media in ((pdf_path, pdf_bytes), (wav_path, wav_bytes), (mp4_path, mp4_bytes)):
                    with open(p_media, "wb") as f:
                        f.write(b_media)

                pdf_b64 = base64.b64encode(pdf_bytes).decode("ascii")
                wav_b64 = base64.b64encode(wav_bytes).decode("ascii")
                mp4_b64 = base64.b64encode(mp4_bytes).decode("ascii")

                _, chat_e = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                )
                chat_e_id = chat_e["id"]
                e_spec = {
                    "steps": [
                        [
                            {"name": "View_Media", "args": {"path": pdf_path}},
                            {"name": "View_Media", "args": {"path": wav_path}},
                            {"name": "View_Media", "args": {"path": mp4_path}},
                        ]
                    ],
                    "reply": "Processed PDF, WAV, and MP4.",
                }
                req_idx_e1 = len(mock_state.snapshot_chats())
                st_e1, events_e1, err_e1 = http_sse(
                    base_url,
                    f"/api/chats/{chat_e_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(e_spec)}"},
                )
                e1_by_id = {
                    p.get("id"): p
                    for n, p in events_e1
                    if n == "tool_call_result" and isinstance(p, dict)
                }
                e1_results = [
                    e1_by_id.get("call_rw_0_0", {}),
                    e1_by_id.get("call_rw_0_1", {}),
                    e1_by_id.get("call_rw_0_2", {}),
                ]
                e1_dtos = [r.get("image") for r in e1_results if isinstance(r.get("image"), dict)]
                e1_mimes = [d.get("mime_type") for d in e1_dtos]

                http_media_ok = True
                for dto, exp_mime, exp_bytes in (
                    (e1_dtos[0] if len(e1_dtos) > 0 else {}, "application/pdf", pdf_bytes),
                    (e1_dtos[1] if len(e1_dtos) > 1 else {}, "audio/wav", wav_bytes),
                    (e1_dtos[2] if len(e1_dtos) > 2 else {}, "video/mp4", mp4_bytes),
                ):
                    url_m = dto.get("url", "")
                    m_st, m_hdrs, m_body = http_bytes(base_url, url_m) if url_m else (0, {}, b"")
                    if m_st != 200 or m_hdrs.get("content-type") != exp_mime or m_body != exp_bytes:
                        http_media_ok = False

                e1_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_e1:]
                    if r["body"].get("stream") is True
                ]
                e1_step2_msgs = e1_reqs[1]["body"].get("messages", []) if len(e1_reqs) >= 2 else []
                expected_data_uris = {
                    f"data:application/pdf;base64,{pdf_b64}",
                    f"data:audio/wav;base64,{wav_b64}",
                    f"data:video/mp4;base64,{mp4_b64}",
                }
                e1_seen_uris = {
                    p.get("image_url", {}).get("url")
                    for m in e1_step2_msgs
                    if m.get("role") == "user" and isinstance(m.get("content"), list)
                    for p in m["content"]
                    if isinstance(p, dict) and p.get("type") == "image_url"
                }
                logger.check(
                    "View_Media loads PDF, WAV, MP4, serves exact Content-Type/bytes, and injects data URIs",
                    st_e1 == 200
                    and err_e1 is None
                    and len(e1_results) == 3
                    and all(r.get("is_error") is False for r in e1_results)
                    and e1_mimes == ["application/pdf", "audio/wav", "video/mp4"]
                    and http_media_ok
                    and expected_data_uris.issubset(e1_seen_uris),
                    f"st={st_e1} mimes={e1_mimes} http_ok={http_media_ok} uris={len(e1_seen_uris)}",
                )

                # Remove source files and verify Turn 2 retains all three media data URIs
                for p_media in (pdf_path, wav_path, mp4_path):
                    os.remove(p_media)
                req_idx_e2 = len(mock_state.snapshot_chats())
                st_e2, events_e2, err_e2 = http_sse(
                    base_url,
                    f"/api/chats/{chat_e_id}/send",
                    {"content": "Follow-up after deleting source media files"},
                )
                e2_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_e2:]
                    if r["body"].get("stream") is True
                ]
                e2_msgs = e2_reqs[0]["body"].get("messages", []) if e2_reqs else []
                e2_seen_uris = {
                    p.get("image_url", {}).get("url")
                    for m in e2_msgs
                    if m.get("role") == "user" and isinstance(m.get("content"), list)
                    for p in m["content"]
                    if isinstance(p, dict) and p.get("type") == "image_url"
                }
                logger.check(
                    "View_Media Turn 2 retains PDF, WAV, and MP4 base64 data URIs after source removal",
                    st_e2 == 200
                    and err_e2 is None
                    and any(n == "done" for n, _ in events_e2)
                    and expected_data_uris.issubset(e2_seen_uris),
                    f"st={st_e2} uris={len(e2_seen_uris)}",
                )

                # Byte-budget pruning (24 MiB base64 cap): 3 heavy WAVs (~34.7 MiB b64 total, <= 10 files)
                # must evict the oldest WAV to a path reference while keeping the newest 2 inline.
                def _make_wav_of_size(total_bytes: int, marker: bytes) -> bytes:
                    data_len = max(len(marker), total_bytes - 44)
                    header = (
                        b"RIFF"
                        + struct.pack("<I", data_len + 36)
                        + b"WAVEfmt "
                        + struct.pack("<IHHIIHH", 16, 1, 1, 8000, 8000, 1, 8)
                        + b"data"
                        + struct.pack("<I", data_len)
                    )
                    return header + marker + (b"\x00" * (data_len - len(marker)))

                heavy1_bytes = _make_wav_of_size(10 * 1024 * 1024, b"HEAVY_WAV_ONE_01")
                heavy2_bytes = _make_wav_of_size(8 * 1024 * 1024, b"HEAVY_WAV_TWO_02")
                heavy3_bytes = _make_wav_of_size(8 * 1024 * 1024, b"HEAVY_WAV_THR_03")
                heavy1_path = os.path.join(sec_e_dir, "heavy_1.wav")
                heavy2_path = os.path.join(sec_e_dir, "heavy_2.wav")
                heavy3_path = os.path.join(sec_e_dir, "heavy_3.wav")
                for p_h, b_h in (
                    (heavy1_path, heavy1_bytes),
                    (heavy2_path, heavy2_bytes),
                    (heavy3_path, heavy3_bytes),
                ):
                    with open(p_h, "wb") as f:
                        f.write(b_h)

                heavy1_prefix = "data:audio/wav;base64," + base64.b64encode(heavy1_bytes[:63]).decode("ascii")
                heavy2_prefix = "data:audio/wav;base64," + base64.b64encode(heavy2_bytes[:63]).decode("ascii")
                heavy3_prefix = "data:audio/wav;base64," + base64.b64encode(heavy3_bytes[:63]).decode("ascii")

                _, chat_eb = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                )
                chat_eb_id = chat_eb["id"]
                eb_spec = {
                    "steps": [
                        [
                            {"name": "View_Media", "args": {"path": heavy1_path}},
                            {"name": "View_Media", "args": {"path": heavy2_path}},
                            {"name": "View_Media", "args": {"path": heavy3_path}},
                        ]
                    ],
                    "reply": "Reviewed all three heavy WAV files.",
                }
                req_idx_eb1 = len(mock_state.snapshot_chats())
                st_eb1, events_eb1, err_eb1 = http_sse(
                    base_url,
                    f"/api/chats/{chat_eb_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(eb_spec)}"},
                )
                eb1_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_eb1:]
                    if r["body"].get("stream") is True
                ]
                eb1_final_msgs = eb1_reqs[-1]["body"].get("messages", []) if eb1_reqs else []

                def _inspect_inline_media(msgs: list[dict]) -> tuple[list[str], str]:
                    urls: list[str] = []
                    texts: list[str] = []
                    for m in msgs:
                        c = m.get("content")
                        if isinstance(c, str):
                            texts.append(c)
                        elif isinstance(c, list):
                            for p in c:
                                if not isinstance(p, dict):
                                    continue
                                if p.get("type") == "image_url":
                                    u = p.get("image_url", {}).get("url")
                                    if isinstance(u, str):
                                        urls.append(u)
                                elif p.get("type") == "text" and isinstance(p.get("text"), str):
                                    texts.append(p["text"])
                    return urls, "\n".join(texts)

                max_media_b64_bytes = 24 * 1024 * 1024
                eb1_urls, eb1_text = _inspect_inline_media(eb1_final_msgs)
                eb1_total_bytes = sum(len(u) for u in eb1_urls)
                eb1_kept_2_3 = (
                    len(eb1_urls) == 2
                    and any(u.startswith(heavy2_prefix) for u in eb1_urls)
                    and any(u.startswith(heavy3_prefix) for u in eb1_urls)
                    and not any(u.startswith(heavy1_prefix) for u in eb1_urls)
                )
                eb1_has_old_link = (
                    "Older image/media omitted" in eb1_text and "heavy_1.wav" in eb1_text
                )
                logger.check(
                    "View_Media mid-turn byte budget (24 MiB base64) evicts oldest heavy WAV to path link",
                    st_eb1 == 200
                    and err_eb1 is None
                    and any(n == "done" for n, _ in events_eb1)
                    and eb1_total_bytes <= max_media_b64_bytes
                    and eb1_kept_2_3
                    and eb1_has_old_link,
                    f"st={st_eb1} urls={len(eb1_urls)} total_b64={eb1_total_bytes} kept_2_3={eb1_kept_2_3} link={eb1_has_old_link}",
                )

                # Turn 2 follow-up verifies lazy history loader enforces the same 24 MiB base64 cap
                req_idx_eb2 = len(mock_state.snapshot_chats())
                st_eb2, events_eb2, err_eb2 = http_sse(
                    base_url,
                    f"/api/chats/{chat_eb_id}/send",
                    {"content": "Continue after three heavy WAV files"},
                )
                eb2_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_eb2:]
                    if r["body"].get("stream") is True
                ]
                eb2_msgs = eb2_reqs[0]["body"].get("messages", []) if eb2_reqs else []
                eb2_urls, eb2_text = _inspect_inline_media(eb2_msgs)
                eb2_total_bytes = sum(len(u) for u in eb2_urls)
                eb2_kept_2_3 = (
                    len(eb2_urls) == 2
                    and any(u.startswith(heavy2_prefix) for u in eb2_urls)
                    and any(u.startswith(heavy3_prefix) for u in eb2_urls)
                    and not any(u.startswith(heavy1_prefix) for u in eb2_urls)
                )
                eb2_has_old_link = (
                    "Older image/media omitted" in eb2_text and "heavy_1.wav" in eb2_text
                )
                logger.check(
                    "View_Media Turn 2 lazy loader enforces 24 MiB base64 budget and keeps oldest WAV path link",
                    st_eb2 == 200
                    and err_eb2 is None
                    and any(n == "done" for n, _ in events_eb2)
                    and eb2_total_bytes <= max_media_b64_bytes
                    and eb2_kept_2_3
                    and eb2_has_old_link,
                    f"st={st_eb2} urls={len(eb2_urls)} total_b64={eb2_total_bytes} kept_2_3={eb2_kept_2_3} link={eb2_has_old_link}",
                )
                http_json(base_url, "DELETE", f"/api/chats/{chat_eb_id}")

                # Strict single-file oversized guard:
                # (1) View_Media must reject a 20 MiB raw file (> 18 MiB / 24 MiB base64) with compress/frames hint.
                oversized_bytes = _make_wav_of_size(20 * 1024 * 1024, b"OVERSIZED_20M_WAV")
                oversized_path = os.path.join(sec_e_dir, "oversized_20m.wav")
                with open(oversized_path, "wb") as f:
                    f.write(oversized_bytes)

                _, chat_ov = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                )
                chat_ov_id = chat_ov["id"]
                ov_spec = {
                    "steps": [[{"name": "View_Media", "args": {"path": oversized_path}}]],
                    "reply": "Will compress or extract frames under 18 MiB.",
                }
                req_idx_ov1 = len(mock_state.snapshot_chats())
                st_ov1, events_ov1, err_ov1 = http_sse(
                    base_url,
                    f"/api/chats/{chat_ov_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(ov_spec)}"},
                )
                ov1_res = next(
                    (
                        p
                        for n, p in events_ov1
                        if n == "tool_call_result"
                        and isinstance(p, dict)
                        and p.get("id") == "call_rw_0_0"
                    ),
                    {},
                )
                ov1_out = str(ov1_res.get("result") or "")
                ov1_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_ov1:]
                    if r["body"].get("stream") is True
                ]
                ov1_final_msgs = ov1_reqs[-1]["body"].get("messages", []) if ov1_reqs else []
                ov1_urls, _ = _inspect_inline_media(ov1_final_msgs)
                logger.check(
                    "View_Media rejects single >18 MiB raw file with compress/frames hint and attaches nothing",
                    st_ov1 == 200
                    and err_ov1 is None
                    and ov1_res.get("is_error") is True
                    and ov1_res.get("image") is None
                    and "18 MiB" in ov1_out
                    and ("compress" in ov1_out.lower() or "frame" in ov1_out.lower())
                    and len(ov1_urls) == 0,
                    f"st={st_ov1} is_err={ov1_res.get('is_error')} has_img={ov1_res.get('image') is not None} urls={len(ov1_urls)} out={ov1_out[:120]!r}",
                )

                # (2) Even if an oversized (>24 MiB base64) attachment already exists in chat history
                # (e.g. legacy View_Media or user upload), strict 24 MiB cap must omit it (no single-file floor bypass).
                oversized_b64 = base64.b64encode(oversized_bytes).decode("ascii")
                req_idx_ov2 = len(mock_state.snapshot_chats())
                st_ov2, events_ov2, err_ov2 = http_sse(
                    base_url,
                    f"/api/chats/{chat_ov_id}/send",
                    {
                        "content": "Check this oversized attachment",
                        "images": [
                            {
                                "filename": "legacy_oversized.wav",
                                "mime_type": "audio/wav",
                                "data_base64": oversized_b64,
                            }
                        ],
                    },
                )
                ov2_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_ov2:]
                    if r["body"].get("stream") is True
                ]
                ov2_msgs = ov2_reqs[0]["body"].get("messages", []) if ov2_reqs else []
                ov2_urls, ov2_text = _inspect_inline_media(ov2_msgs)
                ov2_total_bytes = sum(len(u) for u in ov2_urls)

                req_idx_ov3 = len(mock_state.snapshot_chats())
                st_ov3, events_ov3, err_ov3 = http_sse(
                    base_url,
                    f"/api/chats/{chat_ov_id}/send",
                    {"content": "Follow-up after legacy oversized attachment"},
                )
                ov3_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_ov3:]
                    if r["body"].get("stream") is True
                ]
                ov3_msgs = ov3_reqs[0]["body"].get("messages", []) if ov3_reqs else []
                ov3_urls, ov3_text = _inspect_inline_media(ov3_msgs)
                ov3_total_bytes = sum(len(u) for u in ov3_urls)
                logger.check(
                    "Strict 24 MiB base64 cap omits single oversized attachment on Turn 1 and Turn 2 with path hint",
                    st_ov2 == 200
                    and err_ov2 is None
                    and any(n == "done" for n, _ in events_ov2)
                    and len(ov2_urls) == 0
                    and ov2_total_bytes <= max_media_b64_bytes
                    and "exceeds" in ov2_text.lower()
                    and st_ov3 == 200
                    and err_ov3 is None
                    and any(n == "done" for n, _ in events_ov3)
                    and len(ov3_urls) == 0
                    and ov3_total_bytes <= max_media_b64_bytes
                    and "exceeds" in ov3_text.lower(),
                    f"t1_urls={len(ov2_urls)} t1_b64={ov2_total_bytes} t2_urls={len(ov3_urls)} t2_b64={ov3_total_bytes}",
                )
                http_json(base_url, "DELETE", f"/api/chats/{chat_ov_id}")

            # =====================================================================
            # Section F: Ask_Choice Interactive Lifecycle
            # =====================================================================
            logger.info("\n=== Section F: Ask_Choice Interactive Lifecycle ===")
            choice_script = {
                "steps": [
                    [
                        {
                            "name": "Ask_Choice",
                            "args": {
                                "question": "Which storage engine?",
                                "options": [
                                    {"label": "SQLite WAL", "description": "Zero config"},
                                    {"label": "Postgres", "description": "Client-server"},
                                    {"label": "DuckDB", "description": "OLAP"},
                                ],
                            },
                        }
                    ]
                ],
                "reply": "Choice confirmed.",
            }

            # Subcase 1: Click option via POST /api/chats/:id/choice
            _, chat_f1 = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
            )
            chat_f1_id = chat_f1["id"]
            f1_started = threading.Event()
            f1_holder: dict = {}

            def on_f1_event(ev_name: str, payload: dict | str) -> None:
                if (
                    ev_name == "tool_call_start"
                    and isinstance(payload, dict)
                    and payload.get("name") == "Ask_Choice"
                ):
                    f1_holder["call_id"] = payload.get("id", "")
                    f1_started.set()

            def run_f1() -> None:
                f1_holder["sse"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_f1_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(choice_script)}"},
                    timeout=15.0,
                    on_event=on_f1_event,
                )

            t_f1 = threading.Thread(target=run_f1, daemon=True)
            t_f1.start()
            f1_got_start = f1_started.wait(timeout=10.0)
            f1_call_id = f1_holder.get("call_id", "")
            choice_code = 0
            choice_body: dict | list | None = None
            for _ in range(20):
                choice_code, choice_body = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_f1_id}/choice",
                    {"tool_call_id": f1_call_id, "selection": "SQLite WAL"},
                )
                if choice_code != 409:
                    break
                time.sleep(0.025)
            t_f1.join(timeout=10.0)
            st_f1, events_f1, err_f1 = f1_holder.get("sse", (0, [], "missing"))
            f1_res = next(
                (p for n, p in events_f1 if n == "tool_call_result" and isinstance(p, dict)),
                {},
            )
            logger.check(
                "Ask_Choice Subcase 1: option click resolves tool and completes turn",
                f1_got_start
                and choice_code == 200
                and isinstance(choice_body, dict)
                and choice_body.get("selection") == "SQLite WAL"
                and st_f1 == 200
                and err_f1 is None
                and f1_res.get("is_error") is False
                and "Selected: SQLite WAL" in str(f1_res.get("result", ""))
                and any(n == "done" for n, _ in events_f1),
                f"start={f1_got_start} choice={choice_code} st={st_f1} res={f1_res}",
            )

            # Subcase 2: Smart Steer while waiting
            _, chat_f2 = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
            )
            chat_f2_id = chat_f2["id"]
            f2_started = threading.Event()
            f2_holder: dict = {}

            def on_f2_event(ev_name: str, payload: dict | str) -> None:
                if (
                    ev_name == "tool_call_start"
                    and isinstance(payload, dict)
                    and payload.get("name") == "Ask_Choice"
                ):
                    f2_holder["call_id"] = payload.get("id", "")
                    f2_started.set()

            def run_f2() -> None:
                f2_holder["sse"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_f2_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(choice_script)}"},
                    timeout=15.0,
                    on_event=on_f2_event,
                )

            t_f2 = threading.Thread(target=run_f2, daemon=True)
            t_f2.start()
            f2_got_start = f2_started.wait(timeout=10.0)
            time.sleep(0.06)
            st_f2_steer, events_f2_steer, err_f2_steer = http_sse(
                base_url,
                f"/api/chats/{chat_f2_id}/send",
                {"content": "Steered instead of clicking option"},
                timeout=15.0,
            )
            t_f2.join(timeout=10.0)
            st_f2, events_f2, err_f2 = f2_holder.get("sse", (0, [], "missing"))
            f2_res = next(
                (p for n, p in events_f2 if n == "tool_call_result" and isinstance(p, dict)),
                {},
            )
            f2_late_code, _ = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat_f2_id}/choice",
                {"tool_call_id": f2_holder.get("call_id", ""), "selection": "Postgres"},
            )
            logger.check(
                "Ask_Choice Subcase 2: Smart Steer unblocks Ask_Choice cleanly and completes steered turn",
                f2_got_start
                and st_f2 == 200
                and err_f2 is None
                and "custom message" in str(f2_res.get("result", "")).lower()
                and st_f2_steer == 200
                and err_f2_steer is None
                and any(n == "done" for n, _ in events_f2_steer)
                and f2_late_code == 409,
                f"start={f2_got_start} steer_st={st_f2_steer} res={f2_res} late={f2_late_code}",
            )

            # Subcase 3: Stop while waiting
            _, chat_f3 = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
            )
            chat_f3_id = chat_f3["id"]
            f3_started = threading.Event()
            f3_holder: dict = {}

            def on_f3_event(ev_name: str, payload: dict | str) -> None:
                if (
                    ev_name == "tool_call_start"
                    and isinstance(payload, dict)
                    and payload.get("name") == "Ask_Choice"
                ):
                    f3_holder["call_id"] = payload.get("id", "")
                    f3_started.set()

            def run_f3() -> None:
                f3_holder["sse"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_f3_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(choice_script)}"},
                    timeout=15.0,
                    on_event=on_f3_event,
                )

            t_f3 = threading.Thread(target=run_f3, daemon=True)
            t_f3.start()
            f3_got_start = f3_started.wait(timeout=10.0)
            time.sleep(0.06)
            t_stop0 = time.monotonic()
            f3_stop_code, f3_stop_body = http_json(
                base_url, "POST", f"/api/chats/{chat_f3_id}/stop"
            )
            t_f3.join(timeout=5.0)
            f3_stop_elapsed = time.monotonic() - t_stop0
            f3_after_code, _ = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat_f3_id}/choice",
                {"tool_call_id": f3_holder.get("call_id", ""), "selection": "DuckDB"},
            )
            logger.check(
                "Ask_Choice Subcase 3: Stop cancels pending choice in <2s and subsequent choice returns 409",
                f3_got_start
                and f3_stop_code == 200
                and isinstance(f3_stop_body, dict)
                and f3_stop_body.get("stopped") is True
                and not t_f3.is_alive()
                and f3_stop_elapsed < 2.0
                and f3_after_code == 409,
                f"start={f3_got_start} stop={f3_stop_code} elapsed={f3_stop_elapsed:.2f}s after={f3_after_code}",
            )

            # =====================================================================
            # Section G: Native MCP Client (stdio .bat + http alias + Per-Chat Manage_Mcp + Multi-Image + Subagent MCP)
            # =====================================================================
            logger.info("\n=== Section G: Native MCP Client (Per-Chat, Sanitizer, .bat, Multi-Image, Subagent) ===")

            tiny_png_b64_g = (
                "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg=="
            )

            class MockMcpHttpHandler(http.server.BaseHTTPRequestHandler):
                init_count = 0

                def log_message(self, format: str, *args) -> None:
                    return

                def do_POST(self) -> None:
                    length = int(self.headers.get("Content-Length", "0"))
                    raw = self.rfile.read(length) if length > 0 else b"{}"
                    req = json.loads(raw.decode("utf-8"))
                    method = req.get("method", "")
                    req_id = req.get("id")
                    if req_id is None:
                        self.send_response(202)
                        self.send_header("mcp-session-id", "mock-http-sess-1")
                        self.end_headers()
                        return
                    if method == "initialize":
                        MockMcpHttpHandler.init_count += 1
                        result = {
                            "protocolVersion": "2024-11-05",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "mock-http-mcp", "version": "1.0"},
                        }
                    elif method == "tools/list":
                        result = {
                            "tools": [
                                {
                                    "name": "http_echo",
                                    "description": "Echo via mock HTTP MCP",
                                    "inputSchema": {
                                        "$schema": "https://json-schema.org/draft/2020-12/schema",
                                        "title": "EchoArgs",
                                        "type": "object",
                                        "additionalProperties": False,
                                        "properties": {
                                            "msg": {
                                                "type": ["string", "null"],
                                                "title": "Message",
                                                "default": "",
                                            }
                                        },
                                        "required": ["msg", "ghost_missing_prop"],
                                    },
                                },
                                {
                                    "name": "multi_image_probe",
                                    "description": "Return two images and structuredContent",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {"label": {"type": "string"}},
                                    },
                                },
                            ]
                        }
                    elif method == "tools/call":
                        params = req.get("params") or {}
                        tool_name = params.get("name", "")
                        args_obj = params.get("arguments") or {}
                        sess_hdr = self.headers.get("mcp-session-id", "")
                        if tool_name == "multi_image_probe":
                            result = {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": f"multi_img_ok:{args_obj.get('label', '')}",
                                    },
                                    {
                                        "type": "image",
                                        "mimeType": "image/png",
                                        "data": tiny_png_b64_g,
                                    },
                                    {
                                        "type": "image",
                                        "mimeType": "image/png",
                                        "data": tiny_png_b64_g,
                                    },
                                ],
                                "structuredContent": {
                                    "frame_count": 2,
                                    "tag": "multi",
                                },
                                "isError": False,
                            }
                        else:
                            result = {
                                "content": [
                                    {
                                        "type": "text",
                                        "text": f"http_mcp_ok:{args_obj.get('msg', '')}:sess={sess_hdr}",
                                    }
                                ],
                                "isError": False,
                            }
                    else:
                        result = {}
                    body_bytes = json.dumps({"jsonrpc": "2.0", "id": req_id, "result": result}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("mcp-session-id", "mock-http-sess-1")
                    self.send_header("Content-Length", str(len(body_bytes)))
                    self.end_headers()
                    self.wfile.write(body_bytes)

            mcp_http_port = pick_free_port()
            mcp_http_server = http.server.ThreadingHTTPServer(
                ("127.0.0.1", mcp_http_port), MockMcpHttpHandler
            )
            mcp_http_thread = threading.Thread(target=mcp_http_server.serve_forever, daemon=True)
            mcp_http_thread.start()

            http_srv_id = ""
            stdio_srv_id = ""
            with temp_dir_force(prefix="harness_sec_g_") as raw_sec_g_dir:
                sec_g_dir = os.path.realpath(raw_sec_g_dir)
                stdio_script = os.path.join(sec_g_dir, "mock_stdio_mcp.py")
                with open(stdio_script, "w", encoding="utf-8") as f:
                    f.write(
                        "import json, os, sys\n"
                        "init_count = 0\n"
                        "for line in sys.stdin:\n"
                        "    line = line.strip()\n"
                        "    if not line:\n"
                        "        continue\n"
                        "    req = json.loads(line)\n"
                        "    if 'id' not in req:\n"
                        "        continue\n"
                        "    m = req.get('method', '')\n"
                        "    if m == 'initialize':\n"
                        "        init_count += 1\n"
                        "        res = {'protocolVersion': '2024-11-05', 'capabilities': {'tools': {}}, 'serverInfo': {'name': 'mock-stdio-mcp', 'version': '1.0'}}\n"
                        "    elif m == 'tools/list':\n"
                        "        res = {'tools': [{'name': 'stdio_probe', 'description': 'Probe PID & init count', 'inputSchema': {'type': 'object', 'properties': {'tag': {'type': 'string'}}}}]}\n"
                        "    elif m == 'tools/call':\n"
                        "        tag = ((req.get('params') or {}).get('arguments') or {}).get('tag', '')\n"
                        "        res = {'content': [{'type': 'text', 'text': json.dumps({'pid': os.getpid(), 'init_count': init_count, 'tag': tag})}], 'isError': False}\n"
                        "    else:\n"
                        "        res = {}\n"
                        "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': req['id'], 'result': res}) + '\\n')\n"
                        "    sys.stdout.flush()\n"
                    )
                stdio_bat = os.path.join(sec_g_dir, "run_mock_stdio.bat")
                with open(stdio_bat, "w", encoding="utf-8", newline="\r\n") as f:
                    f.write(f'@echo off\n"{sys.executable}" "{stdio_script}" %*\n')

                try:
                    c_http_code, c_http_dto = http_json(
                        base_url,
                        "POST",
                        "/api/mcp-servers",
                        {
                            "name": "mock_http",
                            "transport": "streamable-http",
                            "url": f"http://127.0.0.1:{mcp_http_port}/mcp",
                        },
                    )
                    http_srv_id = c_http_dto.get("id", "") if isinstance(c_http_dto, dict) else ""
                    http_tool_names = [
                        t.get("qualified_name")
                        for t in (c_http_dto.get("tools") or [])
                        if isinstance(c_http_dto, dict)
                    ]

                    c_stdio_code, c_stdio_dto = http_json(
                        base_url,
                        "POST",
                        "/api/mcp-servers",
                        {
                            "name": "mock_stdio",
                            "transport": "stdio",
                            "command": stdio_bat if os.name == "nt" else sys.executable,
                            "args": [] if os.name == "nt" else [stdio_script],
                        },
                    )
                    stdio_srv_id = c_stdio_dto.get("id", "") if isinstance(c_stdio_dto, dict) else ""
                    stdio_tool_names = [
                        t.get("qualified_name")
                        for t in (c_stdio_dto.get("tools") or [])
                        if isinstance(c_stdio_dto, dict)
                    ]

                    logger.check(
                        "MCP HTTP (streamable-http alias) and stdio (.bat wrapper) servers connect and discover tools",
                        c_http_code == 200
                        and isinstance(c_http_dto, dict)
                        and c_http_dto.get("transport") == "http"
                        and c_http_dto.get("status") == "connected"
                        and "mcp__mock_http__http_echo" in http_tool_names
                        and "mcp__mock_http__multi_image_probe" in http_tool_names
                        and c_stdio_code == 200
                        and isinstance(c_stdio_dto, dict)
                        and c_stdio_dto.get("status") == "connected"
                        and "mcp__mock_stdio__stdio_probe" in stdio_tool_names,
                        f"http=({c_http_code},{c_http_dto.get('transport') if isinstance(c_http_dto, dict) else None},{c_http_dto.get('status') if isinstance(c_http_dto, dict) else None}) stdio=({c_stdio_code},{c_stdio_dto.get('status') if isinstance(c_stdio_dto, dict) else None})",
                    )

                    _, chat_mcp = http_json(
                        base_url,
                        "POST",
                        "/api/chats",
                        {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                    )
                    chat_mcp_id = chat_mcp["id"]

                    # Turn 1: starts with MCP OFF -> Manage_Mcp(enable) -> calls HTTP/stdio/multi-image in next step -> Manage_Mcp(disable mock_http)
                    mcp_t1_spec = {
                        "steps": [
                            [
                                {
                                    "name": "Manage_Mcp",
                                    "args": {
                                        "action": "enable",
                                        "servers": ["mock_http", "mock_stdio"],
                                    },
                                }
                            ],
                            [
                                {
                                    "name": "mcp__mock_http__http_echo",
                                    "args": {"msg": "hello_http"},
                                },
                                {
                                    "name": "mcp__mock_stdio__stdio_probe",
                                    "args": {"tag": "turn1"},
                                },
                                {
                                    "name": "mcp__mock_http__multi_image_probe",
                                    "args": {"label": "dual"},
                                },
                            ],
                            [
                                {
                                    "name": "Manage_Mcp",
                                    "args": {
                                        "action": "disable",
                                        "servers": ["mock_http"],
                                    },
                                }
                            ],
                        ],
                        "reply": "MCP Turn 1 complete.",
                    }
                    req_idx_g1 = len(mock_state.snapshot_chats())
                    st_g1, events_g1, err_g1 = http_sse(
                        base_url,
                        f"/api/chats/{chat_mcp_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(mcp_t1_spec)}"},
                    )
                    g1_results = [
                        p for n, p in events_g1 if n == "tool_call_result" and isinstance(p, dict)
                    ]
                    g1_enable_res = next(
                        (p for p in g1_results if p.get("id") == "call_rw_0_0"), {}
                    )
                    g1_http_res = next(
                        (p for p in g1_results if p.get("id") == "call_rw_1_0"), {}
                    )
                    g1_stdio_res = next(
                        (p for p in g1_results if p.get("id") == "call_rw_1_1"), {}
                    )
                    g1_multi_res = next(
                        (p for p in g1_results if p.get("id") == "call_rw_1_2"), {}
                    )
                    g1_disable_res = next(
                        (p for p in g1_results if p.get("id") == "call_rw_2_0"), {}
                    )
                    probe1 = {}
                    try:
                        probe1 = json.loads(str(g1_stdio_res.get("result", "{}")))
                    except Exception:
                        probe1 = {}
                    g1_reqs = [
                        r
                        for r in mock_state.snapshot_chats()[req_idx_g1:]
                        if r["body"].get("stream") is True
                    ]

                    def _tool_map(req_obj: dict) -> dict:
                        return {
                            t["function"]["name"]: t["function"]
                            for t in (req_obj.get("body", {}).get("tools") or [])
                            if isinstance(t, dict) and isinstance(t.get("function"), dict)
                        }

                    step0_tools = _tool_map(g1_reqs[0]) if len(g1_reqs) >= 1 else {}
                    step1_tools = _tool_map(g1_reqs[1]) if len(g1_reqs) >= 2 else {}
                    step3_tools = _tool_map(g1_reqs[3]) if len(g1_reqs) >= 4 else {}

                    echo_params = (
                        step1_tools.get("mcp__mock_http__http_echo", {}).get("parameters") or {}
                    )
                    echo_msg_prop = (echo_params.get("properties") or {}).get("msg") or {}
                    schema_sanitized_ok = (
                        "$schema" not in echo_params
                        and "additionalProperties" not in echo_params
                        and "title" not in echo_params
                        and echo_params.get("required") == ["msg"]
                        and echo_msg_prop.get("type") == "string"
                        and "default" not in echo_msg_prop
                        and "title" not in echo_msg_prop
                    )

                    logger.check(
                        "MCP default OFF on new chat + Manage_Mcp hot-enable/disable within same turn + schema sanitizer",
                        st_g1 == 200
                        and err_g1 is None
                        and any(n == "done" for n, _ in events_g1)
                        and chat_mcp.get("enabled_mcp_servers") == []
                        and "Manage_Mcp" in step0_tools
                        and not any(k.startswith("mcp__") for k in step0_tools)
                        and g1_enable_res.get("is_error") is False
                        and "mcp__mock_http__http_echo" in step1_tools
                        and "mcp__mock_http__multi_image_probe" in step1_tools
                        and "mcp__mock_stdio__stdio_probe" in step1_tools
                        and schema_sanitized_ok
                        and g1_disable_res.get("is_error") is False
                        and "mcp__mock_http__http_echo" not in step3_tools
                        and "mcp__mock_stdio__stdio_probe" in step3_tools,
                        f"reqs={len(g1_reqs)} s0_mcp={[k for k in step0_tools if k.startswith('mcp__')]} s1_mcp={[k for k in step1_tools if k.startswith('mcp__')]} s3_mcp={[k for k in step3_tools if k.startswith('mcp__')]} echo_params={echo_params}",
                    )

                    step2_msgs = g1_reqs[2]["body"].get("messages", []) if len(g1_reqs) >= 3 else []
                    step2_tool_texts = [
                        str(m.get("content", "")) for m in step2_msgs if m.get("role") == "tool"
                    ]
                    step2_img_count = 0
                    for m in step2_msgs:
                        c = m.get("content")
                        if isinstance(c, list):
                            step2_img_count += sum(
                                1 for p in c if isinstance(p, dict) and p.get("type") == "image_url"
                            )
                    _, chat_mcp_detail = http_json(base_url, "GET", f"/api/chats/{chat_mcp_id}")
                    persisted_multi_block = {}
                    for msg_dto in (chat_mcp_detail.get("messages") or []) if isinstance(chat_mcp_detail, dict) else []:
                        for blk in msg_dto.get("blocks") or []:
                            if isinstance(blk, dict) and blk.get("id") == "call_rw_1_2":
                                persisted_multi_block = blk

                    logger.check(
                        "MCP Turn 1 runs HTTP/stdio/multi-image tools, parses structuredContent, and forwards all images",
                        g1_http_res.get("is_error") is False
                        and "http_mcp_ok:hello_http:sess=mock-http-sess-1" in str(g1_http_res.get("result", ""))
                        and g1_stdio_res.get("is_error") is False
                        and probe1.get("init_count") == 1
                        and probe1.get("tag") == "turn1"
                        and probe1.get("pid", 0) > 0
                        and g1_multi_res.get("is_error") is False
                        and '"frame_count":2' in str(g1_multi_res.get("result", ""))
                        and isinstance(g1_multi_res.get("images"), list)
                        and len(g1_multi_res.get("images") or []) == 2
                        and isinstance(persisted_multi_block.get("images"), list)
                        and len(persisted_multi_block.get("images") or []) == 2
                        and step2_img_count == 2
                        and any("http_mcp_ok:hello_http" in t for t in step2_tool_texts)
                        and any('"tag": "turn1"' in t for t in step2_tool_texts)
                        and any('"frame_count":2' in t for t in step2_tool_texts),
                        f"http={g1_http_res} probe1={probe1} multi_imgs={len(g1_multi_res.get('images') or [])} persisted_imgs={len(persisted_multi_block.get('images') or [])} llm_imgs={step2_img_count}",
                    )

                    # Turn 2: call stdio MCP tool again -> same PID & init_count == 1 (warm reuse; mock_stdio still enabled)
                    mcp_t2_spec = {
                        "steps": [
                            [
                                {
                                    "name": "mcp__mock_stdio__stdio_probe",
                                    "args": {"tag": "turn2"},
                                }
                            ]
                        ],
                        "reply": "MCP Turn 2 complete.",
                    }
                    st_g2, events_g2, err_g2 = http_sse(
                        base_url,
                        f"/api/chats/{chat_mcp_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(mcp_t2_spec)}"},
                    )
                    g2_stdio_res = next(
                        (p for n, p in events_g2 if n == "tool_call_result" and isinstance(p, dict)),
                        {},
                    )
                    probe2 = {}
                    try:
                        probe2 = json.loads(str(g2_stdio_res.get("result", "{}")))
                    except Exception:
                        probe2 = {}
                    logger.check(
                        "MCP Turn 2 reuses warm stdio child session (identical PID and initialize_count == 1)",
                        st_g2 == 200
                        and err_g2 is None
                        and any(n == "done" for n, _ in events_g2)
                        and probe2.get("pid") == probe1.get("pid")
                        and probe2.get("init_count") == 1
                        and probe2.get("tag") == "turn2",
                        f"st={st_g2} probe1={probe1} probe2={probe2}",
                    )

                    # Turn 3 (separate clean parent chat): Spawn_Subagent(mcp_servers=["mock_http"]) enables MCP ONLY on subagent
                    _, chat_sub_mcp_parent = http_json(
                        base_url,
                        "POST",
                        "/api/chats",
                        {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning_level": "off"},
                    )
                    parent_mcp_id = chat_sub_mcp_parent["id"]
                    sub_mcp_inner = {
                        "steps": [
                            [
                                {
                                    "name": "mcp__mock_http__http_echo",
                                    "args": {"msg": "from_subagent"},
                                }
                            ]
                        ],
                        "reply": "SUB_MCP_OK",
                    }
                    parent_mcp_spec = {
                        "steps": [
                            [
                                {
                                    "name": "Spawn_Subagent",
                                    "args": {
                                        "name": "mcp-worker",
                                        "mcp_servers": ["mock_http"],
                                        "wait": True,
                                        "delete": True,
                                        "task": f"[CASE:RW_SCRIPT]{json.dumps(sub_mcp_inner)}",
                                    },
                                }
                            ]
                        ],
                        "reply": "Parent MCP isolation verified.",
                    }
                    req_idx_g3 = len(mock_state.snapshot_chats())
                    st_g3, events_g3, err_g3 = http_sse(
                        base_url,
                        f"/api/chats/{parent_mcp_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(parent_mcp_spec)}"},
                    )
                    g3_results = [
                        p for n, p in events_g3 if n == "tool_call_result" and isinstance(p, dict)
                    ]
                    g3_spawn_res = next(
                        (p for p in g3_results if p.get("id") == "call_rw_0_0"), {}
                    )
                    g3_reqs = [
                        r
                        for r in mock_state.snapshot_chats()[req_idx_g3:]
                        if r["body"].get("stream") is True
                    ]
                    # Identify subagent vs parent LLM requests by X-Session-Id header
                    parent_g3_reqs = [
                        r
                        for r in g3_reqs
                        if r.get("headers", {}).get("x-session-id") == parent_mcp_id
                    ]
                    sub_g3_reqs = [
                        r
                        for r in g3_reqs
                        if r.get("headers", {}).get("x-session-id") != parent_mcp_id
                    ]
                    parent_saw_any_mcp = any(
                        any(k.startswith("mcp__") for k in _tool_map(r)) for r in parent_g3_reqs
                    )
                    sub_saw_http_echo = any(
                        "mcp__mock_http__http_echo" in _tool_map(r) for r in sub_g3_reqs
                    )
                    sub_got_http_output = any(
                        any(
                            "http_mcp_ok:from_subagent" in str(m.get("content", ""))
                            for m in (r.get("body", {}).get("messages") or [])
                            if m.get("role") == "tool"
                        )
                        for r in sub_g3_reqs
                    )
                    _, parent_after = http_json(base_url, "GET", f"/api/chats/{parent_mcp_id}")
                    parent_enabled_after = (
                        parent_after.get("chat", {}).get("enabled_mcp_servers")
                        if isinstance(parent_after, dict)
                        else None
                    )
                    logger.check(
                        "Spawn_Subagent(mcp_servers=['mock_http']) gives subagent MCP access while keeping parent MCP OFF",
                        st_g3 == 200
                        and err_g3 is None
                        and any(n == "done" for n, _ in events_g3)
                        and g3_spawn_res.get("is_error") is False
                        and "SUB_MCP_OK" in str(g3_spawn_res.get("result", ""))
                        and len(parent_g3_reqs) >= 2
                        and not parent_saw_any_mcp
                        and sub_saw_http_echo
                        and sub_got_http_output
                        and parent_enabled_after == [],
                        f"st={st_g3} parent_reqs={len(parent_g3_reqs)} sub_reqs={len(sub_g3_reqs)} parent_mcp={parent_saw_any_mcp} sub_echo={sub_saw_http_echo} sub_out={sub_got_http_output} enabled_after={parent_enabled_after} spawn_res={g3_spawn_res}",
                    )

                    # DELETE stdio server -> terminates child PID promptly (even through Windows .bat wrapper)
                    del_stdio_code, _ = http_json(
                        base_url, "DELETE", f"/api/mcp-servers/{stdio_srv_id}"
                    )
                    stdio_srv_id = ""
                    stdio_pid = int(probe1.get("pid") or 0)
                    stdio_dead = wait_pid_dead(stdio_pid, timeout=3.0) if stdio_pid > 0 else False
                    logger.check(
                        "DELETE /api/mcp-servers/:id terminates stdio child process promptly",
                        del_stdio_code == 200 and stdio_dead,
                        f"del={del_stdio_code} pid={stdio_pid} dead={stdio_dead}",
                    )
                finally:
                    if stdio_srv_id:
                        http_json(base_url, "DELETE", f"/api/mcp-servers/{stdio_srv_id}")
                    if http_srv_id:
                        http_json(base_url, "DELETE", f"/api/mcp-servers/{http_srv_id}")
                    mcp_http_server.shutdown()
                    mcp_http_server.server_close()

            # =====================================================================
            # Section H: Side Chat (/btw), Delete_Subagent, delete=true & Cross-Chat Network
            # =====================================================================
            logger.info("\n=== Section H: Side Chat (/btw), Delete_Subagent & Global Agent Network ===")
            _, main_h = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "medium"},
            )
            main_h_id = main_h["id"]
            _, peer_h = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            peer_h_id = peer_h["id"]

            http_sse(
                base_url,
                f"/api/chats/{main_h_id}/send",
                {"content": "Main turn before fork ALPHA_991"},
            )
            http_sse(
                base_url,
                f"/api/chats/{peer_h_id}/send",
                {"content": "Peer architecture note DELTA_555"},
            )

            # 1. Create /btw Side Chat -> frozen snapshot + excluded from root sidebar list + included in side_chats
            sc_code, btw_chat = http_json(
                base_url, "POST", f"/api/chats/{main_h_id}/side-chats", {}
            )
            btw_id = btw_chat.get("id", "")
            _, root_list_h = http_json(base_url, "GET", "/api/chats")
            _, swarm_h0 = http_json(base_url, "GET", f"/api/chats/{main_h_id}/subagents")
            logger.check(
                "POST /api/chats/:id/side-chats creates @btw-1 side chat excluded from main sidebar and subagents list",
                sc_code == 201
                and btw_chat.get("is_side_chat") is True
                and btw_chat.get("agent_name") == "btw-1"
                and all(c["id"] != btw_id for c in root_list_h)
                and all(s["id"] != btw_id for s in swarm_h0.get("subagents", []))
                and any(s["id"] == btw_id for s in swarm_h0.get("side_chats", [])),
                f"sc_code={sc_code} btw={btw_chat} swarm={swarm_h0}",
            )

            # Advance main_h AFTER fork -> btw_1 must NOT receive GAMMA_777 in its frozen snapshot
            http_sse(
                base_url,
                f"/api/chats/{main_h_id}/send",
                {"content": "Main turn after fork GAMMA_777"},
            )

            req_idx_btw = len(mock_state.snapshot_chats())
            st_btw, ev_btw, err_btw = http_sse(
                base_url,
                f"/api/chats/{btw_id}/send",
                {"content": "Side question inside /btw tab"},
            )
            btw_stream_reqs = [
                r
                for r in mock_state.snapshot_chats()[req_idx_btw:]
                if r["body"].get("stream") is True
            ]
            btw_msgs_sent = btw_stream_reqs[0]["body"].get("messages", []) if btw_stream_reqs else []
            btw_tools_sent = btw_stream_reqs[0]["body"].get("tools", []) if btw_stream_reqs else []
            btw_joined_prompt = json.dumps(btw_msgs_sent, ensure_ascii=False)
            _, btw_title_res = http_json(base_url, "GET", f"/api/chats/{btw_id}/title/wait")
            _, btw_detail = http_json(base_url, "GET", f"/api/chats/{btw_id}")

            logger.check(
                "/btw side chat sees frozen @main snapshot (ALPHA_991 without GAMMA_777), clean UI messages, auto-title, and full 18 tools",
                st_btw == 200
                and err_btw is None
                and "ALPHA_991" in btw_joined_prompt
                and "GAMMA_777" not in btw_joined_prompt
                and len(btw_tools_sent) >= 18
                and len(btw_detail.get("messages", [])) == 2
                and bool(str(btw_title_res.get("title", "")).strip()),
                f"msgs_ui={len(btw_detail.get('messages', []))} title={btw_title_res} tools={len(btw_tools_sent)}",
            )

            # Rewind main_h back to seq 1 -> btw_1 and its messages must remain completely untouched
            rw_h_code, _ = http_json(
                base_url, "POST", f"/api/chats/{main_h_id}/rewind", {"message_seq": 1}
            )
            btw_after_rw_code, btw_after_rw = http_json(base_url, "GET", f"/api/chats/{btw_id}")
            logger.check(
                "Rewinding @main chat leaves /btw side chat and its history untouched",
                rw_h_code == 200
                and btw_after_rw_code == 200
                and len(btw_after_rw.get("messages", [])) == 2,
                f"rw={rw_h_code} btw_code={btw_after_rw_code} msgs={len(btw_after_rw.get('messages', []))}",
            )

            # 2. Spawn_Subagent(delete=True) auto-deletes one-shot workers in both sync (wait=True) and async (wait=False) modes
            oneshot_inner = {"steps": [], "reply": "ONESHOT_REPORT_OK"}
            oneshot_sync_spec = {
                "steps": [
                    [
                        {
                            "name": "Spawn_Subagent",
                            "args": {
                                "name": "oneshot-sync",
                                "task": "[CASE:RW_SCRIPT] " + json.dumps(oneshot_inner),
                                "wait": True,
                                "delete": True,
                            },
                        }
                    ]
                ],
                "reply": "Sync oneshot verified.",
            }
            st_os1, ev_os1, _ = http_sse(
                base_url,
                f"/api/chats/{main_h_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(oneshot_sync_spec)},
            )
            os1_tool_results = [p for n, p in ev_os1 if n == "tool_call_result"]
            _, swarm_after_os1 = http_json(base_url, "GET", f"/api/chats/{main_h_id}/subagents")
            logger.check(
                "Spawn_Subagent(wait=true, delete=true) delivers report to parent and auto-deletes worker from DB",
                st_os1 == 200
                and any("ONESHOT_REPORT_OK" in str(r.get("result", "")) for r in os1_tool_results)
                and len(swarm_after_os1.get("subagents", [])) == 0,
                f"results={os1_tool_results} remaining_subs={swarm_after_os1.get('subagents')}",
            )

            oneshot_async_inner = {"steps": [], "reply": "ASYNC_ONESHOT_REPORT_77"}
            oneshot_async_spec = {
                "steps": [
                    [
                        {
                            "name": "Spawn_Subagent",
                            "args": {
                                "name": "oneshot-async",
                                "task": "[CASE:RW_SCRIPT] " + json.dumps(oneshot_async_inner),
                                "wait": False,
                                "delete": True,
                            },
                        }
                    ]
                ],
                "reply": "Launched async oneshot.",
            }
            http_sse(
                base_url,
                f"/api/chats/{main_h_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(oneshot_async_spec)},
            )
            async_deleted_ok = False
            async_wakeup_ok = False
            deadline_os2 = time.time() + 8.0
            while time.time() < deadline_os2:
                _, sw_check = http_json(base_url, "GET", f"/api/chats/{main_h_id}/subagents")
                _, mh_detail = http_json(base_url, "GET", f"/api/chats/{main_h_id}")
                mh_texts = " ".join(m.get("content", "") for m in mh_detail.get("messages", []))
                if (
                    len(sw_check.get("subagents", [])) == 0
                    and "ASYNC_ONESHOT_REPORT_77" in mh_texts
                    and mh_detail.get("chat", {}).get("status") == "idle"
                ):
                    async_deleted_ok = True
                    async_wakeup_ok = True
                    break
                time.sleep(0.08)
            logger.check(
                "Spawn_Subagent(wait=false, delete=true) wakes parent with report and auto-deletes worker from DB",
                async_deleted_ok and async_wakeup_ok,
                f"deleted={async_deleted_ok} wakeup={async_wakeup_ok}",
            )

            # 2b. Spawn_Subagent(no_tools=True, attach_files, attach_commands) omits tools schema, uses compact prompt, and attaches slices + command output natively
            with temp_dir_force(prefix="harness_att_") as raw_att_dir:
                att_dir = os.path.realpath(raw_att_dir)
                att_log = os.path.join(att_dir, "sample.log")
                with open(att_log, "w", encoding="utf-8") as f:
                    f.write("L1_IGNORED\nL2_SLICE_A\nL3_SLICE_B\nL4_MID\nL5_TAIL_A\nL6_TAIL_B\n")
                att_inner = {"steps": [], "reply": "NO_TOOLS_ATTACH_OK_99"}
                att_spec = {
                    "steps": [
                        [
                            {
                                "name": "Spawn_Subagent",
                                "args": {
                                    "name": "fast-web-worker",
                                    "task": "[CASE:RW_SCRIPT] " + json.dumps(att_inner),
                                    "no_tools": True,
                                    "attach_files": [
                                        {"path": att_log, "start_line": 2, "end_line": 3},
                                        {"path": att_log, "tail_lines": 2},
                                    ],
                                    "attach_commands": [
                                        {"command": "Write-Output 'ATTACH_CMD_OK_42'"},
                                    ],
                                    "wait": True,
                                    "delete": True,
                                },
                            }
                        ]
                    ],
                    "reply": "Attached worker verified.",
                }
                req_idx_att = len(mock_state.snapshot_chats())
                st_att, ev_att, err_att = http_sse(
                    base_url,
                    f"/api/chats/{main_h_id}/send",
                    {"content": "[CASE:RW_SCRIPT] " + json.dumps(att_spec)},
                )
                att_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_att:]
                    if r["body"].get("stream") is True
                ]
                sub_att_reqs = [
                    r
                    for r in att_reqs
                    if "fast single-turn analysis worker running without tools"
                    in json.dumps(r["body"].get("messages", []), ensure_ascii=False)
                ]
                sub_att_body = sub_att_reqs[0]["body"] if sub_att_reqs else {}
                sub_att_msgs = sub_att_body.get("messages", [])
                sub_att_sys = next((str(m.get("content", "")) for m in sub_att_msgs if m.get("role") == "system"), "")
                sub_att_user = "\n".join(str(m.get("content", "")) for m in sub_att_msgs if m.get("role") == "user")
                att_tool_results = [p for n, p in ev_att if n == "tool_call_result"]
                att_tool_text = "\n".join(str(r.get("result", "")) for r in att_tool_results)
                _, swarm_after_att = http_json(base_url, "GET", f"/api/chats/{main_h_id}/subagents")
                logger.check(
                    "Spawn_Subagent(no_tools=true, attach_files, attach_commands) omits tools schema, uses compact prompt, attaches file slices & cmd output, and auto-deletes",
                    st_att == 200
                    and err_att is None
                    and len(sub_att_reqs) == 1
                    and "tools" not in sub_att_body
                    and "tool_choice" not in sub_att_body
                    and "Tool guidance:" not in sub_att_sys
                    and "<agent_network>" not in sub_att_sys
                    and "<attachments" in sub_att_user
                    and "2: L2_SLICE_A" in sub_att_user
                    and "3: L3_SLICE_B" in sub_att_user
                    and "5: L5_TAIL_A" in sub_att_user
                    and "6: L6_TAIL_B" in sub_att_user
                    and "L1_IGNORED" not in sub_att_user
                    and "ATTACH_CMD_OK_42" in sub_att_user
                    and "NO_TOOLS_ATTACH_OK_99" in att_tool_text
                    and "attachments:" in att_tool_text
                    and "<attached_file" not in att_tool_text
                    and len(swarm_after_att.get("subagents", [])) == 0,
                    f"st={st_att} err={err_att} sub_reqs={len(sub_att_reqs)} has_tools={'tools' in sub_att_body} "
                    f"user_len={len(sub_att_user)} tool_text={att_tool_text[:200]!r} subs={len(swarm_after_att.get('subagents', []))}",
                )

            # 3. Delete_Subagent ownership enforcement & Cross-chat Read_Agent_Chat / List_Agents / Send_Agent_Message by short ID
            peer_sub_spec = {
                "steps": [
                    [
                        {
                            "name": "Spawn_Subagent",
                            "args": {
                                "name": "peer-worker",
                                "task": "[CASE:RW_SCRIPT] " + json.dumps({"steps": [], "reply": "Peer worker ready."}),
                                "wait": True,
                            },
                        }
                    ]
                ],
                "reply": "Peer worker spawned.",
            }
            http_sse(
                base_url,
                f"/api/chats/{peer_h_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(peer_sub_spec)},
            )
            _, peer_swarm = http_json(base_url, "GET", f"/api/chats/{peer_h_id}/subagents")
            peer_worker_id = peer_swarm["subagents"][0]["id"]

            cross_and_del_spec = {
                "steps": [
                    [
                        {
                            "name": "Spawn_Subagent",
                            "args": {
                                "name": "own-worker",
                                "task": "[CASE:RW_SCRIPT] " + json.dumps({"steps": [], "reply": "Own worker done."}),
                                "wait": True,
                            },
                        }
                    ],
                    [
                        {"name": "List_Agents", "args": {}},
                        {"name": "Read_Agent_Chat", "args": {"target": peer_h_id[:8]}},
                        {
                            "name": "Send_Agent_Message",
                            "args": {
                                "to": peer_h_id[:8],
                                "message": "Cross-chat ping OMEGA_333",
                                "wait": True,
                            },
                        },
                        {"name": "Delete_Subagent", "args": {"target": peer_h_id[:8]}},
                        {"name": "Delete_Subagent", "args": {"target": "@btw-1"}},
                        {"name": "Delete_Subagent", "args": {"target": peer_worker_id[:8]}},
                        {"name": "Delete_Subagent", "args": {"target": "@own-worker"}},
                    ],
                ],
                "reply": "Cross-chat and delete checks finished.",
            }
            st_cd, ev_cd, err_cd = http_sse(
                base_url,
                f"/api/chats/{main_h_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(cross_and_del_spec)},
            )
            cd_results = [p for n, p in ev_cd if n == "tool_call_result"]
            # Step 1 has 1 Spawn_Subagent result; Step 2 has 7 results in order (calls 0..6)
            step2_res = cd_results[1:] if len(cd_results) >= 8 else []
            by_idx = {str(r.get("id", "")): r for r in step2_res}
            list_out = str(by_idx.get("call_rw_1_0", {}).get("result", ""))
            read_out = str(by_idx.get("call_rw_1_1", {}).get("result", ""))
            send_res = by_idx.get("call_rw_1_2", {})
            del_main_res = by_idx.get("call_rw_1_3", {})
            del_btw_res = by_idx.get("call_rw_1_4", {})
            del_foreign_res = by_idx.get("call_rw_1_5", {})
            del_own_res = by_idx.get("call_rw_1_6", {})

            _, main_swarm_end = http_json(base_url, "GET", f"/api/chats/{main_h_id}/subagents")
            peer_still_code, _ = http_json(base_url, "GET", f"/api/chats/{peer_h_id}")
            btw_still_code, _ = http_json(base_url, "GET", f"/api/chats/{btw_id}")
            peer_worker_still_code, _ = http_json(base_url, "GET", f"/api/chats/{peer_worker_id}")

            logger.check(
                "Cross-chat List_Agents, Read_Agent_Chat, and Send_Agent_Message work by 8-char short ID",
                st_cd == 200
                and err_cd is None
                and peer_h_id[:8] in list_out
                and "DELTA_555" in read_out
                and send_res.get("is_error") is False
                and "Reply from" in str(send_res.get("result", "")),
                f"list_has_peer={peer_h_id[:8] in list_out} read_has_delta={'DELTA_555' in read_out} send={send_res}",
            )
            logger.check(
                "Delete_Subagent deletes own spawned worker and blocks deleting main chats, /btw side chats, and foreign subagents",
                del_main_res.get("is_error") is True
                and del_btw_res.get("is_error") is True
                and del_foreign_res.get("is_error") is True
                and del_own_res.get("is_error") is False
                and len(main_swarm_end.get("subagents", [])) == 0
                and peer_still_code == 200
                and btw_still_code == 200
                and peer_worker_still_code == 200,
                f"del_main={del_main_res} del_btw={del_btw_res} del_foreign={del_foreign_res} del_own={del_own_res}",
            )

            # 9z. Live SQLite checkpoint & Backend crash recovery mid-turn
            logger.info("\n=== Live SQLite Checkpoint & Crash Recovery ===")

            # Проверка 1: Live turn checkpoints assistant progress to SQLite without duplicating GET /api/chats/:id
            _, chat_ckpt = http_json(base_url, "POST", "/api/chats", {})
            chat_ckpt_id = chat_ckpt["id"]
            ckpt_started = threading.Event()
            ckpt_holder: dict = {}

            def run_ckpt_stream() -> None:
                ckpt_holder["result"] = http_sse(
                    base_url,
                    f"/api/chats/{chat_ckpt_id}/send",
                    {"content": "[CASE:SLOW_STOP] Live SQLite checkpoint"},
                    timeout=15.0,
                    on_event=lambda n, _p: ckpt_started.set() if n in ("thinking", "content") else None,
                )

            ckpt_thread = threading.Thread(target=run_ckpt_stream, daemon=True)
            ckpt_thread.start()
            ckpt_started_ok = ckpt_started.wait(timeout=10.0)

            ckpt_rows: list[tuple] = []
            ckpt_deadline = time.time() + 5.0
            while time.time() < ckpt_deadline:
                with contextlib.closing(sqlite3.connect(test_db)) as db_conn:
                    ckpt_rows = db_conn.execute(
                        "SELECT id, thinking, content, timings_json FROM messages WHERE chat_id = ? AND role = 'assistant'",
                        (chat_ckpt_id,),
                    ).fetchall()
                if ckpt_rows and ((ckpt_rows[0][1] or "") != "" or (ckpt_rows[0][2] or "") != ""):
                    break
                time.sleep(0.05)

            _, detail_live = http_json(base_url, "GET", f"/api/chats/{chat_ckpt_id}")
            live_msgs = [m for m in detail_live.get("messages", []) if m.get("role") == "assistant"]

            stop_ckpt_code, _ = http_json(base_url, "POST", f"/api/chats/{chat_ckpt_id}/stop", {})
            ckpt_thread.join(timeout=10.0)
            _, detail_after_stop = http_json(base_url, "GET", f"/api/chats/{chat_ckpt_id}")
            after_stop_msgs = [m for m in detail_after_stop.get("messages", []) if m.get("role") == "assistant"]

            logger.check(
                "Live turn checkpoints assistant progress to SQLite without duplicating GET /api/chats/:id",
                ckpt_started_ok
                and len(ckpt_rows) == 1
                and ckpt_rows[0][3] is None
                and ((ckpt_rows[0][1] or "") != "" or (ckpt_rows[0][2] or "") != "")
                and detail_live.get("live_turn") is not None
                and len(live_msgs) == 0
                and stop_ckpt_code in (200, 204)
                and not ckpt_thread.is_alive()
                and len(after_stop_msgs) == 1
                and after_stop_msgs[0].get("timings") is not None
                and after_stop_msgs[0].get("stopped") is True,
                f"ckpt_started={ckpt_started_ok} ckpt_rows={len(ckpt_rows)} live_msgs={len(live_msgs)} after_stop={len(after_stop_msgs)}",
            )

            # Проверка 2: Backend hard crash mid-turn preserves assistant progress and recovers cleanly on restart
            crash_port = pick_free_port()
            crash_url = f"http://127.0.0.1:{crash_port}"
            crash_db = os.path.join(tmpdir, "crash_harness.db")
            crash_env = os.environ.copy()
            crash_env["HARNESS_HOST"] = "127.0.0.1"
            crash_env["HARNESS_PORT"] = str(crash_port)
            crash_env["HARNESS_DB_PATH"] = crash_db
            crash_env["HARNESS_ATTACHMENTS_DIR"] = os.path.join(tmpdir, "crash_attachments")
            crash_env["HARNESS_LOG_PATH"] = os.path.join(tmpdir, "crash_AppLogs.txt")
            crash_env["HARNESS_CONFIG_DIR"] = os.path.join(tmpdir, "crash_config")
            crash_env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
            crash_env["HARNESS_DISABLE_USAGE_GUARD"] = "1"
            crash_env["HARNESS_STT_PRELOAD"] = "0"

            crash_out1_path = os.path.join(tmpdir, "crash_backend_1.log")
            crash_out2_path = os.path.join(tmpdir, "crash_backend_2.log")
            crash_proc1 = None
            crash_proc2 = None
            crash_recovered_ok = False
            crash_diag = ""

            try:
                with open(crash_out1_path, "w", encoding="utf-8") as crash_out1:
                    crash_proc1 = subprocess.Popen(
                        cmd,
                        cwd=BACKEND_DIR,
                        env=crash_env,
                        stdout=crash_out1,
                        stderr=subprocess.STDOUT,
                        text=True,
                    )
                    if wait_for_health(crash_url, crash_proc1, timeout=15.0):
                        _, cp_res = http_json(
                            crash_url,
                            "POST",
                            "/api/providers",
                            {
                                "name": "CrashMockProvider",
                                "base_url": f"{mock_base_url}/",
                                "api_key": SECRET_API_KEY,
                            },
                        )
                        cp_id = cp_res.get("id") if isinstance(cp_res, dict) else None
                        if cp_id:
                            http_json(
                                crash_url,
                                "PUT",
                                f"/api/providers/{cp_id}/models",
                                {"selected_models": ["mock-fast-v1"]},
                            )
                        _, cc_res = http_json(
                            crash_url,
                            "POST",
                            "/api/chats",
                            {"provider_id": cp_id, "model": "mock-fast-v1"},
                        )
                        crash_chat_id = cc_res["id"]

                        crash_started = threading.Event()

                        def run_crash_stream() -> None:
                            try:
                                http_sse(
                                    crash_url,
                                    f"/api/chats/{crash_chat_id}/send",
                                    {"content": "[CASE:SLOW_STOP] Hard kill mid-turn"},
                                    timeout=15.0,
                                    on_event=lambda n, _p: crash_started.set() if n in ("thinking", "content") else None,
                                )
                            except Exception:
                                pass

                        crash_thread = threading.Thread(target=run_crash_stream, daemon=True)
                        crash_thread.start()
                        crash_started.wait(timeout=10.0)

                        crash_rows: list[tuple] = []
                        cr_deadline = time.time() + 5.0
                        while time.time() < cr_deadline:
                            with contextlib.closing(sqlite3.connect(crash_db)) as db_conn:
                                crash_rows = db_conn.execute(
                                    "SELECT id, timings_json FROM messages WHERE chat_id = ? AND role = 'assistant'",
                                    (crash_chat_id,),
                                ).fetchall()
                            if crash_rows and crash_rows[0][1] is None:
                                break
                            time.sleep(0.05)

                        crash_proc1.kill()
                        crash_proc1.wait(timeout=5)
                        crash_thread.join(timeout=5.0)

                        with open(crash_out2_path, "w", encoding="utf-8") as crash_out2:
                            crash_proc2 = subprocess.Popen(
                                cmd,
                                cwd=BACKEND_DIR,
                                env=crash_env,
                                stdout=crash_out2,
                                stderr=subprocess.STDOUT,
                                text=True,
                            )
                            if wait_for_health(crash_url, crash_proc2, timeout=15.0):
                                g_code, g_detail = http_json(crash_url, "GET", f"/api/chats/{crash_chat_id}")
                                rec_msgs = [m for m in g_detail.get("messages", []) if m.get("role") == "assistant"]
                                rec_chat = g_detail.get("chat", {})
                                crash_recovered_ok = (
                                    len(crash_rows) == 1
                                    and crash_rows[0][1] is None
                                    and g_code == 200
                                    and len(rec_msgs) == 1
                                    and rec_msgs[0].get("stopped") is True
                                    and rec_msgs[0].get("timings") is not None
                                    and rec_chat.get("status") == "idle"
                                )
                                crash_diag = f"rows={len(crash_rows)} g_code={g_code} rec_msgs={len(rec_msgs)} status={rec_chat.get('status')}"
                            else:
                                crash_diag = "crash_proc2 failed health"
                    else:
                        crash_diag = "crash_proc1 failed health"
            finally:
                for p in (crash_proc1, crash_proc2):
                    if p is not None and p.poll() is None:
                        p.terminate()
                        try:
                            p.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            p.kill()
                            p.wait(timeout=5)

            logger.check(
                "Backend hard crash mid-turn preserves assistant progress and recovers cleanly on restart",
                crash_recovered_ok,
                crash_diag,
            )

            # Проверка 3: Upstream proxy drop mid-turn after tool execution emits saved_message in SSE error, preserves progress in SQLite, and already reports status=idle inside the error SSE callback (even with Shadow-Git snapshot finalization)
            _, chat_drop = http_json(base_url, "POST", "/api/chats", {"project_id": proj_id})
            chat_drop_id = chat_drop["id"]
            drop_spec = {
                "step_thinking": "Analyzing before proxy drop.",
                "step_content": "Running step 1 before proxy fails.",
                "steps": [
                    [
                        {
                            "name": "Powershell",
                            "args": {"command": "Set-Content -Path 'drop_ckpt.txt' -Value 'ok'"},
                        }
                    ]
                ],
                "fail_on_round": 1,
            }
            on_error_chat_status: list[str] = []

            def on_drop_sse_event(ev_name: str, _ev_payload) -> None:
                if ev_name == "error":
                    _, immediate_detail = http_json(base_url, "GET", f"/api/chats/{chat_drop_id}")
                    if isinstance(immediate_detail, dict):
                        on_error_chat_status.append(
                            str(immediate_detail.get("chat", {}).get("status", ""))
                        )

            drop_sse_code, drop_sse_events, drop_sse_err = http_sse(
                base_url,
                f"/api/chats/{chat_drop_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(drop_spec)},
                timeout=20.0,
                on_event=on_drop_sse_event,
            )
            drop_err_events = [p for n, p in drop_sse_events if n == "error"]
            drop_err_saved = (
                drop_err_events[-1].get("saved_message")
                if drop_err_events and isinstance(drop_err_events[-1], dict)
                else None
            )
            _, drop_detail = http_json(base_url, "GET", f"/api/chats/{chat_drop_id}")
            drop_asst_msgs = [m for m in drop_detail.get("messages", []) if m.get("role") == "assistant"]
            drop_blocks = drop_asst_msgs[0].get("blocks", []) if drop_asst_msgs else []
            drop_has_completed_tool = any(
                b.get("type") == "tool_call"
                and b.get("name") == "Powershell"
                and bool(b.get("result"))
                and b.get("is_error") is False
                for b in drop_blocks
            )
            logger.check(
                "Upstream proxy drop mid-turn emits saved_message in SSE error, preserves completed tool blocks, and never leaks generating status on immediate GET /api/chats/:id",
                drop_sse_code == 200
                and drop_sse_err is None
                and isinstance(drop_err_saved, dict)
                and drop_err_saved.get("stopped") is True
                and on_error_chat_status == ["idle"]
                and len(drop_asst_msgs) == 1
                and drop_asst_msgs[0].get("id") == drop_err_saved.get("id")
                and "Analyzing before proxy drop." in (drop_asst_msgs[0].get("thinking") or "")
                and "Running step 1 before proxy fails." in (drop_asst_msgs[0].get("content") or "")
                and drop_has_completed_tool
                and drop_detail.get("chat", {}).get("status") == "idle",
                f"err_saved={bool(drop_err_saved)} immediate_status={on_error_chat_status} asst_msgs={len(drop_asst_msgs)} tool_ok={drop_has_completed_tool}",
            )

            # Проверка 4: Localhost LLM proxy brief restart (os error 10061) mid-turn automatically retries connect and completes turn without losing state
            restart_proxy_port = pick_free_port()
            restart_proxy_state = MockProviderState(SECRET_API_KEY)
            restart_srv_1 = ThreadingMockHTTPServer(
                ("127.0.0.1", restart_proxy_port), MockOpenAIHandler, restart_proxy_state
            )
            restart_thr_1 = threading.Thread(target=restart_srv_1.serve_forever, daemon=True)
            restart_thr_1.start()
            restart_srv_2 = None
            bounced_once = False
            try:
                _, rp_prov = http_json(
                    base_url,
                    "POST",
                    "/api/providers",
                    {
                        "name": "RestartingLocalProxy",
                        "base_url": f"http://127.0.0.1:{restart_proxy_port}/",
                        "api_key": SECRET_API_KEY,
                    },
                )
                rp_prov_id = rp_prov["id"]
                http_json(
                    base_url,
                    "PUT",
                    f"/api/providers/{rp_prov_id}/models",
                    {"selected_models": ["mock-fast-v1"]},
                )
                _, chat_rp = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": rp_prov_id, "model": "mock-fast-v1"},
                )
                chat_rp_id = chat_rp["id"]

                def bounce_local_proxy_on_tool(ev_name: str, _ev_payload) -> None:
                    nonlocal bounced_once, restart_srv_2
                    if ev_name == "tool_call_start" and not bounced_once:
                        bounced_once = True

                        def bring_back() -> None:
                            nonlocal restart_srv_2
                            restart_srv_1.shutdown()
                            restart_srv_1.server_close()
                            # Exceed Windows 2.0s loopback SYN timeout so attempt #1 hits real os error 10061.
                            time.sleep(2.4)
                            srv = ThreadingMockHTTPServer(
                                ("127.0.0.1", restart_proxy_port),
                                MockOpenAIHandler,
                                restart_proxy_state,
                            )
                            restart_srv_2 = srv
                            srv.serve_forever()

                        threading.Thread(target=bring_back, daemon=True).start()

                rp_spec = {
                    "steps": [
                        [
                            {
                                "name": "Powershell",
                                "args": {"command": "Start-Sleep -Milliseconds 150; Write-Output 'proxy-restarting'"},
                            }
                        ]
                    ],
                    "reply": "Survived local proxy restart.",
                }
                rp_code, rp_events, rp_err = http_sse(
                    base_url,
                    f"/api/chats/{chat_rp_id}/send",
                    {"content": "[CASE:RW_SCRIPT] " + json.dumps(rp_spec)},
                    timeout=25.0,
                    on_event=bounce_local_proxy_on_tool,
                )
                rp_done = [p for n, p in rp_events if n == "done"]
                rp_errors = [p for n, p in rp_events if n == "error"]
                _, rp_detail = http_json(base_url, "GET", f"/api/chats/{chat_rp_id}")
                rp_asst = [m for m in rp_detail.get("messages", []) if m.get("role") == "assistant"]
                logger.check(
                    "Localhost LLM proxy restart (os error 10061) mid-turn retries TCP connect and completes turn seamlessly",
                    rp_code == 200
                    and rp_err is None
                    and len(rp_errors) == 0
                    and len(rp_done) == 1
                    and len(rp_asst) == 1
                    and "Survived local proxy restart." in (rp_asst[0].get("content") or ""),
                    f"done={len(rp_done)} errors={rp_errors} asst={len(rp_asst)}",
                )
                http_json(base_url, "DELETE", f"/api/providers/{rp_prov_id}")
            finally:
                with contextlib.suppress(Exception):
                    restart_srv_1.shutdown()
                    restart_srv_1.server_close()
                if restart_srv_2 is not None:
                    with contextlib.suppress(Exception):
                        restart_srv_2.shutdown()
                        restart_srv_2.server_close()

            # Check 4b: local_proxy_mid_waiting_10054_retry (200 OK SSE headers sent, then TCP RST 10054 after 120ms before any tokens -> retries cleanly)
            _, chat_mw = http_json(base_url, "POST", "/api/chats", {})
            chat_mw_id = chat_mw["id"]
            mw_code, mw_events, mw_err = http_sse(
                base_url,
                f"/api/chats/{chat_mw_id}/send",
                {"content": "[CASE:MID_WAITING_DROP_ONCE] Simulate AGYtoAPI restart during WaitingResponse"},
                timeout=15.0,
            )
            mw_done = [p for n, p in mw_events if n == "done" and isinstance(p, dict)]
            mw_errors = [p for n, p in mw_events if n == "error"]
            _, mw_detail = http_json(base_url, "GET", f"/api/chats/{chat_mw_id}")
            mw_asst = [m for m in mw_detail.get("messages", []) if m.get("role") == "assistant"]
            logger.check(
                "local_proxy_mid_waiting_10054_retry recovers after 200 OK mid-waiting TCP RST without Stream read error",
                mw_code == 200
                and mw_err is None
                and len(mw_errors) == 0
                and len(mw_done) == 1
                and len(mw_asst) == 1
                and mw_asst[0].get("content") == "RECOVERED_AFTER_200_DROP_OK"
                and mw_detail.get("chat", {}).get("status") == "idle",
                f"done={len(mw_done)} errors={mw_errors} content={mw_asst[0].get('content') if mw_asst else None!r}",
            )

            # Check 4c: empty_truncated_stream_errors_not_silent ([CASE:EMPTY_200_CLOSE] and [CASE:EMPTY_DONE] emit SSE error instead of silent done with null message)
            empty_remote_port = pick_free_port()
            empty_remote_state = MockProviderState(SECRET_API_KEY)
            empty_remote_srv = ThreadingMockHTTPServer(
                ("127.0.0.2", empty_remote_port), MockOpenAIHandler, empty_remote_state
            )
            empty_remote_thr = threading.Thread(target=empty_remote_srv.serve_forever, daemon=True)
            empty_remote_thr.start()
            try:
                _, emp_prov = http_json(
                    base_url,
                    "POST",
                    "/api/providers",
                    {
                        "name": "EmptyRemoteUpstream",
                        "base_url": f"http://127.0.0.2:{empty_remote_port}/",
                        "api_key": SECRET_API_KEY,
                    },
                )
                emp_prov_id = emp_prov["id"]
                http_json(
                    base_url,
                    "PUT",
                    f"/api/providers/{emp_prov_id}/models",
                    {"selected_models": ["mock-fast-v1"]},
                )
                _, chat_emp = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": emp_prov_id, "model": "mock-fast-v1"},
                )
                chat_emp_id = chat_emp["id"]
                emp_code, emp_events, emp_err = http_sse(
                    base_url,
                    f"/api/chats/{chat_emp_id}/send",
                    {"content": "[CASE:EMPTY_200_CLOSE] Close 200 stream with zero tokens"},
                    timeout=25.0,
                )
                emp_done = [p for n, p in emp_events if n == "done"]
                emp_errors = [p for n, p in emp_events if n == "error"]
                _, emp_detail = http_json(base_url, "GET", f"/api/chats/{chat_emp_id}")

                _, chat_emp_done = http_json(base_url, "POST", "/api/chats", {})
                chat_emp_done_id = chat_emp_done["id"]
                ed_code, ed_events, ed_err = http_sse(
                    base_url,
                    f"/api/chats/{chat_emp_done_id}/send",
                    {"content": "[CASE:EMPTY_DONE] Send DONE with zero tokens"},
                    timeout=20.0,
                )
                ed_done = [p for n, p in ed_events if n == "done"]
                ed_errors = [p for n, p in ed_events if n == "error"]
                _, ed_detail = http_json(base_url, "GET", f"/api/chats/{chat_emp_done_id}")

                logger.check(
                    "empty_truncated_stream_errors_not_silent emits SSE error on 0-token 200 EOF and 0-token [DONE]",
                    emp_code == 200
                    and emp_err is None
                    and len(emp_errors) == 1
                    and len(emp_done) == 0
                    and emp_detail.get("chat", {}).get("status") == "idle"
                    and ed_code == 200
                    and ed_err is None
                    and len(ed_errors) == 1
                    and len(ed_done) == 0
                    and ed_detail.get("chat", {}).get("status") == "idle",
                    f"emp_done={emp_done} emp_errors={emp_errors} ed_done={ed_done} ed_errors={ed_errors}",
                )
                http_json(base_url, "DELETE", f"/api/providers/{emp_prov_id}")
            finally:
                with contextlib.suppress(Exception):
                    empty_remote_srv.shutdown()
                    empty_remote_srv.server_close()

            # 9b. Native Whisper STT & WASAPI Microphone Routes
            logger.info("\n=== Native Whisper STT & Microphone Routes ===")
            stt_status_code, stt_status_body = http_json(base_url, "GET", "/api/stt/status", timeout=10.0)
            stt_available = isinstance(stt_status_body, dict) and stt_status_body.get("available") is True
            logger.check(
                "GET /api/stt/status reports standalone STT runtime available",
                stt_status_code == 200 and stt_available,
                f"status={stt_status_code} body={stt_status_body}",
            )

            sil_code, sil_body = http_json(
                base_url,
                "POST",
                "/api/stt/transcribe",
                {"samples_16k_f32": [0.0] * 8000},
                timeout=30.0,
            )
            logger.check(
                "POST /api/stt/transcribe filters silence below RMS threshold cleanly",
                sil_code == 200
                and isinstance(sil_body, dict)
                and sil_body.get("text") == ""
                and float(sil_body.get("rms", 1.0)) < 0.0045,
                f"status={sil_code} body={sil_body}",
            )

            sapi_wav_path = os.path.join(tmpdir, "stt_sapi_test.wav")
            sapi_ps = (
                "Add-Type -AssemblyName System.Speech; "
                "$s = New-Object System.Speech.Synthesis.SpeechSynthesizer; "
                "$fmt = New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000, "
                "[System.Speech.AudioFormat.AudioBitsPerSample]::Sixteen, "
                "[System.Speech.AudioFormat.AudioChannel]::Mono); "
                f"$s.SetOutputToWaveFile({json.dumps(sapi_wav_path)}, $fmt); "
                "$s.Speak('Testing system memory check one two three'); "
                "$s.Dispose()"
            )
            sapi_res = subprocess.run(
                ["powershell", "-NoProfile", "-Command", sapi_ps],
                capture_output=True,
                text=True,
                timeout=20,
            )
            wav_b64 = ""
            if sapi_res.returncode == 0 and os.path.isfile(sapi_wav_path):
                with open(sapi_wav_path, "rb") as wf:
                    wav_b64 = base64.b64encode(wf.read()).decode("ascii")

            tr_code, tr_body = http_json(
                base_url,
                "POST",
                "/api/stt/transcribe",
                {"wav_base64": wav_b64},
                timeout=45.0,
            )
            tr_text = (tr_body.get("text") or "").lower() if isinstance(tr_body, dict) else ""
            logger.check(
                "POST /api/stt/transcribe decodes WAV and runs Whisper GPU inference",
                bool(wav_b64)
                and tr_code == 200
                and isinstance(tr_body, dict)
                and len(tr_text) >= 5
                and any(w in tr_text for w in ("test", "system", "memory", "one", "two", "three")),
                f"status={tr_code} body={tr_body}",
            )

            rec_start_code, rec_start_body = http_json(base_url, "POST", "/api/stt/start", {}, timeout=15.0)
            if rec_start_code == 200:
                time.sleep(0.08)
                _, mid_rec_status = http_json(base_url, "GET", "/api/stt/status", timeout=5.0)
                rec_cancel_code, rec_cancel_body = http_json(base_url, "POST", "/api/stt/cancel", {}, timeout=10.0)
                _, after_cancel_status = http_json(base_url, "GET", "/api/stt/status", timeout=5.0)
                logger.check(
                    "WASAPI /api/stt/start and /api/stt/cancel toggle recording cleanly",
                    isinstance(mid_rec_status, dict)
                    and mid_rec_status.get("recording") is True
                    and rec_cancel_code == 200
                    and isinstance(rec_cancel_body, dict)
                    and rec_cancel_body.get("cancelled") is True
                    and isinstance(after_cancel_status, dict)
                    and after_cancel_status.get("recording") is False,
                    f"mid={mid_rec_status} cancel={rec_cancel_body} after={after_cancel_status}",
                )
            else:
                logger.check(
                    "WASAPI /api/stt/start returns structured error when no capture device present",
                    isinstance(rec_start_body, dict) and "error" in rec_start_body,
                    f"status={rec_start_code} body={rec_start_body}",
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

            run_concurrent_db_http_stress(base_url, logger)

            # 10c. Context Compaction & Self-Handoff Suite
            logger.info("\n=== Context Compaction & Self-Handoff Suite ===")
            _, empty_compact_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {
                    "title": "compact-empty-check",
                    "provider_id": provider_id,
                    "model": "mock-reasoner-v1",
                },
            )
            empty_compact_chat_id = empty_compact_chat["id"]
            empty_cmp_code, _, empty_cmp_err = http_sse(
                base_url,
                f"/api/chats/{empty_compact_chat_id}/compact",
                {"focus": "should fail on empty chat"},
                timeout=10.0,
            )
            logger.check(
                "compact_empty_400: POST /api/chats/{id}/compact on empty chat returns 400",
                empty_cmp_code == 400,
                f"status={empty_cmp_code} err={empty_cmp_err}",
            )

            _, compact_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {
                    "title": "compact-main-flow",
                    "provider_id": provider_id,
                    "model": "mock-reasoner-v1",
                },
            )
            compact_chat_id = compact_chat["id"]
            snap_before_c_turn1 = len(mock_server.state.snapshot_chats())
            c_turn1_code, c_turn1_events, c_turn1_err = http_sse(
                base_url,
                f"/api/chats/{compact_chat_id}/send",
                {"content": "Initial message with PRE_COMPACT_RAW_MARKER_991 for compaction"},
                timeout=15.0,
            )
            c_turn1_usage = [
                p for n, p in c_turn1_events if n == "context_usage" and isinstance(p, dict)
            ]
            _, c_detail_after_turn1 = http_json(
                base_url, "GET", f"/api/chats/{compact_chat_id}"
            )
            c_turn1_reqs = [
                r["body"]
                for r in mock_server.state.snapshot_chats()[snap_before_c_turn1:]
                if r["body"].get("stream") is True
            ]
            c_turn1_last_msg = (
                str((c_turn1_reqs[-1].get("messages") or [{}])[-1].get("content", ""))
                if c_turn1_reqs
                else ""
            )
            logger.check(
                "compact_context_usage_and_tail: SSE context_usage, persisted context_tokens, and <context_window> tail",
                c_turn1_code == 200
                and c_turn1_err is None
                and len(c_turn1_usage) >= 1
                and int(c_turn1_usage[-1].get("context_tokens", 0)) > 0
                and int(c_turn1_usage[-1].get("context_window", 0)) == 256000
                and int(c_detail_after_turn1.get("chat", {}).get("context_tokens", 0)) > 0
                and "<context_window>" in c_turn1_last_msg,
                f"usage={c_turn1_usage} chat_tokens={c_detail_after_turn1.get('chat', {}).get('context_tokens')}",
            )

            snap_before_manual_cmp1 = len(mock_server.state.snapshot_chats())
            cmp1_code, cmp1_events, cmp1_err = http_sse(
                base_url,
                f"/api/chats/{compact_chat_id}/compact",
                {"focus": "preserve rocket config"},
                timeout=15.0,
            )
            cmp1_stages = [
                p.get("stage")
                for n, p in cmp1_events
                if n == "stage" and isinstance(p, dict)
            ]
            cmp1_compacted = [
                p for n, p in cmp1_events if n == "compacted" and isinstance(p, dict)
            ]
            cmp1_usage = [
                p for n, p in cmp1_events if n == "context_usage" and isinstance(p, dict)
            ]
            cmp1_reqs = mock_server.state.snapshot_chats()[snap_before_manual_cmp1:]
            cmp1_llm_body = cmp1_reqs[-1]["body"] if cmp1_reqs else {}
            cmp1_llm_msgs = cmp1_llm_body.get("messages") or []
            cmp1_prompt_text = str(cmp1_llm_msgs[-1].get("content", "")) if cmp1_llm_msgs else ""
            cmp1_prior_msgs_dump = json.dumps(
                [m for m in cmp1_llm_msgs[:-1] if m.get("role") != "system"]
            )

            snap_before_c_turn2 = len(mock_server.state.snapshot_chats())
            c_turn2_code, _, c_turn2_err = http_sse(
                base_url,
                f"/api/chats/{compact_chat_id}/send",
                {"content": "Follow-up question after manual compaction"},
                timeout=15.0,
            )
            c_turn2_reqs = [
                r["body"]
                for r in mock_server.state.snapshot_chats()[snap_before_c_turn2:]
                if r["body"].get("stream") is True
            ]
            c_turn2_msgs = c_turn2_reqs[-1].get("messages", []) if c_turn2_reqs else []
            c_turn2_dump = json.dumps(c_turn2_msgs)
            logger.check(
                "compact_manual_endpoint_and_replace: manual compact SSE, clean LLM request, and history replacement",
                cmp1_code == 200
                and cmp1_err is None
                and "compacting" in cmp1_stages
                and len(cmp1_compacted) == 1
                and cmp1_compacted[0].get("compaction", {}).get("focus") == "preserve rocket config"
                and "HANDOFF_ANCHOR_OK" in str(cmp1_compacted[0].get("compaction", {}).get("summary", ""))
                and int(cmp1_compacted[0].get("compaction", {}).get("tokens_before", 0)) == 4200
                and int(cmp1_compacted[0].get("compaction", {}).get("tokens_after", 0)) > 0
                and len(cmp1_usage) >= 1
                and "tools" not in cmp1_llm_body
                and "<context_window>" not in cmp1_prior_msgs_dump
                and "<compaction_focus>" in cmp1_prompt_text
                and "preserve rocket config" in cmp1_prompt_text
                and c_turn2_code == 200
                and c_turn2_err is None
                and "PRE_COMPACT_RAW_MARKER_991" not in c_turn2_dump
                and len(c_turn2_msgs) == 4
                and c_turn2_msgs[0].get("role") == "system"
                and c_turn2_msgs[1].get("role") == "user"
                and "<context_compacted>" in str(c_turn2_msgs[1].get("content", ""))
                and "<self_handoff>" in str(c_turn2_msgs[1].get("content", ""))
                and c_turn2_msgs[2].get("role") == "assistant"
                and c_turn2_msgs[2].get("content") == "Self-handoff loaded into active working memory."
                and c_turn2_msgs[3].get("role") == "user"
                and "Follow-up question after manual compaction" in str(c_turn2_msgs[3].get("content", "")),
                f"stages={cmp1_stages} turn2_roles={[m.get('role') for m in c_turn2_msgs]}",
            )

            snap_before_manual_cmp2 = len(mock_server.state.snapshot_chats())
            cmp2_code, cmp2_events, cmp2_err = http_sse(
                base_url,
                f"/api/chats/{compact_chat_id}/compact",
                {"focus": "second compaction merge check"},
                timeout=15.0,
            )
            cmp2_reqs = mock_server.state.snapshot_chats()[snap_before_manual_cmp2:]
            cmp2_llm_msgs = cmp2_reqs[-1]["body"].get("messages", []) if cmp2_reqs else []
            cmp2_prompt_text = str(cmp2_llm_msgs[-1].get("content", "")) if cmp2_llm_msgs else ""
            logger.check(
                "compact_multi_merge_prompt: second compaction includes PRIOR HANDOFF MERGE PROTOCOL",
                cmp2_code == 200
                and cmp2_err is None
                and "PRIOR HANDOFF MERGE PROTOCOL" in cmp2_prompt_text,
                f"status={cmp2_code} has_merge={'PRIOR HANDOFF MERGE PROTOCOL' in cmp2_prompt_text}",
            )

            snap_before_mid_cmp = len(mock_server.state.snapshot_chats())
            mid_code, mid_events, mid_err = http_sse(
                base_url,
                f"/api/chats/{compact_chat_id}/send",
                {"content": "[CASE:MID_TURN_COMPACT] Run grep and mid-turn Compact"},
                timeout=20.0,
            )
            mid_tool_starts = [
                p.get("name")
                for n, p in mid_events
                if n == "tool_call_start" and isinstance(p, dict)
            ]
            mid_compacted_ev = [
                p for n, p in mid_events if n == "compacted" and isinstance(p, dict)
            ]
            mid_content = "".join(
                p.get("delta", "")
                for n, p in mid_events
                if n == "content" and isinstance(p, dict)
            )
            _, c_detail_after_mid = http_json(
                base_url, "GET", f"/api/chats/{compact_chat_id}"
            )
            persisted_compactions = c_detail_after_mid.get("compactions") or []
            mid_reqs = [
                r["body"]
                for r in mock_server.state.snapshot_chats()[snap_before_mid_cmp:]
                if r["body"].get("stream") is True
            ]
            post_mid_msgs = mid_reqs[-1].get("messages", []) if mid_reqs else []
            post_mid_dump = json.dumps(post_mid_msgs)

            sc_code, sc_body = http_json(
                base_url,
                "POST",
                f"/api/chats/{compact_chat_id}/side-chats",
                {},
            )
            sc_id = sc_body.get("id", "") if isinstance(sc_body, dict) else ""
            sc_tokens = int(sc_body.get("context_tokens", 0)) if isinstance(sc_body, dict) else 0
            snap_before_sc_send = len(mock_server.state.snapshot_chats())
            if sc_id:
                http_sse(
                    base_url,
                    f"/api/chats/{sc_id}/send",
                    {"content": "Side chat check after compaction"},
                    timeout=15.0,
                )
            sc_reqs = [
                r["body"]
                for r in mock_server.state.snapshot_chats()[snap_before_sc_send:]
                if r["body"].get("stream") is True
            ]
            sc_msgs_dump = json.dumps(sc_reqs[-1].get("messages", [])) if sc_reqs else ""

            c_messages = c_detail_after_mid.get("messages") or []
            turn2_user_msg = next(
                (
                    m
                    for m in c_messages
                    if m.get("role") == "user"
                    and "Follow-up question after manual compaction" in str(m.get("content", ""))
                ),
                None,
            )
            turn2_seq = int(turn2_user_msg.get("seq", 0)) if isinstance(turn2_user_msg, dict) else 0
            rw_code, rw_res = http_json(
                base_url,
                "POST",
                f"/api/chats/{compact_chat_id}/rewind",
                {"message_seq": turn2_seq},
            )
            rw_compactions = rw_res.get("compactions", []) if isinstance(rw_res, dict) else []

            logger.check(
                "compact_mid_turn_tool_and_btw_and_rewind: mid-turn Compact tool, /btw inheritance, and rewind pruning",
                mid_code == 200
                and mid_err is None
                and "Grep" in mid_tool_starts
                and "Compact" in mid_tool_starts
                and len(mid_compacted_ev) == 1
                and "POST_MID_TURN_COMPACT_OK" in mid_content
                and len(persisted_compactions) == 3
                and isinstance(persisted_compactions[-1].get("after_block_idx"), int)
                and len(post_mid_msgs) == 2
                and post_mid_msgs[0].get("role") == "system"
                and post_mid_msgs[1].get("role") == "user"
                and "<context_compacted>" in str(post_mid_msgs[1].get("content", ""))
                and "Context compaction complete" in str(post_mid_msgs[1].get("content", ""))
                and "[CASE:MID_TURN_COMPACT]" not in post_mid_dump
                and sc_code in (200, 201)
                and sc_tokens > 0
                and "PRE_COMPACT_RAW_MARKER_991" not in sc_msgs_dump
                and "<context_compacted>" in sc_msgs_dump
                and rw_code == 200
                and len(rw_compactions) == 1
                and int(rw_compactions[0].get("after_seq", 999)) < turn2_seq
                and rw_compactions[0].get("focus") == "preserve rocket config",
                f"tools={mid_tool_starts} content={mid_content!r} compactions={len(persisted_compactions)} sc_tokens={sc_tokens} rw_compactions={rw_compactions}",
            )

            # === Autonomy 6-8h Hardening ===
            logger.info("\n=== Autonomy 6-8h Hardening ===")

            # Test A: autonomy_retry_429_503_and_midstream_truncation_reset
            _, chat_auto_a = http_json(base_url, "POST", "/api/chats", {})
            chat_auto_a_id = chat_auto_a["id"]
            auto_a_code, auto_a_events, auto_a_err = http_sse(
                base_url,
                f"/api/chats/{chat_auto_a_id}/send",
                {"content": "[CASE:AUTONOMY_RETRY_RECOVER] Test 429 + 503 + midstream truncation reset"},
                timeout=25.0,
            )
            auto_a_resets = [p for n, p in auto_a_events if n == "step_reset" and isinstance(p, dict)]
            auto_a_done = [p for n, p in auto_a_events if n == "done" and isinstance(p, dict)]
            _, auto_a_detail = http_json(base_url, "GET", f"/api/chats/{chat_auto_a_id}")
            auto_a_asst = [
                m for m in auto_a_detail.get("messages", []) if m.get("role") == "assistant"
            ]
            auto_a_content = auto_a_asst[-1].get("content", "") if auto_a_asst else ""
            auto_a_blocks = auto_a_asst[-1].get("blocks", []) if auto_a_asst else []
            auto_a_retry_blocks = [
                b for b in auto_a_blocks if isinstance(b, dict) and b.get("type") == "retry"
            ]
            logger.check(
                "autonomy_retry_429_503_and_midstream_truncation_reset: retries 429/503, emits step_reset on truncated stream, persists visible retry blocks, and saves clean final message",
                auto_a_code == 200
                and auto_a_err is None
                and len(auto_a_resets) >= 3
                and len(auto_a_retry_blocks) >= 3
                and any("429" in str(b.get("reason", "")) for b in auto_a_retry_blocks)
                and any("503" in str(b.get("reason", "")) for b in auto_a_retry_blocks)
                and any("[DONE]" in str(b.get("reason", "")) for b in auto_a_retry_blocks)
                and len(auto_a_done) == 1
                and auto_a_done[0].get("stopped") is False
                and auto_a_content == "CLEAN_RECOVERED_FINAL"
                and "GHOST_TRUNCATED_PREFIX" not in auto_a_content,
                f"resets={len(auto_a_resets)} retry_blocks={len(auto_a_retry_blocks)} done={len(auto_a_done)} content={auto_a_content!r}",
            )

            # Test A2: thinking_only_after_tools_step_retries_and_recovers
            _, chat_auto_a2 = http_json(base_url, "POST", "/api/chats", {})
            chat_auto_a2_id = chat_auto_a2["id"]
            auto_a2_code, auto_a2_events, auto_a2_err = http_sse(
                base_url,
                f"/api/chats/{chat_auto_a2_id}/send",
                {"content": "[CASE:THINKING_ONLY_AFTER_TOOLS_RECOVER] Test thinking-only step after tool call"},
                timeout=25.0,
            )
            auto_a2_resets = [p for n, p in auto_a2_events if n == "step_reset" and isinstance(p, dict)]
            auto_a2_done = [p for n, p in auto_a2_events if n == "done" and isinstance(p, dict)]
            _, auto_a2_detail = http_json(base_url, "GET", f"/api/chats/{chat_auto_a2_id}")
            auto_a2_asst = [
                m for m in auto_a2_detail.get("messages", []) if m.get("role") == "assistant"
            ]
            auto_a2_content = auto_a2_asst[-1].get("content", "") if auto_a2_asst else ""
            auto_a2_thinking = auto_a2_asst[-1].get("thinking", "") if auto_a2_asst else ""
            logger.check(
                "thinking_only_after_tools_step_retries_and_recovers: emits step_reset on thinking-only [DONE] after tool calls and recovers final answer",
                auto_a2_code == 200
                and auto_a2_err is None
                and len(auto_a2_resets) >= 1
                and len(auto_a2_done) == 1
                and auto_a2_done[0].get("stopped") is False
                and auto_a2_content == "RECOVERED_AFTER_THINKING_ONLY_OK"
                and "GHOST_THINKING_ONLY_AFTER_TOOLS" not in auto_a2_thinking,
                f"resets={len(auto_a2_resets)} done={len(auto_a2_done)} content={auto_a2_content!r} thinking={auto_a2_thinking!r}",
            )

            # Test B: autonomy_failed_turn_drains_pending_wakeups_and_notifies_parent
            _, chat_auto_b1 = http_json(base_url, "POST", "/api/chats", {})
            chat_auto_b1_id = chat_auto_b1["id"]
            http_sse(
                base_url,
                f"/api/chats/{chat_auto_b1_id}/send",
                {"content": "[CASE:FAIL_AFTER_BG_WAKEUP] Drain pending_wakeups after Failed"},
                timeout=20.0,
            )
            b1_recovered = False
            b1_status = ""
            b1_deadline = time.perf_counter() + 6.0
            while time.perf_counter() < b1_deadline:
                _, b1_det = http_json(base_url, "GET", f"/api/chats/{chat_auto_b1_id}")
                b1_status = str(b1_det.get("chat", {}).get("status", "")) if isinstance(b1_det, dict) else ""
                b1_msgs = b1_det.get("messages", []) if isinstance(b1_det, dict) else []
                if b1_status == "idle" and any(
                    m.get("role") == "assistant" and "RECOVERED_FROM_QUEUE_OK" in str(m.get("content", ""))
                    for m in b1_msgs
                ):
                    b1_recovered = True
                    break
                time.sleep(0.15)

            _, chat_auto_b2 = http_json(base_url, "POST", "/api/chats", {})
            chat_auto_b2_id = chat_auto_b2["id"]
            http_sse(
                base_url,
                f"/api/chats/{chat_auto_b2_id}/send",
                {"content": "[CASE:ASYNC_SUBAGENT_FAIL_NOTIFY] Notify parent on async subagent Failed"},
                timeout=20.0,
            )
            b2_notified = False
            b2_status = ""
            b2_deadline = time.perf_counter() + 6.0
            while time.perf_counter() < b2_deadline:
                _, b2_det = http_json(base_url, "GET", f"/api/chats/{chat_auto_b2_id}")
                b2_status = str(b2_det.get("chat", {}).get("status", "")) if isinstance(b2_det, dict) else ""
                b2_msgs = b2_det.get("messages", []) if isinstance(b2_det, dict) else []
                if b2_status == "idle" and any(
                    m.get("role") == "assistant" and "PARENT_SAW_SUBAGENT_FAILURE_OK" in str(m.get("content", ""))
                    for m in b2_msgs
                ):
                    b2_notified = True
                    break
                time.sleep(0.15)

            logger.check(
                "autonomy_failed_turn_drains_pending_wakeups_and_notifies_parent: Failed turn drains queued bg wakeup and async subagent failure wakes parent",
                b1_recovered and b2_notified,
                f"b1_recovered={b1_recovered} (status={b1_status!r}) b2_notified={b2_notified} (status={b2_status!r})",
            )

            # Test C: autonomy_auto_compact_at_312k_keeps_256k_meter
            _, chat_auto_c = http_json(base_url, "POST", "/api/chats", {})
            chat_auto_c_id = chat_auto_c["id"]
            auto_c_code, auto_c_events, auto_c_err = http_sse(
                base_url,
                f"/api/chats/{chat_auto_c_id}/send",
                {"content": "[CASE:AUTO_COMPACT_312K] Emergency auto-compaction at 312k"},
                timeout=25.0,
            )
            auto_c_compacted = [p for n, p in auto_c_events if n == "compacted" and isinstance(p, dict)]
            auto_c_usage = [p for n, p in auto_c_events if n == "context_usage" and isinstance(p, dict)]
            auto_c_tools = [
                p.get("name") for n, p in auto_c_events if n == "tool_call_start" and isinstance(p, dict)
            ]
            auto_c_done = [p for n, p in auto_c_events if n == "done" and isinstance(p, dict)]
            auto_c_msg = auto_c_done[-1].get("message", {}) if auto_c_done else {}
            auto_c_content = str(auto_c_msg.get("content", "")) if isinstance(auto_c_msg, dict) else ""
            auto_c_final_tokens = (
                int(auto_c_usage[-1].get("context_tokens", 999999))
                if auto_c_usage
                else int(auto_c_compacted[-1].get("context_tokens", 999999))
                if auto_c_compacted
                else 999999
            )
            auto_c_windows_ok = bool(auto_c_compacted) and all(
                int(p.get("context_window", 0)) == 256000 for p in (auto_c_compacted + auto_c_usage)
            )
            logger.check(
                "autonomy_auto_compact_at_312k_keeps_256k_meter: auto-compacts at >=312k without Compact tool call and preserves 256k context_window meter",
                auto_c_code == 200
                and auto_c_err is None
                and len(auto_c_compacted) == 1
                and "Compact" not in auto_c_tools
                and auto_c_windows_ok
                and auto_c_final_tokens < 312000
                and "POST_312K_AUTO_COMPACT_OK" in auto_c_content,
                f"compacted={len(auto_c_compacted)} tools={auto_c_tools} windows_ok={auto_c_windows_ok} final_tokens={auto_c_final_tokens} content={auto_c_content!r}",
            )

            # Test D: autonomy_schedule_wakeup_fires_and_cancels_on_stop
            _, chat_auto_d1 = http_json(base_url, "POST", "/api/chats", {})
            chat_auto_d1_id = chat_auto_d1["id"]
            d1_code, d1_events, d1_err = http_sse(
                base_url,
                f"/api/chats/{chat_auto_d1_id}/send",
                {"content": "[CASE:SCHEDULE_WAKEUP_FIRE] Schedule 1s wakeup"},
                timeout=20.0,
            )
            d1_woke = False
            d1_deadline = time.perf_counter() + 4.5
            while time.perf_counter() < d1_deadline:
                _, d1_det = http_json(base_url, "GET", f"/api/chats/{chat_auto_d1_id}")
                d1_status = str(d1_det.get("chat", {}).get("status", "")) if isinstance(d1_det, dict) else ""
                d1_msgs = d1_det.get("messages", []) if isinstance(d1_det, dict) else []
                if d1_status == "idle" and any(
                    m.get("role") == "assistant" and "WOKE_BY_TIMER_OK" in str(m.get("content", ""))
                    for m in d1_msgs
                ):
                    d1_woke = True
                    break
                time.sleep(0.15)

            _, chat_auto_d2 = http_json(base_url, "POST", "/api/chats", {})
            chat_auto_d2_id = chat_auto_d2["id"]
            d2_code, _, d2_err = http_sse(
                base_url,
                f"/api/chats/{chat_auto_d2_id}/send",
                {"content": "[CASE:SCHEDULE_WAKEUP_STOP] Schedule 2s wakeup then stop"},
                timeout=20.0,
            )
            d2_stop_code, _ = http_json(base_url, "POST", f"/api/chats/{chat_auto_d2_id}/stop", {})
            _, d2_before = http_json(base_url, "GET", f"/api/chats/{chat_auto_d2_id}")
            d2_count_before = len(d2_before.get("messages", [])) if isinstance(d2_before, dict) else -1
            time.sleep(2.5)
            _, d2_after = http_json(base_url, "GET", f"/api/chats/{chat_auto_d2_id}")
            d2_msgs_after = d2_after.get("messages", []) if isinstance(d2_after, dict) else []
            d2_cancelled_ok = (
                d2_stop_code == 200
                and d2_count_before == 2
                and len(d2_msgs_after) == 2
                and not any("[Scheduled Wakeup]" in str(m.get("content", "")) for m in d2_msgs_after)
            )
            logger.check(
                "autonomy_schedule_wakeup_fires_and_cancels_on_stop: Schedule_Wakeup fires after delay and cancels cleanly on POST /stop",
                d1_code == 200
                and d1_err is None
                and d1_woke
                and d2_code == 200
                and d2_err is None
                and d2_cancelled_ok,
                f"d1_woke={d1_woke} d2_stop_code={d2_stop_code} d2_count_before={d2_count_before} d2_count_after={len(d2_msgs_after)}",
            )

            # Test E: Delete_Terminal kills running terminal and purges entry from RAM & /api/terminals
            _, chat_del_term = http_json(base_url, "POST", "/api/chats", {})
            chat_del_term_id = chat_del_term["id"]
            dt_code, _, dt_err = http_sse(
                base_url,
                f"/api/chats/{chat_del_term_id}/send",
                {"content": "[CASE:DELETE_TERMINAL_PURGE] Start and permanently delete terminal"},
                timeout=20.0,
            )
            _, dt_list = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_del_term_id}")
            _, dt_det = http_json(base_url, "GET", f"/api/chats/{chat_del_term_id}")
            dt_msgs = dt_det.get("messages", []) if isinstance(dt_det, dict) else []
            dt_last_content = str(dt_msgs[-1].get("content", "")) if dt_msgs else ""
            logger.check(
                "autonomy_delete_terminal_purges_entry_and_memory: Delete_Terminal terminates running terminal and removes it from RAM & /api/terminals",
                dt_code == 200
                and dt_err is None
                and isinstance(dt_list, list)
                and len(dt_list) == 0
                and "TERMINAL_PURGED_OK::" in dt_last_content
                and "memory freed" in dt_last_content,
                f"dt_code={dt_code} dt_err={dt_err} dt_list={dt_list} last={dt_last_content[:180]}",
            )

            # 10b. Global SSE Chat Lifecycle Sync (chat_created, chat_updated, subagent_updated, chat_deleted)
            sync_sub = GlobalEventsSubscriber(base_url)
            try:
                sync_connected = sync_sub.start(timeout=5.0)
                sync_ready = sync_sub.wait_for(
                    lambda n, p: n == "active_turns_sync" and isinstance(p, dict),
                    timeout=3.0,
                )

                sc_root_code, sc_root_chat = http_json(base_url, "POST", "/api/chats", {})
                sc_root_id = sc_root_chat.get("id", "") if isinstance(sc_root_chat, dict) else ""
                ev_chat_created = (
                    sync_sub.wait_for(
                        lambda n, p: n == "chat_created"
                        and isinstance(p, dict)
                        and p.get("id") == sc_root_id,
                        timeout=3.0,
                    )
                    if sc_root_id
                    else None
                )

                sc_patch_code, _ = http_json(
                    base_url,
                    "PATCH",
                    f"/api/chats/{sc_root_id}",
                    {"title": "SSE Sync Renamed"},
                )
                ev_chat_updated = (
                    sync_sub.wait_for(
                        lambda n, p: n == "chat_updated"
                        and isinstance(p, dict)
                        and p.get("id") == sc_root_id
                        and p.get("title") == "SSE Sync Renamed",
                        timeout=3.0,
                    )
                    if sc_root_id
                    else None
                )

                sc_side_code, sc_side_chat = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{sc_root_id}/side-chats",
                    {},
                )
                sc_side_id = sc_side_chat.get("id", "") if isinstance(sc_side_chat, dict) else ""
                ev_side_created = (
                    sync_sub.wait_for(
                        lambda n, p: n == "subagent_updated"
                        and isinstance(p, dict)
                        and p.get("id") == sc_side_id
                        and p.get("is_side_chat") is True,
                        timeout=3.0,
                    )
                    if sc_side_id
                    else None
                )
                sc_side_patch_code, _ = http_json(
                    base_url,
                    "PATCH",
                    f"/api/chats/{sc_side_id}",
                    {"title": "Side Before Rewind"},
                )
                sc_send_code, _, sc_send_err = http_sse(
                    base_url,
                    f"/api/chats/{sc_side_id}/send",
                    {"content": "Quick /btw SSE rewind check", "reasoning": "off"},
                    timeout=10.0,
                )
                pre_rw_idx = len(sync_sub.snapshot())
                sc_rw_code, _ = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{sc_side_id}/rewind",
                    {"message_seq": 1},
                )
                ev_side_rewound = None
                if sc_side_id:
                    rw_deadline = time.monotonic() + 3.0
                    while time.monotonic() < rw_deadline:
                        ev_side_rewound = next(
                            (
                                (n, p)
                                for n, p in sync_sub.snapshot()[pre_rw_idx:]
                                if n == "subagent_updated"
                                and isinstance(p, dict)
                                and p.get("id") == sc_side_id
                                and p.get("title") == ""
                                and p.get("context_tokens") == 0
                            ),
                            None,
                        )
                        if ev_side_rewound is not None:
                            break
                        time.sleep(0.02)

                sc_del_code, _ = http_json(base_url, "DELETE", f"/api/chats/{sc_root_id}")
                ev_chat_deleted = (
                    sync_sub.wait_for(
                        lambda n, p: n == "chat_deleted"
                        and isinstance(p, dict)
                        and p.get("id") == sc_root_id,
                        timeout=3.0,
                    )
                    if sc_root_id
                    else None
                )
                logger.check(
                    "GET /api/events broadcasts chat_created, chat_updated, subagent_updated (side-chat create/rewind), and chat_deleted",
                    sync_connected
                    and sync_ready is not None
                    and sc_root_code == 201
                    and ev_chat_created is not None
                    and sc_patch_code == 200
                    and ev_chat_updated is not None
                    and sc_side_code == 201
                    and ev_side_created is not None
                    and sc_side_patch_code == 200
                    and sc_send_code == 200
                    and sc_send_err is None
                    and sc_rw_code == 200
                    and ev_side_rewound is not None
                    and sc_del_code == 200
                    and ev_chat_deleted is not None,
                    f"conn={sync_connected} created={ev_chat_created is not None} updated={ev_chat_updated is not None} side_cr={ev_side_created is not None} send={sc_send_code}/{sc_send_err} rw={sc_rw_code} side_rw={ev_side_rewound is not None} del={sc_del_code} ev_del={ev_chat_deleted is not None}",
                )
            finally:
                sync_sub.stop()

            # 10c. Selective /api/events?selective=1 + PUT /api/events/watch + 16ms delta coalescing
            logger.info("\n=== Selective SSE Watch, Delta Coalescing & Lazy Payloads ===")
            _, sel_chat_a = http_json(base_url, "POST", "/api/chats", {})
            _, sel_chat_b = http_json(base_url, "POST", "/api/chats", {})
            sel_chat_a_id = sel_chat_a["id"]
            sel_chat_b_id = sel_chat_b["id"]
            http_json(base_url, "PATCH", f"/api/chats/{sel_chat_a_id}", {"reasoning": "medium"})
            http_json(base_url, "PATCH", f"/api/chats/{sel_chat_b_id}", {"reasoning": "medium"})

            sel_sub = GlobalEventsSubscriber(
                base_url, path=f"/api/events?selective=1&watch={sel_chat_a_id}"
            )
            try:
                sel_connected = sel_sub.start(timeout=5.0)
                sel_sync = sel_sub.wait_for(
                    lambda n, p: n == "active_turns_sync" and isinstance(p, dict),
                    timeout=4.0,
                )
                sub_id = sel_sync[1].get("subscriber_id") if sel_sync else None
                logger.check(
                    "selective /api/events emits subscriber_id in active_turns_sync",
                    sel_connected
                    and sel_sync is not None
                    and isinstance(sub_id, str)
                    and len(sub_id) > 0,
                    f"conn={sel_connected} sync={sel_sync}",
                )

                def _run_sel_turn(cid: str, tag: str, out_box: list) -> None:
                    res = http_sse(
                        base_url,
                        f"/api/chats/{cid}/send",
                        {
                            "content": "[CASE:SELECTIVE_BURST] "
                            + json.dumps({"tag": tag, "delay_s": 0.04}),
                            "reasoning": "medium",
                        },
                        timeout=20.0,
                    )
                    out_box.append(res)

                res_a: list = []
                res_b: list = []
                t_a = threading.Thread(
                    target=_run_sel_turn, args=(sel_chat_a_id, "SEL_A", res_a), daemon=True
                )
                t_b = threading.Thread(
                    target=_run_sel_turn, args=(sel_chat_b_id, "SEL_B", res_b), daemon=True
                )
                t_a.start()
                t_b.start()
                t_a.join(timeout=25.0)
                t_b.join(timeout=25.0)

                done_a_ev = sel_sub.wait_for(
                    lambda n, p: n == "turn_event"
                    and isinstance(p, dict)
                    and p.get("chat_id") == sel_chat_a_id
                    and p.get("event") == "done",
                    timeout=5.0,
                )
                done_b_ev = sel_sub.wait_for(
                    lambda n, p: n == "turn_event"
                    and isinstance(p, dict)
                    and p.get("chat_id") == sel_chat_b_id
                    and p.get("event") == "done",
                    timeout=5.0,
                )
                evs_1 = sel_sub.snapshot()
                a_evs = [
                    p
                    for n, p in evs_1
                    if n == "turn_event"
                    and isinstance(p, dict)
                    and p.get("chat_id") == sel_chat_a_id
                ]
                b_evs = [
                    p
                    for n, p in evs_1
                    if n == "turn_event"
                    and isinstance(p, dict)
                    and p.get("chat_id") == sel_chat_b_id
                ]

                b_forbidden = [
                    p.get("event")
                    for p in b_evs
                    if p.get("event")
                    in ("thinking", "content", "tool_call_start", "tool_call_result")
                ]
                b_done_evs = [p for p in b_evs if p.get("event") == "done"]
                b_done_data = (
                    b_done_evs[0].get("data", {})
                    if b_done_evs and isinstance(b_done_evs[0].get("data"), dict)
                    else {}
                )
                logger.check(
                    "selective SSE drops unwatched deltas/tools and emits unwatched done with message=None",
                    len(res_b) == 1
                    and res_b[0][0] == 200
                    and res_b[0][2] is None
                    and done_b_ev is not None
                    and len(b_forbidden) == 0
                    and len(b_done_evs) == 1
                    and b_done_data.get("unwatched") is True
                    and "message" in b_done_data
                    and b_done_data.get("message") is None,
                    f"forbidden={b_forbidden} done_count={len(b_done_evs)} done_data={b_done_data}",
                )

                a_think_evs = [p for p in a_evs if p.get("event") == "thinking"]
                a_content_evs = [p for p in a_evs if p.get("event") == "content"]
                a_tc_start = [p for p in a_evs if p.get("event") == "tool_call_start"]
                a_tc_res = [p for p in a_evs if p.get("event") == "tool_call_result"]
                a_done_evs = [p for p in a_evs if p.get("event") == "done"]
                a_done_data = (
                    a_done_evs[0].get("data", {})
                    if a_done_evs and isinstance(a_done_evs[0].get("data"), dict)
                    else {}
                )
                a_think_joined = "".join(
                    str(p.get("data", {}).get("delta", "")) for p in a_think_evs
                )
                a_content_joined = "".join(
                    str(p.get("data", {}).get("delta", "")) for p in a_content_evs
                )
                expected_a_think = "".join(f"SEL_A_T{i}|" for i in range(12))
                expected_a_content = "".join(f"SEL_A_C{i}|" for i in range(12)) + "DONE_SEL_A"
                a_seqs = [p.get("seq") for p in a_evs]
                a_seq_strict = len(a_seqs) >= 5 and all(
                    isinstance(a_seqs[i], int) and a_seqs[i] < a_seqs[i + 1]
                    for i in range(len(a_seqs) - 1)
                )
                logger.check(
                    "selective SSE coalesces 16ms deltas and preserves full watched turn_events in strict order",
                    len(res_a) == 1
                    and res_a[0][0] == 200
                    and res_a[0][2] is None
                    and done_a_ev is not None
                    and 1 <= len(a_think_evs) < 12
                    and 1 <= len(a_content_evs) < 13
                    and a_think_joined == expected_a_think
                    and a_content_joined == expected_a_content
                    and len(a_tc_start) >= 1
                    and len(a_tc_res) >= 1
                    and len(a_done_evs) == 1
                    and isinstance(a_done_data.get("message"), dict)
                    and a_done_data.get("unwatched") is not True
                    and a_seq_strict
                    and a_evs[-1].get("event") == "done",
                    f"think_n={len(a_think_evs)} content_n={len(a_content_evs)} tc=({len(a_tc_start)},{len(a_tc_res)}) seq_ok={a_seq_strict} last={a_evs[-1].get('event') if a_evs else None}",
                )

                # Test PUT /api/events/watch 404 on unknown subscriber_id and live switch from chatA -> chatB
                w404_code, _ = http_json(
                    base_url,
                    "PUT",
                    "/api/events/watch",
                    {
                        "subscriber_id": "00000000-0000-0000-0000-000000000000",
                        "chat_ids": [sel_chat_a_id],
                    },
                )
                w_code, w_body = http_json(
                    base_url,
                    "PUT",
                    "/api/events/watch",
                    {"subscriber_id": str(sub_id), "chat_ids": [sel_chat_b_id]},
                )
                after_switch_idx = len(sel_sub.snapshot())

                res_a2: list = []
                res_b2: list = []
                t_a2 = threading.Thread(
                    target=_run_sel_turn, args=(sel_chat_a_id, "SW_A", res_a2), daemon=True
                )
                t_b2 = threading.Thread(
                    target=_run_sel_turn, args=(sel_chat_b_id, "SW_B", res_b2), daemon=True
                )
                t_a2.start()
                t_b2.start()
                t_a2.join(timeout=25.0)
                t_b2.join(timeout=25.0)

                sw_deadline = time.monotonic() + 5.0
                sw_done_a = None
                sw_done_b = None
                while time.monotonic() < sw_deadline:
                    slice_evs = sel_sub.snapshot()[after_switch_idx:]
                    sw_done_a = next(
                        (
                            p
                            for n, p in slice_evs
                            if n == "turn_event"
                            and isinstance(p, dict)
                            and p.get("chat_id") == sel_chat_a_id
                            and p.get("event") == "done"
                        ),
                        None,
                    )
                    sw_done_b = next(
                        (
                            p
                            for n, p in slice_evs
                            if n == "turn_event"
                            and isinstance(p, dict)
                            and p.get("chat_id") == sel_chat_b_id
                            and p.get("event") == "done"
                        ),
                        None,
                    )
                    if sw_done_a is not None and sw_done_b is not None:
                        break
                    time.sleep(0.02)

                evs_2 = sel_sub.snapshot()[after_switch_idx:]
                a2_evs = [
                    p
                    for n, p in evs_2
                    if n == "turn_event"
                    and isinstance(p, dict)
                    and p.get("chat_id") == sel_chat_a_id
                ]
                b2_evs = [
                    p
                    for n, p in evs_2
                    if n == "turn_event"
                    and isinstance(p, dict)
                    and p.get("chat_id") == sel_chat_b_id
                ]
                a2_forbidden = [
                    p.get("event")
                    for p in a2_evs
                    if p.get("event")
                    in ("thinking", "content", "tool_call_start", "tool_call_result")
                ]
                b2_content = "".join(
                    str(p.get("data", {}).get("delta", ""))
                    for p in b2_evs
                    if p.get("event") == "content"
                )
                logger.check(
                    "PUT /api/events/watch switches watched chat live and returns 404 for unknown subscriber_id",
                    w404_code == 404
                    and w_code == 200
                    and isinstance(w_body, dict)
                    and isinstance(w_body.get("live_turns"), list)
                    and sw_done_a is not None
                    and sw_done_b is not None
                    and len(a2_forbidden) == 0
                    and sw_done_a.get("data", {}).get("unwatched") is True
                    and sw_done_a.get("data", {}).get("message") is None
                    and "DONE_SW_B" in b2_content
                    and isinstance(sw_done_b.get("data", {}).get("message"), dict),
                    f"w404={w404_code} w_code={w_code} a2_forbidden={a2_forbidden} b2_has_done={'DONE_SW_B' in b2_content}",
                )
            finally:
                sel_sub.stop()

            # 10d. Lazy Tool Call Outputs (?compact_tools=1 + /tool-calls/:call_id) & /subagents?compact=1
            large_tool_file = os.path.join(tmpdir, "large_tool_payload.txt")
            large_lines = [f"TOOL_ROW_{idx:03d}_" + ("Z" * 52) for idx in range(100)]
            large_lines.append("LARGE_TOOL_END_MARKER")
            with open(large_tool_file, "w", encoding="utf-8") as ltf:
                ltf.write("\n".join(large_lines))

            _, lazy_chat = http_json(base_url, "POST", "/api/chats", {})
            lazy_chat_id = lazy_chat["id"]
            lazy_script = {
                "steps": [
                    [{"name": "Read_File", "args": {"path": large_tool_file}}]
                ],
                "reply": "Read large file complete.",
            }
            lz_send_code, _, lz_send_err = http_sse(
                base_url,
                f"/api/chats/{lazy_chat_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(lazy_script)},
                timeout=20.0,
            )

            full_get_code, full_chat = http_json(base_url, "GET", f"/api/chats/{lazy_chat_id}")
            compact_get_code, compact_chat = http_json(
                base_url, "GET", f"/api/chats/{lazy_chat_id}?compact_tools=1"
            )

            def _find_tool_block(chat_payload: dict | list | None):
                if not isinstance(chat_payload, dict):
                    return None, None
                for msg in chat_payload.get("messages", []):
                    for blk in msg.get("blocks", []):
                        if isinstance(blk, dict) and blk.get("type") == "tool_call":
                            return msg.get("id"), blk
                return None, None

            full_msg_id, full_blk = _find_tool_block(full_chat)
            compact_msg_id, compact_blk = _find_tool_block(compact_chat)
            full_res_str = str(full_blk.get("result", "")) if full_blk else ""
            compact_res_str = str(compact_blk.get("result", "")) if compact_blk else ""
            call_id = full_blk.get("id") if full_blk else ""

            tc_det_code, tc_det_body = (
                http_json(
                    base_url,
                    "GET",
                    f"/api/chats/{lazy_chat_id}/messages/{full_msg_id}/tool-calls/{call_id}",
                )
                if full_msg_id and call_id
                else (0, None)
            )
            tc_404_code, _ = (
                http_json(
                    base_url,
                    "GET",
                    f"/api/chats/{lazy_chat_id}/messages/{full_msg_id}/tool-calls/nonexistent_call_999",
                )
                if full_msg_id
                else (0, None)
            )

            logger.check(
                "GET /api/chats/:id?compact_tools=1 truncates >4KB tool output and /tool-calls/:call_id fetches exact full payload (+404)",
                lz_send_code == 200
                and lz_send_err is None
                and full_get_code == 200
                and compact_get_code == 200
                and full_blk is not None
                and compact_blk is not None
                and len(full_res_str.encode("utf-8")) > 5000
                and "LARGE_TOOL_END_MARKER" in full_res_str
                and full_blk.get("truncated") is not True
                and len(compact_res_str.encode("utf-8")) < 1500
                and compact_blk.get("truncated") is True
                and compact_res_str.endswith("\n\u2026 [truncated]")
                and tc_det_code == 200
                and isinstance(tc_det_body, dict)
                and tc_det_body.get("id") == call_id
                and tc_det_body.get("arguments") == full_blk.get("arguments")
                and tc_det_body.get("result") == full_res_str
                and tc_404_code == 404,
                f"full_bytes={len(full_res_str.encode('utf-8'))} compact_bytes={len(compact_res_str.encode('utf-8'))} trunc={compact_blk.get('truncated') if compact_blk else None} det={tc_det_code} tc404={tc_404_code}",
            )

            # Subagents ?compact=1 truncates long UTF-8 Cyrillic agent messages (>200 bytes) cleanly at char boundaries
            long_cyrillic_msg = (
                "x" + ("\u0410\u0411\u0412\u0413\u0414\u0415\u0416\u0417" * 16) + "_UTF8_END"
            )
            _, swarm_opt_chat = http_json(base_url, "POST", "/api/chats", {})
            swarm_opt_id = swarm_opt_chat["id"]
            swarm_opt_script = {
                "steps": [
                    [
                        {
                            "name": "Spawn_Subagent",
                            "args": {
                                "name": "utf8worker",
                                "task": "Stand by for UTF-8 compact check.",
                                "wait": True,
                            },
                        }
                    ],
                    [
                        {
                            "name": "Send_Agent_Message",
                            "args": {
                                "to": "@utf8worker",
                                "message": long_cyrillic_msg,
                                "wait": True,
                            },
                        }
                    ],
                ],
                "reply": "UTF8 swarm message sent.",
            }
            sw_opt_code, _, sw_opt_err = http_sse(
                base_url,
                f"/api/chats/{swarm_opt_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(swarm_opt_script)},
                timeout=25.0,
            )
            sub_full_code, sub_full_body = http_json(
                base_url, "GET", f"/api/chats/{swarm_opt_id}/subagents"
            )
            sub_cmp_code, sub_cmp_body = http_json(
                base_url, "GET", f"/api/chats/{swarm_opt_id}/subagents?compact=1"
            )
            full_amsg = next(
                (
                    m
                    for m in (sub_full_body.get("messages", []) if isinstance(sub_full_body, dict) else [])
                    if "_UTF8_END" in str(m.get("content", ""))
                ),
                None,
            )
            cmp_amsg = (
                next(
                    (
                        m
                        for m in (sub_cmp_body.get("messages", []) if isinstance(sub_cmp_body, dict) else [])
                        if m.get("id") == full_amsg.get("id")
                    ),
                    None,
                )
                if full_amsg
                else None
            )
            cmp_text = str(cmp_amsg.get("content", "")) if cmp_amsg else ""
            cmp_valid_utf8 = False
            if cmp_amsg is not None and cmp_text.endswith("\u2026") and "\ufffd" not in cmp_text:
                try:
                    cmp_bytes = cmp_text.encode("utf-8")
                    cmp_valid_utf8 = (
                        len(cmp_bytes) <= 163
                        and long_cyrillic_msg.startswith(cmp_text[:-1])
                        and len(cmp_text) < len(long_cyrillic_msg)
                    )
                except UnicodeEncodeError:
                    cmp_valid_utf8 = False
            logger.check(
                "GET /api/chats/:id/subagents?compact=1 truncates >200B Cyrillic agent messages without broken UTF-8",
                sw_opt_code == 200
                and sw_opt_err is None
                and sub_full_code == 200
                and sub_cmp_code == 200
                and full_amsg is not None
                and full_amsg.get("content") == long_cyrillic_msg
                and len(long_cyrillic_msg.encode("utf-8")) > 200
                and cmp_amsg is not None
                and cmp_valid_utf8,
                f"sw_code={sw_opt_code} full_found={full_amsg is not None} cmp_bytes={len(cmp_text.encode('utf-8')) if cmp_amsg else -1} valid_utf8={cmp_valid_utf8}",
            )

            # 10f. Chat Tasks CRUD, SSE Sync, Manage_Tasks, Auto-Verification Wakeup & Manual Stop Suppression
            logger.info("\n=== Chat Tasks, Auto-Verification Wakeup & Manual Stop Suppression ===")
            task_sse_sub = GlobalEventsSubscriber(base_url)
            try:
                task_sse_sub.start(timeout=5.0)
                task_sse_sub.wait_for(
                    lambda n, p: n == "active_turns_sync" and isinstance(p, dict),
                    timeout=3.0,
                )

                _, tcrud_chat = http_json(base_url, "POST", "/api/chats", {})
                tcrud_id = tcrud_chat["id"]
                t1_code, t1_obj = http_json(
                    base_url, "POST", f"/api/chats/{tcrud_id}/tasks", {"content": "Write migration"}
                )
                t2_code, t2_obj = http_json(
                    base_url, "POST", f"/api/chats/{tcrud_id}/tasks", {"content": "Run full suite"}
                )
                t_list_code, t_list = http_json(base_url, "GET", f"/api/chats/{tcrud_id}/tasks")
                t1_patch_code, t1_patched = http_json(
                    base_url,
                    "PATCH",
                    f"/api/chats/{tcrud_id}/tasks/{t1_obj['id']}",
                    {"content": "Write SQLite migration", "completed": True},
                )
                t_clear_code, t_cleared = http_json(
                    base_url, "POST", f"/api/chats/{tcrud_id}/tasks/clear-completed", {}
                )
                _, t_after_clear = http_json(base_url, "GET", f"/api/chats/{tcrud_id}/tasks")
                t2_del_code, t2_del = http_json(
                    base_url, "DELETE", f"/api/chats/{tcrud_id}/tasks/{t2_obj['id']}"
                )
                _, t_after_del = http_json(base_url, "GET", f"/api/chats/{tcrud_id}/tasks")
                sse_task_ev = task_sse_sub.wait_for(
                    lambda n, p: n == "chat_tasks_updated"
                    and isinstance(p, dict)
                    and p.get("chat_id") == tcrud_id
                    and p.get("tasks") == [],
                    timeout=3.0,
                )
                logger.check(
                    "chat_tasks_rest_crud_and_sse: POST/GET/PATCH/clear-completed/DELETE and chat_tasks_updated SSE work cleanly",
                    t1_code == 201
                    and t2_code == 201
                    and t_list_code == 200
                    and len(t_list) == 2
                    and t1_patch_code == 200
                    and t1_patched.get("completed") is True
                    and t1_patched.get("content") == "Write SQLite migration"
                    and t_clear_code == 200
                    and t_cleared.get("removed") == 1
                    and len(t_after_clear) == 1
                    and t_after_clear[0]["id"] == t2_obj["id"]
                    and t2_del_code == 200
                    and t2_del.get("deleted") is True
                    and t_after_del == []
                    and sse_task_ev is not None,
                    f"codes=({t1_code},{t2_code},{t_list_code},{t1_patch_code},{t_clear_code},{t2_del_code}) sse={sse_task_ev is not None}",
                )
            finally:
                task_sse_sub.stop()

            # Multi-turn auto-wakeup loop until all tasks are completed (completes immediately as verified without extra Final Verification turn)
            _, tloop_chat = http_json(base_url, "POST", "/api/chats", {})
            tloop_id = tloop_chat["id"]
            http_json(base_url, "POST", f"/api/chats/{tloop_id}/tasks", {"content": "[TASK_VERIFY_MULTI_1]"})
            http_json(base_url, "POST", f"/api/chats/{tloop_id}/tasks", {"content": "[TASK_VERIFY_MULTI_2]"})
            tl_code, _, tl_err = http_sse(
                base_url,
                f"/api/chats/{tloop_id}/send",
                {"content": "[CASE:TASK_AUTO_VERIFY_LOOP] Implement and verify tasks"},
                timeout=20.0,
            )
            tloop_done = False
            tloop_deadline = time.perf_counter() + 10.0
            tloop_msgs = []
            while time.perf_counter() < tloop_deadline:
                _, tl_det = http_json(base_url, "GET", f"/api/chats/{tloop_id}")
                tl_status = str(tl_det.get("chat", {}).get("status", "")) if isinstance(tl_det, dict) else ""
                tloop_msgs = tl_det.get("messages", []) if isinstance(tl_det, dict) else []
                if tl_status == "idle" and any(
                    m.get("role") == "assistant" and "ALL_TASKS_VERIFIED_DONE" in str(m.get("content", ""))
                    for m in tloop_msgs
                ):
                    tloop_done = True
                    break
                time.sleep(0.12)
            time.sleep(0.35)
            _, tloop_tasks = http_json(base_url, "GET", f"/api/chats/{tloop_id}/tasks")
            _, tloop_state = http_json(base_url, "GET", f"/api/chats/{tloop_id}/tasks/state")
            _, tloop_det_final = http_json(base_url, "GET", f"/api/chats/{tloop_id}")
            tloop_msgs_final = tloop_det_final.get("messages", []) if isinstance(tloop_det_final, dict) else []
            tloop_saw_partial = any(
                m.get("role") == "assistant" and "PARTIAL_VERIFY_1_DONE" in str(m.get("content", ""))
                for m in tloop_msgs_final
            )
            logger.check(
                "task_verification_wakes_agent_until_all_tasks_completed: Manage_Tasks + repeated wakeups complete 3/3 directly into verified without extra Final Verification turn",
                tl_code == 200
                and tl_err is None
                and tloop_done
                and tloop_saw_partial
                and isinstance(tloop_tasks, list)
                and len(tloop_tasks) == 3
                and all(t.get("completed") is True for t in tloop_tasks)
                and isinstance(tloop_state, dict)
                and tloop_state.get("phase") == "verified"
                and tloop_state.get("verify_status") == "passed"
                and len(tloop_msgs_final) == len(tloop_msgs),
                f"done={tloop_done} partial={tloop_saw_partial} state={tloop_state} tasks={[(t.get('content'), t.get('completed')) for t in (tloop_tasks or [])]} msgs={len(tloop_msgs_final)}",
            )

            # Strict user rule: Manual Stop NEVER triggers TaskVerification wakeup (neither mid-turn nor mid-wakeup)
            _, tstop_chat = http_json(base_url, "POST", "/api/chats", {})
            tstop_id = tstop_chat["id"]
            http_json(
                base_url, "POST", f"/api/chats/{tstop_id}/tasks", {"content": "Must NOT wake after manual Stop"}
            )
            tstop_holder: dict = {}

            def _run_slow_turn_for_stop() -> None:
                c, evs, err = http_sse(
                    base_url,
                    f"/api/chats/{tstop_id}/send",
                    {"content": "[CASE:SLOW_STOP] Work slowly while task is open"},
                    timeout=15.0,
                )
                tstop_holder["code"] = c
                tstop_holder["events"] = evs
                tstop_holder["err"] = err

            tstop_thread = threading.Thread(target=_run_slow_turn_for_stop, daemon=True)
            tstop_thread.start()
            tstop_wait_deadline = time.perf_counter() + 4.0
            while time.perf_counter() < tstop_wait_deadline:
                _, ts_det = http_json(base_url, "GET", f"/api/chats/{tstop_id}")
                if isinstance(ts_det, dict) and ts_det.get("chat", {}).get("status") == "generating":
                    break
                time.sleep(0.05)
            time.sleep(0.12)
            ts_stop_code, _ = http_json(base_url, "POST", f"/api/chats/{tstop_id}/stop", {})
            tstop_thread.join(timeout=6.0)
            time.sleep(0.65)
            _, ts_after = http_json(base_url, "GET", f"/api/chats/{tstop_id}")
            _, ts_tasks_after = http_json(base_url, "GET", f"/api/chats/{tstop_id}/tasks")
            _, ts_state_after = http_json(base_url, "GET", f"/api/chats/{tstop_id}/tasks/state")
            ts_msgs_after = ts_after.get("messages", []) if isinstance(ts_after, dict) else []
            ts_woke_unexpectedly = any(
                "[Task Verification]" in json.dumps(m, ensure_ascii=False) for m in ts_msgs_after
            )

            # Also verify manual Stop during an already-running TaskVerification wakeup turn suppresses re-waking,
            # and sending a new user message later clears manually_stopped and resumes verification cleanly.
            _, twstop_chat = http_json(base_url, "POST", "/api/chats", {})
            twstop_id = twstop_chat["id"]
            _, tw_task_obj = http_json(
                base_url, "POST", f"/api/chats/{twstop_id}/tasks", {"content": "[TASK_SLOW_WAKEUP_STOP]"}
            )
            http_sse(
                base_url,
                f"/api/chats/{twstop_id}/send",
                {"content": "Quick turn before slow wakeup"},
                timeout=15.0,
            )
            # Wait for the TaskVerification wakeup turn to enter generating
            tw_entered_gen = False
            tw_gen_deadline = time.perf_counter() + 4.0
            while time.perf_counter() < tw_gen_deadline:
                _, tw_det = http_json(base_url, "GET", f"/api/chats/{twstop_id}")
                if isinstance(tw_det, dict) and tw_det.get("chat", {}).get("status") == "generating":
                    tw_entered_gen = True
                    break
                time.sleep(0.05)
            time.sleep(0.12)
            tw_stop_code, _ = http_json(base_url, "POST", f"/api/chats/{twstop_id}/stop", {})
            time.sleep(0.65)
            _, tw_after_stop = http_json(base_url, "GET", f"/api/chats/{twstop_id}")
            tw_status_after_stop = (
                str(tw_after_stop.get("chat", {}).get("status", "")) if isinstance(tw_after_stop, dict) else ""
            )
            tw_msg_count_after_stop = len(tw_after_stop.get("messages", [])) if isinstance(tw_after_stop, dict) else -1
            time.sleep(0.45)
            _, tw_after_stop_2 = http_json(base_url, "GET", f"/api/chats/{twstop_id}")
            tw_msg_count_after_stop_2 = (
                len(tw_after_stop_2.get("messages", [])) if isinstance(tw_after_stop_2, dict) else -2
            )

            # Rename task to remove slow marker, send a fresh user message -> verification resumes & completes!
            http_json(
                base_url,
                "PATCH",
                f"/api/chats/{twstop_id}/tasks/{tw_task_obj['id']}",
                {"content": "Resume verification after fresh user turn"},
            )
            http_sse(
                base_url,
                f"/api/chats/{twstop_id}/send",
                {"content": "Continue work now"},
                timeout=15.0,
            )
            tw_resumed_ok = False
            tw_res_deadline = time.perf_counter() + 8.0
            while time.perf_counter() < tw_res_deadline:
                _, tw_res_tasks = http_json(base_url, "GET", f"/api/chats/{twstop_id}/tasks")
                _, tw_res_state = http_json(base_url, "GET", f"/api/chats/{twstop_id}/tasks/state")
                _, tw_res_det = http_json(base_url, "GET", f"/api/chats/{twstop_id}")
                if (
                    isinstance(tw_res_tasks, list)
                    and len(tw_res_tasks) == 1
                    and tw_res_tasks[0].get("completed") is True
                    and isinstance(tw_res_state, dict)
                    and tw_res_state.get("phase") == "verified"
                    and isinstance(tw_res_det, dict)
                    and tw_res_det.get("chat", {}).get("status") == "idle"
                ):
                    tw_resumed_ok = True
                    break
                time.sleep(0.12)

            logger.check(
                "manual_stop_never_triggers_task_wakeup_and_resumes_on_next_user_message",
                ts_stop_code == 200
                and ts_after.get("chat", {}).get("status") == "idle"
                and isinstance(ts_tasks_after, list)
                and ts_tasks_after[0].get("completed") is False
                and isinstance(ts_state_after, dict)
                and ts_state_after.get("phase") == "stopped"
                and not ts_woke_unexpectedly
                and tw_entered_gen
                and tw_stop_code == 200
                and tw_status_after_stop == "idle"
                and tw_msg_count_after_stop == tw_msg_count_after_stop_2
                and tw_resumed_ok,
                f"ts_stop={ts_stop_code} ts_state={ts_state_after} ts_woke={ts_woke_unexpectedly} tw_entered={tw_entered_gen} tw_status={tw_status_after_stop} counts=({tw_msg_count_after_stop},{tw_msg_count_after_stop_2}) resumed={tw_resumed_ok}",
            )

            # Autopilot Test A: Final verification pass 1 reopens ONLY the broken item (no cascade) -> fix -> pass 2 verified
            reopen_sse_sub = GlobalEventsSubscriber(base_url)
            try:
                reopen_sse_sub.start(timeout=5.0)
                reopen_sse_sub.wait_for(
                    lambda n, p: n == "active_turns_sync" and isinstance(p, dict),
                    timeout=3.0,
                )
                _, treopen_chat = http_json(base_url, "POST", "/api/chats", {})
                treopen_id = treopen_chat["id"]
                http_json(base_url, "POST", f"/api/chats/{treopen_id}/tasks", {"content": "[TASK_KEEP_DONE_1]"})
                http_json(base_url, "POST", f"/api/chats/{treopen_id}/tasks", {"content": "[TASK_VERIFY_REOPEN_TARGET]"})
                http_json(base_url, "POST", f"/api/chats/{treopen_id}/tasks", {"content": "[TASK_KEEP_DONE_3]"})
                http_sse(
                    base_url,
                    f"/api/chats/{treopen_id}/send",
                    {"content": "Work through all 3 tasks"},
                    timeout=20.0,
                )

                reopened_ev = reopen_sse_sub.wait_for(
                    lambda n, p: n == "chat_tasks_updated"
                    and isinstance(p, dict)
                    and p.get("chat_id") == treopen_id
                    and isinstance(p.get("state"), dict)
                    and p["state"].get("phase") == "reopened",
                    timeout=10.0,
                )
                reopened_non_cascade_ok = False
                reopened_payload = (
                    reopened_ev[1]
                    if isinstance(reopened_ev, tuple) and len(reopened_ev) == 2
                    else reopened_ev
                )
                if isinstance(reopened_payload, dict):
                    ev_tasks = reopened_payload.get("tasks", [])
                    by_name = {t.get("content"): t for t in ev_tasks if isinstance(t, dict)}
                    t1 = by_name.get("[TASK_KEEP_DONE_1]", {})
                    t2 = by_name.get("[TASK_VERIFY_REOPEN_TARGET]", {})
                    t3 = by_name.get("[TASK_KEEP_DONE_3]", {})
                    reopened_non_cascade_ok = (
                        t1.get("completed") is True
                        and t1.get("reopened") is False
                        and t3.get("completed") is True
                        and t3.get("reopened") is False
                        and t2.get("completed") is False
                        and t2.get("reopened") is True
                        and "Edge case failed on pass 1" in str(t2.get("reopen_note") or "")
                    )

                treopen_verified = False
                treopen_final_state = None
                treopen_final_tasks = None
                treopen_deadline = time.perf_counter() + 12.0
                while time.perf_counter() < treopen_deadline:
                    _, treopen_det = http_json(base_url, "GET", f"/api/chats/{treopen_id}")
                    _, treopen_final_state = http_json(base_url, "GET", f"/api/chats/{treopen_id}/tasks/state")
                    _, treopen_final_tasks = http_json(base_url, "GET", f"/api/chats/{treopen_id}/tasks")
                    if (
                        isinstance(treopen_det, dict)
                        and treopen_det.get("chat", {}).get("status") == "idle"
                        and isinstance(treopen_final_state, dict)
                        and treopen_final_state.get("phase") == "verified"
                        and treopen_final_state.get("verify_status") == "passed"
                        and isinstance(treopen_final_tasks, list)
                        and all(t.get("completed") is True for t in treopen_final_tasks)
                    ):
                        treopen_verified = True
                        break
                    time.sleep(0.12)

                logger.check(
                    "tasks_reopen_non_cascading_and_auto_wakeup_verified: reopen targets only broken item without cascading, wakeup completes directly to verified",
                    reopened_non_cascade_ok
                    and treopen_verified
                    and isinstance(treopen_final_state, dict)
                    and treopen_final_state.get("verify_status") == "passed"
                    and isinstance(treopen_final_tasks, list)
                    and len(treopen_final_tasks) == 3
                    and all(
                        t.get("completed") is True
                        and t.get("reopened") is False
                        and t.get("reopen_note") is None
                        for t in treopen_final_tasks
                    ),
                    f"non_cascade={reopened_non_cascade_ok} verified={treopen_verified} state={treopen_final_state} tasks={treopen_final_tasks}",
                )
            finally:
                reopen_sse_sub.stop()

            # Autopilot Test B: Rewind restores exact tasks + sanitized state snapshot and emits SSE
            rewind_sse_sub = GlobalEventsSubscriber(base_url)
            try:
                rewind_sse_sub.start(timeout=5.0)
                rewind_sse_sub.wait_for(
                    lambda n, p: n == "active_turns_sync" and isinstance(p, dict),
                    timeout=3.0,
                )
                _, trw_chat = http_json(base_url, "POST", "/api/chats", {})
                trw_id = trw_chat["id"]
                _, trw_t1 = http_json(base_url, "POST", f"/api/chats/{trw_id}/tasks", {"content": "[REWIND_TASK_1]"})
                http_sse(
                    base_url,
                    f"/api/chats/{trw_id}/send",
                    {"content": "[CASE:TASK_WAIT_COUNTDOWN_GATING] [STEP:REWIND_T1] Save snapshot before turn 1"},
                    timeout=15.0,
                )
                _, trw_det_1 = http_json(base_url, "GET", f"/api/chats/{trw_id}")
                trw_user_seqs = [
                    m.get("seq")
                    for m in (trw_det_1.get("messages", []) if isinstance(trw_det_1, dict) else [])
                    if m.get("role") == "user"
                ]
                trw_seq_1 = trw_user_seqs[0] if trw_user_seqs else 1

                # Mutate tasks & advance to verified on turn 2
                http_json(
                    base_url,
                    "PATCH",
                    f"/api/chats/{trw_id}/tasks/{trw_t1['id']}",
                    {"completed": True},
                )
                http_json(base_url, "POST", f"/api/chats/{trw_id}/tasks", {"content": "[REWIND_TASK_2]"})
                http_sse(
                    base_url,
                    f"/api/chats/{trw_id}/send",
                    {"content": "Finish turn 2 and verify"},
                    timeout=15.0,
                )
                trw_t2_verified = False
                trw_deadline = time.perf_counter() + 10.0
                while time.perf_counter() < trw_deadline:
                    _, trw_st2 = http_json(base_url, "GET", f"/api/chats/{trw_id}/tasks/state")
                    _, trw_det2 = http_json(base_url, "GET", f"/api/chats/{trw_id}")
                    if (
                        isinstance(trw_st2, dict)
                        and trw_st2.get("phase") == "verified"
                        and isinstance(trw_det2, dict)
                        and trw_det2.get("chat", {}).get("status") == "idle"
                    ):
                        trw_t2_verified = True
                        break
                    time.sleep(0.12)

                # Rewind to seq 1 -> must restore ONLY [REWIND_TASK_1] open + clean ready state
                trw_rw_code, _ = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{trw_id}/rewind",
                    {"message_seq": trw_seq_1},
                )
                trw_sse_ev = rewind_sse_sub.wait_for(
                    lambda n, p: n == "chat_tasks_updated"
                    and isinstance(p, dict)
                    and p.get("chat_id") == trw_id
                    and isinstance(p.get("tasks"), list)
                    and len(p["tasks"]) == 1
                    and p["tasks"][0].get("content") == "[REWIND_TASK_1]"
                    and p["tasks"][0].get("completed") is False,
                    timeout=4.0,
                )
                _, trw_tasks_restored = http_json(base_url, "GET", f"/api/chats/{trw_id}/tasks")
                _, trw_state_restored = http_json(base_url, "GET", f"/api/chats/{trw_id}/tasks/state")
                logger.check(
                    "tasks_rewind_restores_tasks_and_state: Rewind restores exact pre-turn tasks, sanitizes state, and emits SSE",
                    trw_t2_verified
                    and trw_rw_code == 200
                    and trw_sse_ev is not None
                    and isinstance(trw_tasks_restored, list)
                    and len(trw_tasks_restored) == 1
                    and trw_tasks_restored[0].get("content") == "[REWIND_TASK_1]"
                    and trw_tasks_restored[0].get("completed") is False
                    and isinstance(trw_state_restored, dict)
                    and trw_state_restored.get("phase") == "ready"
                    and trw_state_restored.get("waiting_reason") is None
                    and trw_state_restored.get("waiting_until") is None
                    and trw_state_restored.get("retry_at") is None
                    and trw_state_restored.get("no_progress_wakeups") == 0,
                    f"t2_ver={trw_t2_verified} rw_code={trw_rw_code} sse={trw_sse_ev is not None} tasks={trw_tasks_restored} state={trw_state_restored}",
                )
            finally:
                rewind_sse_sub.stop()

            # Autopilot Test C: Transient 503 auto-retry recovers, Stop cancels 529 retry timer, fatal 401 pauses immediately
            retry_sse_sub = GlobalEventsSubscriber(base_url)
            try:
                retry_sse_sub.start(timeout=5.0)
                retry_sse_sub.wait_for(
                    lambda n, p: n == "active_turns_sync" and isinstance(p, dict),
                    timeout=3.0,
                )
                # C1: Transient HTTP 503 -> retrying -> [Task Recovery] -> verified
                _, tretry_chat = http_json(base_url, "POST", "/api/chats", {})
                tretry_id = tretry_chat["id"]
                http_json(base_url, "POST", f"/api/chats/{tretry_id}/tasks", {"content": "[TASK_RETRY_RECOVER_OK]"})
                http_sse(
                    base_url,
                    f"/api/chats/{tretry_id}/send",
                    {"content": "[CASE:TASK_TRANSIENT_503_RETRY] Trigger 503 recovery"},
                    timeout=20.0,
                )
                saw_retrying_ev = retry_sse_sub.wait_for(
                    lambda n, p: n == "chat_tasks_updated"
                    and isinstance(p, dict)
                    and p.get("chat_id") == tretry_id
                    and isinstance(p.get("state"), dict)
                    and p["state"].get("phase") == "retrying"
                    and bool(p["state"].get("retry_at")),
                    timeout=12.0,
                )
                tretry_verified = False
                tretry_deadline = time.perf_counter() + 12.0
                while time.perf_counter() < tretry_deadline:
                    _, tr_st = http_json(base_url, "GET", f"/api/chats/{tretry_id}/tasks/state")
                    _, tr_det = http_json(base_url, "GET", f"/api/chats/{tretry_id}")
                    if (
                        isinstance(tr_st, dict)
                        and tr_st.get("phase") == "verified"
                        and isinstance(tr_det, dict)
                        and tr_det.get("chat", {}).get("status") == "idle"
                    ):
                        tretry_verified = True
                        break
                    time.sleep(0.12)

                # C2: Transient HTTP 529 -> retrying -> POST /stop cancels retry timer cleanly
                _, trstop_chat = http_json(base_url, "POST", "/api/chats", {})
                trstop_id = trstop_chat["id"]
                http_json(base_url, "POST", f"/api/chats/{trstop_id}/tasks", {"content": "[TASK_RETRY_CANCEL_ON_STOP]"})
                http_sse(
                    base_url,
                    f"/api/chats/{trstop_id}/send",
                    {"content": "[CASE:TASK_RETRY_STOP_CANCEL] Trigger 529 then cancel"},
                    timeout=10.0,
                )
                trstop_saw_retrying = False
                trstop_wait_deadline = time.perf_counter() + 3.0
                while time.perf_counter() < trstop_wait_deadline:
                    _, trs_st = http_json(base_url, "GET", f"/api/chats/{trstop_id}/tasks/state")
                    if isinstance(trs_st, dict) and trs_st.get("phase") == "retrying":
                        trstop_saw_retrying = True
                        break
                    time.sleep(0.03)
                trstop_code, _ = http_json(base_url, "POST", f"/api/chats/{trstop_id}/stop", {})
                time.sleep(0.65)
                _, trstop_state_after = http_json(base_url, "GET", f"/api/chats/{trstop_id}/tasks/state")
                _, trstop_tasks_after = http_json(base_url, "GET", f"/api/chats/{trstop_id}/tasks")

                # C3: Fatal HTTP 401 -> immediate paused/blocked without retry
                _, tfatal_chat = http_json(base_url, "POST", "/api/chats", {})
                tfatal_id = tfatal_chat["id"]
                http_json(base_url, "POST", f"/api/chats/{tfatal_id}/tasks", {"content": "[TASK_FATAL_PAUSE]"})
                http_sse(
                    base_url,
                    f"/api/chats/{tfatal_id}/send",
                    {"content": "[CASE:TASK_FATAL_401_PAUSE] Trigger fatal 401"},
                    timeout=10.0,
                )
                time.sleep(0.55)
                _, tfatal_state = http_json(base_url, "GET", f"/api/chats/{tfatal_id}/tasks/state")

                # C4: Persistent transient 529 -> runs exactly 5 retries (1..5), then pauses cleanly without a 6th retry
                _, texh_chat = http_json(base_url, "POST", "/api/chats", {})
                texh_id = texh_chat["id"]
                http_json(base_url, "POST", f"/api/chats/{texh_id}/tasks", {"content": "[TASK_RETRY_EXHAUST_5]"})
                http_sse(
                    base_url,
                    f"/api/chats/{texh_id}/send",
                    {"content": "[CASE:TASK_RETRY_EXHAUST_5] Fail every retry"},
                    timeout=10.0,
                )
                texh_paused = False
                texh_state = None
                texh_deadline = time.perf_counter() + 8.0
                while time.perf_counter() < texh_deadline:
                    _, texh_state = http_json(base_url, "GET", f"/api/chats/{texh_id}/tasks/state")
                    _, texh_det = http_json(base_url, "GET", f"/api/chats/{texh_id}")
                    if (
                        isinstance(texh_state, dict)
                        and texh_state.get("phase") == "paused"
                        and isinstance(texh_det, dict)
                        and texh_det.get("chat", {}).get("status") == "idle"
                    ):
                        texh_paused = True
                        break
                    time.sleep(0.08)
                time.sleep(0.45)
                _, texh_state_later = http_json(base_url, "GET", f"/api/chats/{texh_id}/tasks/state")
                texh_seen_attempts = sorted(
                    {
                        ev[1]["state"].get("retry_attempt")
                        for ev in retry_sse_sub.snapshot()
                        if ev[0] == "chat_tasks_updated"
                        and isinstance(ev[1], dict)
                        and ev[1].get("chat_id") == texh_id
                        and isinstance(ev[1].get("state"), dict)
                        and ev[1]["state"].get("phase") == "retrying"
                    }
                )

                logger.check(
                    "tasks_transient_error_auto_retry_and_stop_cancel: 503 auto-recovers, Stop cancels retry, 401 pauses immediately, persistent 529 stops after 5 retries",
                    saw_retrying_ev is not None
                    and tretry_verified
                    and trstop_saw_retrying
                    and trstop_code == 200
                    and isinstance(trstop_state_after, dict)
                    and trstop_state_after.get("phase") == "stopped"
                    and trstop_state_after.get("retry_at") is None
                    and isinstance(trstop_tasks_after, list)
                    and trstop_tasks_after[0].get("completed") is False
                    and isinstance(tfatal_state, dict)
                    and tfatal_state.get("phase") == "paused"
                    and tfatal_state.get("verify_status") == "blocked"
                    and tfatal_state.get("retry_at") is None
                    and texh_paused
                    and texh_seen_attempts == [1, 2, 3, 4, 5]
                    and isinstance(texh_state_later, dict)
                    and texh_state_later.get("phase") == "paused"
                    and texh_state_later.get("verify_status") == "blocked"
                    and texh_state_later.get("retry_at") is None,
                    f"c1=(ev={saw_retrying_ev is not None},ver={tretry_verified}) c2=(retrying={trstop_saw_retrying},stop={trstop_code}) c3=(st={tfatal_state}) c4=(paused={texh_paused},attempts={texh_seen_attempts},st={texh_state_later})",
                )
            finally:
                retry_sse_sub.stop()

            # Autopilot Test D: Loop guard pauses after 8 consecutive no-progress auto-wakeups
            _, tlg_chat = http_json(base_url, "POST", "/api/chats", {})
            tlg_id = tlg_chat["id"]
            http_json(base_url, "POST", f"/api/chats/{tlg_id}/tasks", {"content": "[TASK_NO_PROGRESS_LOOP]"})
            http_sse(
                base_url,
                f"/api/chats/{tlg_id}/send",
                {"content": "Initial message with no task progress"},
                timeout=15.0,
            )
            tlg_paused = False
            tlg_state = None
            tlg_msgs_at_pause = 0
            tlg_deadline = time.perf_counter() + 12.0
            while time.perf_counter() < tlg_deadline:
                _, tlg_state = http_json(base_url, "GET", f"/api/chats/{tlg_id}/tasks/state")
                _, tlg_det = http_json(base_url, "GET", f"/api/chats/{tlg_id}")
                if (
                    isinstance(tlg_state, dict)
                    and tlg_state.get("phase") == "paused"
                    and isinstance(tlg_det, dict)
                    and tlg_det.get("chat", {}).get("status") == "idle"
                ):
                    tlg_paused = True
                    tlg_msgs_at_pause = len(tlg_det.get("messages", []))
                    break
                time.sleep(0.12)
            time.sleep(0.55)
            _, tlg_det_later = http_json(base_url, "GET", f"/api/chats/{tlg_id}")
            tlg_msgs_later = len(tlg_det_later.get("messages", [])) if isinstance(tlg_det_later, dict) else -1
            logger.check(
                "tasks_loop_guard_pauses_after_8_no_progress_wakeups: 8 empty wakeups transition to paused/blocked and stop waking",
                tlg_paused
                and isinstance(tlg_state, dict)
                and tlg_state.get("verify_status") == "blocked"
                and tlg_state.get("no_progress_wakeups") == 8
                and tlg_msgs_later == tlg_msgs_at_pause,
                f"paused={tlg_paused} state={tlg_state} msgs=({tlg_msgs_at_pause},{tlg_msgs_later})",
            )

            # Autopilot Test E: Waiting countdown is populated ONLY when a real Schedule_Wakeup timer exists
            _, twcg_chat = http_json(base_url, "POST", "/api/chats", {})
            twcg_id = twcg_chat["id"]
            http_sse(
                base_url,
                f"/api/chats/{twcg_id}/send",
                {"content": "[CASE:TASK_WAIT_COUNTDOWN_GATING] [STEP:WAIT_NO_TIMER]"},
                timeout=15.0,
            )
            _, twcg_st1 = http_json(base_url, "GET", f"/api/chats/{twcg_id}/tasks/state")

            http_sse(
                base_url,
                f"/api/chats/{twcg_id}/send",
                {"content": "[CASE:TASK_WAIT_COUNTDOWN_GATING] [STEP:WAIT_WITH_TIMER]"},
                timeout=15.0,
            )
            _, twcg_st2 = http_json(base_url, "GET", f"/api/chats/{twcg_id}/tasks/state")

            http_sse(
                base_url,
                f"/api/chats/{twcg_id}/send",
                {"content": "[CASE:TASK_WAIT_COUNTDOWN_GATING] [STEP:WAIT_CLEAR_TIMER]"},
                timeout=15.0,
            )
            _, twcg_st3 = http_json(base_url, "GET", f"/api/chats/{twcg_id}/tasks/state")

            logger.check(
                "tasks_waiting_countdown_only_with_real_timer: waiting_until is None without timer, ISO timestamp with timer, None again after cancel",
                isinstance(twcg_st1, dict)
                and twcg_st1.get("phase") == "waiting"
                and twcg_st1.get("waiting_until") is None
                and isinstance(twcg_st2, dict)
                and twcg_st2.get("phase") == "waiting"
                and isinstance(twcg_st2.get("waiting_until"), str)
                and "T" in str(twcg_st2.get("waiting_until"))
                and isinstance(twcg_st3, dict)
                and twcg_st3.get("phase") == "waiting"
                and twcg_st3.get("waiting_until") is None,
                f"st1={twcg_st1} st2={twcg_st2} st3={twcg_st3}",
            )

            # =====================================================================
            # Section J: Tasks Wait Escape Hatch, Wakeup List/Cancel, Loop Guard,
            # System Update/Activity API & /btw Base64 Auto-Title Sanitization
            # =====================================================================
            logger.info(
                "\n=== Section J: Tasks Wait Escape Hatch, Wakeup List/Cancel, Loop Guard, System API & /btw Base64 Sanitize ==="
            )

            # Test 1: tasks_independent_and_wait_escape_hatch
            _, tweh_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            tweh_id = tweh_chat["id"]
            tweh_code, _, tweh_err = http_sse(
                base_url,
                f"/api/chats/{tweh_id}/send",
                {"content": "[CASE:TASKS_WAIT_ESCAPE_HATCH] Add task and set long timer"},
                timeout=20.0,
            )

            # First: verify Tasks STILL wakes agent despite 120s timer, and agent arms Manage_Tasks(wait) + 2s timer
            tweh_armed = False
            tweh_armed_msg_count = 0
            tweh_arm_deadline = time.perf_counter() + 6.0
            while time.perf_counter() < tweh_arm_deadline:
                _, tweh_det = http_json(base_url, "GET", f"/api/chats/{tweh_id}")
                tweh_status = (
                    str(tweh_det.get("chat", {}).get("status", ""))
                    if isinstance(tweh_det, dict)
                    else ""
                )
                tweh_msgs = tweh_det.get("messages", []) if isinstance(tweh_det, dict) else []
                if tweh_status == "idle" and any(
                    m.get("role") == "assistant"
                    and "WAIT_ESCAPE_ARMED" in str(m.get("content", ""))
                    for m in tweh_msgs
                ):
                    tweh_armed = True
                    tweh_armed_msg_count = len(tweh_msgs)
                    break
                time.sleep(0.08)

            # While wait is active (before the 2s timer fires), Tasks must NOT immediately re-wake
            time.sleep(0.55)
            _, tweh_mid_det = http_json(base_url, "GET", f"/api/chats/{tweh_id}")
            _, tweh_mid_state = http_json(base_url, "GET", f"/api/chats/{tweh_id}/tasks/state")
            tweh_mid_status = (
                str(tweh_mid_det.get("chat", {}).get("status", ""))
                if isinstance(tweh_mid_det, dict)
                else ""
            )
            tweh_mid_msgs = (
                tweh_mid_det.get("messages", []) if isinstance(tweh_mid_det, dict) else []
            )
            tweh_stayed_paused = (
                tweh_armed
                and tweh_mid_status == "idle"
                and len(tweh_mid_msgs) == tweh_armed_msg_count
                and isinstance(tweh_mid_state, dict)
                and tweh_mid_state.get("phase") == "waiting"
                and isinstance(tweh_mid_state.get("waiting_until"), str)
            )

            # Once the 2s timer fires, wait auto-resets and Tasks wakes again to complete + verify the task
            tweh_resumed = False
            tweh_resume_deadline = time.perf_counter() + 10.0
            tweh_final_msgs = []
            while time.perf_counter() < tweh_resume_deadline:
                _, tweh_det = http_json(base_url, "GET", f"/api/chats/{tweh_id}")
                _, tweh_st_now = http_json(base_url, "GET", f"/api/chats/{tweh_id}/tasks/state")
                tweh_status = (
                    str(tweh_det.get("chat", {}).get("status", ""))
                    if isinstance(tweh_det, dict)
                    else ""
                )
                tweh_final_msgs = tweh_det.get("messages", []) if isinstance(tweh_det, dict) else []
                if (
                    tweh_status == "idle"
                    and isinstance(tweh_st_now, dict)
                    and tweh_st_now.get("phase") == "verified"
                    and any(
                        m.get("role") == "assistant"
                        and "TASK_WAKEUP_RESUMED_AFTER_TIMER_OK" in str(m.get("content", ""))
                        for m in tweh_final_msgs
                    )
                ):
                    tweh_resumed = True
                    break
                time.sleep(0.12)

            _, tweh_tasks_final = http_json(base_url, "GET", f"/api/chats/{tweh_id}/tasks")
            tweh_saw_short_timer = any(
                m.get("role") == "assistant"
                and "SHORT_TIMER_FIRED_NO_COMPLETE" in str(m.get("content", ""))
                for m in tweh_final_msgs
            )
            logger.check(
                "tasks_independent_and_wait_escape_hatch: open task wakes despite 120s timer, wait pauses wakeup, 2s timer auto-resets wait and resumes task wakeup",
                tweh_code == 200
                and tweh_err is None
                and tweh_armed
                and tweh_stayed_paused
                and tweh_saw_short_timer
                and tweh_resumed
                and isinstance(tweh_tasks_final, list)
                and len(tweh_tasks_final) == 1
                and tweh_tasks_final[0].get("completed") is True,
                f"armed={tweh_armed} stayed_paused={tweh_stayed_paused} (mid_status={tweh_mid_status} mid_msgs={len(tweh_mid_msgs)}/{tweh_armed_msg_count}) saw_short_timer={tweh_saw_short_timer} resumed={tweh_resumed} tasks={tweh_tasks_final}",
            )

            # Test 1b: tasks_mid_turn_wakeup_clears_wait
            # Reproduces race where background wakeup arrives before Manage_Tasks(wait),
            # drains mid-turn into the same turn, and the agent ends without re-arming wait.
            _, mtw_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            mtw_id = mtw_chat["id"]
            http_json(
                base_url,
                "POST",
                f"/api/chats/{mtw_id}/tasks",
                {"content": "[TASK_MID_TURN_WAIT_CLEAR]"},
            )
            mtw_code, _, mtw_err = http_sse(
                base_url,
                f"/api/chats/{mtw_id}/send",
                {"content": "[CASE:TASK_MID_TURN_WAKEUP_CLEARS_WAIT] Run bg term then wait"},
                timeout=20.0,
            )
            mtw_verified = False
            mtw_state = None
            mtw_msgs = []
            mtw_deadline = time.perf_counter() + 10.0
            while time.perf_counter() < mtw_deadline:
                _, mtw_st_now = http_json(base_url, "GET", f"/api/chats/{mtw_id}/tasks/state")
                _, mtw_det = http_json(base_url, "GET", f"/api/chats/{mtw_id}")
                mtw_state = mtw_st_now
                mtw_msgs = mtw_det.get("messages", []) if isinstance(mtw_det, dict) else []
                if (
                    isinstance(mtw_st_now, dict)
                    and mtw_st_now.get("phase") == "verified"
                    and isinstance(mtw_det, dict)
                    and mtw_det.get("chat", {}).get("status") == "idle"
                ):
                    mtw_verified = True
                    break
                time.sleep(0.12)
            _, mtw_tasks_final = http_json(base_url, "GET", f"/api/chats/{mtw_id}/tasks")
            mtw_consumed_mid_turn = any(
                m.get("role") == "assistant"
                and "MID_TURN_WAKEUP_CONSUMED_NO_COMPLETE" in str(m.get("content", ""))
                for m in mtw_msgs
            )
            logger.check(
                "tasks_mid_turn_wakeup_clears_wait: mid-turn wakeup clears Waiting so Tasks Autopilot wakes and verifies open task",
                mtw_code == 200
                and mtw_err is None
                and mtw_consumed_mid_turn
                and mtw_verified
                and isinstance(mtw_tasks_final, list)
                and len(mtw_tasks_final) == 1
                and mtw_tasks_final[0].get("completed") is True,
                f"code={mtw_code} err={mtw_err} consumed={mtw_consumed_mid_turn} verified={mtw_verified} state={mtw_state} tasks={mtw_tasks_final}",
            )

            # Test 1c: tasks_gemini_filter_stub_auto_recovery_and_cap
            gf_sse_sub = GlobalEventsSubscriber(base_url)
            gf_sse_sub.start()
            try:
                gf_sse_sub.wait_for(
                    lambda n, p: n == "active_turns_sync" and isinstance(p, dict),
                    timeout=3.0,
                )
                # F1: Manage_Tasks(wait) + HTTP 200 Gemini filter stub -> wait cleared + Task Recovery -> verified (no stub saved)
                _, gf1_chat = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
                )
                gf1_id = gf1_chat["id"]
                http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{gf1_id}/tasks",
                    {"content": "[TASK_GEMINI_FILTER_RECOVER]"},
                )
                http_sse(
                    base_url,
                    f"/api/chats/{gf1_id}/send",
                    {"content": "[CASE:TASK_GEMINI_FILTER_AFTER_WAIT] Arm wait then return Gemini filter stub"},
                    timeout=20.0,
                )
                gf1_verified = False
                gf1_state = None
                gf1_msgs = []
                gf1_deadline = time.perf_counter() + 12.0
                while time.perf_counter() < gf1_deadline:
                    _, gf1_st_now = http_json(base_url, "GET", f"/api/chats/{gf1_id}/tasks/state")
                    _, gf1_det = http_json(base_url, "GET", f"/api/chats/{gf1_id}")
                    gf1_state = gf1_st_now
                    gf1_msgs = gf1_det.get("messages", []) if isinstance(gf1_det, dict) else []
                    if (
                        isinstance(gf1_st_now, dict)
                        and gf1_st_now.get("phase") == "verified"
                        and isinstance(gf1_det, dict)
                        and gf1_det.get("chat", {}).get("status") == "idle"
                    ):
                        gf1_verified = True
                        break
                    time.sleep(0.12)
                gf1_stub_leaked = any(
                    m.get("role") == "assistant"
                    and "blocked by Gemini's filters" in str(m.get("content", ""))
                    for m in gf1_msgs
                )
                gf1_saw_retrying = any(
                    ev[0] == "chat_tasks_updated"
                    and isinstance(ev[1], dict)
                    and ev[1].get("chat_id") == gf1_id
                    and isinstance(ev[1].get("state"), dict)
                    and ev[1]["state"].get("phase") == "retrying"
                    for ev in gf_sse_sub.snapshot()
                )

                # F2: One-shot Gemini filter glitch recovers seamlessly inside the same step without leaking stub text
                _, gf2_chat = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
                )
                gf2_id = gf2_chat["id"]
                gf2_code, _, gf2_err = http_sse(
                    base_url,
                    f"/api/chats/{gf2_id}/send",
                    {"content": "[CASE:GEMINI_FILTER_GLITCH_ONCE] Single transient filter stub"},
                    timeout=20.0,
                )
                _, gf2_det = http_json(base_url, "GET", f"/api/chats/{gf2_id}")
                gf2_msgs = gf2_det.get("messages", []) if isinstance(gf2_det, dict) else []
                gf2_asst = [m for m in gf2_msgs if m.get("role") == "assistant"]
                gf2_retry_blocks = [
                    b
                    for b in (gf2_asst[0].get("blocks", []) if gf2_asst else [])
                    if isinstance(b, dict) and b.get("type") == "retry"
                ]
                gf2_clean_ok = (
                    gf2_code == 200
                    and gf2_err is None
                    and len(gf2_asst) == 1
                    and "GEMINI_GLITCH_RECOVERED_OK" in str(gf2_asst[0].get("content", ""))
                    and "blocked by Gemini's filters" not in str(gf2_asst[0].get("content", ""))
                    and len(gf2_retry_blocks) == 1
                    and "Gemini content filter" in str(gf2_retry_blocks[0].get("reason", ""))
                    and "blocked by Gemini's filters" in str(gf2_retry_blocks[0].get("detail", ""))
                )

                # F3: Persistent Gemini filter stub exhausts 5 Task Recovery attempts and pauses cleanly
                _, gf3_chat = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
                )
                gf3_id = gf3_chat["id"]
                http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{gf3_id}/tasks",
                    {"content": "[TASK_GEMINI_FILTER_EXHAUST_5]"},
                )
                http_sse(
                    base_url,
                    f"/api/chats/{gf3_id}/send",
                    {"content": "[CASE:TASK_GEMINI_FILTER_EXHAUST_5] Always return filter stub"},
                    timeout=20.0,
                )
                gf3_paused = False
                gf3_state = None
                gf3_deadline = time.perf_counter() + 18.0
                while time.perf_counter() < gf3_deadline:
                    _, gf3_st_now = http_json(base_url, "GET", f"/api/chats/{gf3_id}/tasks/state")
                    _, gf3_det = http_json(base_url, "GET", f"/api/chats/{gf3_id}")
                    gf3_state = gf3_st_now
                    if (
                        isinstance(gf3_st_now, dict)
                        and gf3_st_now.get("phase") == "paused"
                        and isinstance(gf3_det, dict)
                        and gf3_det.get("chat", {}).get("status") == "idle"
                    ):
                        gf3_paused = True
                        break
                    time.sleep(0.12)
                gf3_attempts = sorted(
                    {
                        ev[1]["state"].get("retry_attempt")
                        for ev in gf_sse_sub.snapshot()
                        if ev[0] == "chat_tasks_updated"
                        and isinstance(ev[1], dict)
                        and ev[1].get("chat_id") == gf3_id
                        and isinstance(ev[1].get("state"), dict)
                        and ev[1]["state"].get("phase") == "retrying"
                    }
                )

                # F4: Quoting the Gemini filter phrase inside a normal reply must NOT trigger false positive retries
                _, gf4_chat = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
                )
                gf4_id = gf4_chat["id"]
                gf4_code, _, gf4_err = http_sse(
                    base_url,
                    f"/api/chats/{gf4_id}/send",
                    {"content": "[CASE:GEMINI_FILTER_QUOTED_SAFE] Quote filter text safely"},
                    timeout=15.0,
                )
                _, gf4_det = http_json(base_url, "GET", f"/api/chats/{gf4_id}")
                gf4_msgs = gf4_det.get("messages", []) if isinstance(gf4_det, dict) else []
                gf4_asst = [m for m in gf4_msgs if m.get("role") == "assistant"]
                gf4_tries = mock_state.mid_waiting_drop_counts.get("GEMINI_FILTER_QUOTED_SAFE", 0)
                gf4_safe_ok = (
                    gf4_code == 200
                    and gf4_err is None
                    and gf4_tries == 1
                    and len(gf4_asst) == 1
                    and "blocked by Gemini's filters" in str(gf4_asst[0].get("content", ""))
                )

                logger.check(
                    "tasks_gemini_filter_stub_auto_recovery_and_cap: Gemini filter stub clears wait & triggers Task Recovery, one-shot glitch recovers in-step, persistent stub caps at 5 retries, quoted text stays safe",
                    gf1_verified
                    and gf1_saw_retrying
                    and not gf1_stub_leaked
                    and gf2_clean_ok
                    and gf3_paused
                    and gf3_attempts == [1, 2, 3, 4, 5]
                    and isinstance(gf3_state, dict)
                    and gf3_state.get("verify_status") == "blocked"
                    and gf4_safe_ok,
                    f"f1=(ver={gf1_verified},retrying={gf1_saw_retrying},leaked={gf1_stub_leaked},st={gf1_state}) f2={gf2_clean_ok} f3=(paused={gf3_paused},attempts={gf3_attempts},st={gf3_state}) f4=(ok={gf4_safe_ok},tries={gf4_tries})",
                )
            finally:
                gf_sse_sub.stop()

            # Test 1d: no_task_gemini_filter_wakeup_rate_limit_3_per_min
            # Even when a chat has ZERO tasks, a Gemini filter stub wakes the agent automatically,
            # strictly capped at 3 wakeups within 60 seconds so persistent blocks stop spamming.
            _, nt1_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            nt1_id = nt1_chat["id"]
            http_sse(
                base_url,
                f"/api/chats/{nt1_id}/send",
                {"content": "[CASE:NO_TASK_FILTER_RECOVER_ONCE] Trigger filter stub without tasks"},
                timeout=20.0,
            )
            nt1_recovered = False
            nt1_msgs = []
            nt1_deadline = time.perf_counter() + 10.0
            while time.perf_counter() < nt1_deadline:
                _, nt1_det = http_json(base_url, "GET", f"/api/chats/{nt1_id}")
                nt1_msgs = nt1_det.get("messages", []) if isinstance(nt1_det, dict) else []
                if (
                    isinstance(nt1_det, dict)
                    and nt1_det.get("chat", {}).get("status") == "idle"
                    and any(
                        m.get("role") == "assistant"
                        and "NO_TASK_FILTER_RECOVERY_OK" in str(m.get("content", ""))
                        for m in nt1_msgs
                    )
                ):
                    nt1_recovered = True
                    break
                time.sleep(0.1)
            nt1_wakeup_count = sum(
                1
                for m in nt1_msgs
                if m.get("role") == "user"
                and str(m.get("content", "")).startswith("[Content Filter Recovery]\n")
            )

            _, nt2_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            nt2_id = nt2_chat["id"]
            http_sse(
                base_url,
                f"/api/chats/{nt2_id}/send",
                {"content": "[CASE:NO_TASK_FILTER_EXHAUST_3] Always return filter stub without tasks"},
                timeout=20.0,
            )
            nt2_msgs = []
            nt2_deadline = time.perf_counter() + 15.0
            nt2_reached_3 = False
            while time.perf_counter() < nt2_deadline:
                _, nt2_det = http_json(base_url, "GET", f"/api/chats/{nt2_id}")
                nt2_msgs = nt2_det.get("messages", []) if isinstance(nt2_det, dict) else []
                cnt = sum(
                    1
                    for m in nt2_msgs
                    if m.get("role") == "user"
                    and str(m.get("content", "")).startswith("[Content Filter Recovery]\n")
                )
                if (
                    cnt >= 3
                    and isinstance(nt2_det, dict)
                    and nt2_det.get("chat", {}).get("status") == "idle"
                ):
                    nt2_reached_3 = True
                    break
                time.sleep(0.12)
            # Wait longer than the retry delay to confirm no 4th wakeup fires inside the 60s window
            time.sleep(1.2)
            _, nt2_det_later = http_json(base_url, "GET", f"/api/chats/{nt2_id}")
            nt2_msgs_later = nt2_det_later.get("messages", []) if isinstance(nt2_det_later, dict) else []
            nt2_wakeup_count = sum(
                1
                for m in nt2_msgs_later
                if m.get("role") == "user"
                and str(m.get("content", "")).startswith("[Content Filter Recovery]\n")
            )
            nt2_stub_leaked = any(
                m.get("role") == "assistant"
                and "blocked by Gemini's filters" in str(m.get("content", ""))
                for m in nt2_msgs_later
            )
            logger.check(
                "no_task_gemini_filter_wakeup_rate_limit_3_per_min: no-task chat auto-wakes on filter stub and caps at 3 wakeups per 60s",
                nt1_recovered
                and nt1_wakeup_count == 1
                and nt2_reached_3
                and nt2_wakeup_count == 3
                and not nt2_stub_leaked,
                f"nt1=(rec={nt1_recovered},wakeups={nt1_wakeup_count}) nt2=(reached3={nt2_reached_3},wakeups={nt2_wakeup_count},leaked={nt2_stub_leaked})",
            )

            # Test 2: schedule_wakeup_list_and_cancel
            _, swlc_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            swlc_id = swlc_chat["id"]
            swlc_code, _, swlc_err = http_sse(
                base_url,
                f"/api/chats/{swlc_id}/send",
                {"content": "[CASE:SCHEDULE_WAKEUP_LIST_CANCEL] Manage two 120s timers"},
                timeout=20.0,
            )
            _, swlc_det = http_json(base_url, "GET", f"/api/chats/{swlc_id}")
            swlc_msgs = swlc_det.get("messages", []) if isinstance(swlc_det, dict) else []
            swlc_summary: dict = {}
            for m in reversed(swlc_msgs):
                if m.get("role") == "assistant":
                    txt = str(m.get("content", ""))
                    if "SCHEDULE_LIST_CANCEL_RESULT:" in txt:
                        try:
                            swlc_summary = json.loads(
                                txt.split("SCHEDULE_LIST_CANCEL_RESULT:", 1)[1].strip()
                            )
                        except json.JSONDecodeError:
                            swlc_summary = {}
                        break
            logger.check(
                "schedule_wakeup_list_and_cancel: 2 timers listed, 1 cancelled by id, cancel_all empties list",
                swlc_code == 200
                and swlc_err is None
                and swlc_summary.get("list_1_has_two") is True
                and swlc_summary.get("cancel_1_ok") is True
                and swlc_summary.get("list_2_has_one") is True
                and swlc_summary.get("cancel_all_ok") is True
                and swlc_summary.get("list_3_empty") is True,
                f"code={swlc_code} err={swlc_err} summary={swlc_summary}",
            )

            # Test 3: loop_guard_warn_and_stop
            lg_probe_path = os.path.join(dir_a, "loop_guard_probe.txt")
            with open(lg_probe_path, "w", encoding="utf-8") as lg_f:
                lg_f.write("LOOP_GUARD_FILE_CONTENT_OK\n")
            _, lg_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {
                    "provider_id": provider_id,
                    "model": "mock-fast-v1",
                    "reasoning": "low",
                    "working_dir": dir_a,
                },
            )
            lg_id = lg_chat["id"]
            lg_prompt = f"[CASE:LOOP_GUARD_8X] {json.dumps({'path': lg_probe_path})}"
            lg_code, _, lg_err = http_sse(
                base_url,
                f"/api/chats/{lg_id}/send",
                {"content": lg_prompt},
                timeout=20.0,
            )
            _, lg_det = http_json(base_url, "GET", f"/api/chats/{lg_id}")
            lg_msgs = lg_det.get("messages", []) if isinstance(lg_det, dict) else []
            lg_summary: dict = {}
            for m in reversed(lg_msgs):
                if m.get("role") == "assistant":
                    txt = str(m.get("content", ""))
                    if "LOOP_GUARD_RESULT:" in txt:
                        try:
                            lg_summary = json.loads(
                                txt.split("LOOP_GUARD_RESULT:", 1)[1].strip()
                            )
                        except json.JSONDecodeError:
                            lg_summary = {}
                        break
            logger.check(
                "loop_guard_warn_and_stop: 8 identical Read_File calls warn on 5th and stop on 8th",
                lg_code == 200
                and lg_err is None
                and lg_summary.get("count") == 8
                and lg_summary.get("no_warn_before_5") is True
                and lg_summary.get("warn_at_5") is True
                and lg_summary.get("stop_at_8") is True,
                f"code={lg_code} err={lg_err} summary={lg_summary}",
            )

            # Test 4: system_update_status_and_activity_api
            # Start a slow generating chat so active_generating_chats >= 1 (also guarantees
            # toggling auto_restart_when_idle=true cannot exit the test backend even if a staged exe exists).
            _, sys_busy_chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            sys_busy_id = sys_busy_chat["id"]
            sys_busy_thread = threading.Thread(
                target=http_sse,
                args=(
                    base_url,
                    f"/api/chats/{sys_busy_id}/send",
                    {"content": "[CASE:SLOW_STOP] Hold busy for system activity API check"},
                ),
                kwargs={"timeout": 15.0},
                daemon=True,
            )
            sys_busy_thread.start()

            sys_act_saw_busy = False
            sys_act_entry: dict = {}
            sys_act_code = 0
            sys_act_deadline = time.perf_counter() + 4.0
            while time.perf_counter() < sys_act_deadline:
                sys_act_code, sys_act_body = http_json(base_url, "GET", "/api/system/activity")
                if sys_act_code == 200 and isinstance(sys_act_body, dict):
                    gen_list = sys_act_body.get("generating", [])
                    if isinstance(gen_list, list):
                        for item in gen_list:
                            if isinstance(item, dict) and item.get("chat_id") == sys_busy_id:
                                sys_act_saw_busy = True
                                sys_act_entry = item
                                break
                if sys_act_saw_busy:
                    break
                time.sleep(0.06)

            upd_code, upd_body = http_json(base_url, "GET", "/api/system/update-status")
            rst_on_code, rst_on_body = http_json(
                base_url, "POST", "/api/system/restart", {"auto_restart_when_idle": True}
            )
            rst_off_code, rst_off_body = http_json(
                base_url, "POST", "/api/system/restart", {"auto_restart_when_idle": False}
            )
            rst_cancel_code, rst_cancel_body = http_json(
                base_url, "POST", "/api/system/restart", {"mode": "cancel"}
            )
            rst_bad_code, rst_bad_body = http_json(
                base_url, "POST", "/api/system/restart", {"mode": "bogus_invalid_mode"}
            )

            # Stop the busy chat cleanly after resetting restart flags
            http_json(base_url, "POST", f"/api/chats/{sys_busy_id}/stop", {})
            sys_busy_thread.join(timeout=5.0)

            logger.check(
                "system_update_status_and_activity_api: update-status, restart auto_restart_when_idle true/false, cancel, invalid mode 400, and activity API work",
                upd_code == 200
                and isinstance(upd_body, dict)
                and isinstance(upd_body.get("staged_available"), bool)
                and isinstance(upd_body.get("active_generating_chats"), int)
                and isinstance(upd_body.get("restart_pending"), bool)
                and isinstance(upd_body.get("auto_restart_when_idle"), bool)
                and rst_on_code == 200
                and isinstance(rst_on_body, dict)
                and rst_on_body.get("auto_restart_when_idle") is True
                and rst_off_code == 200
                and isinstance(rst_off_body, dict)
                and rst_off_body.get("auto_restart_when_idle") is False
                and rst_cancel_code == 200
                and isinstance(rst_cancel_body, dict)
                and rst_cancel_body.get("restart_pending") is False
                and rst_cancel_body.get("auto_restart_when_idle") is False
                and rst_bad_code == 400
                and sys_act_code == 200
                and sys_act_saw_busy
                and isinstance(sys_act_entry.get("silent_secs"), int)
                and isinstance(sys_act_entry.get("last_activity_at_ms"), int)
                and sys_act_entry.get("queued") is False,
                f"upd={upd_code}:{upd_body} on={rst_on_code}:{rst_on_body} off={rst_off_code}:{rst_off_body} cancel={rst_cancel_code}:{rst_cancel_body} bad={rst_bad_code}:{rst_bad_body} act={sys_act_code}:{sys_act_entry}",
            )

            # Test 4b: system_settings_json_and_hot_reload
            set_get1_code, set_get1 = http_json(base_url, "GET", "/api/system/settings")
            settings_disk_path = os.path.join(test_config_dir, "settings.json")
            custom_sound_disk_path = os.path.join(test_config_dir, "notification_sound.wav")
            set_bad0_code, _ = http_json(
                base_url, "PUT", "/api/system/settings", {"max_concurrent_subagents": 0}
            )
            set_bad_hi_code, _ = http_json(
                base_url, "PUT", "/api/system/settings", {"max_concurrent_subagents": 999}
            )
            set_bad_vol_code, _ = http_json(
                base_url, "PUT", "/api/system/settings", {"completion_sound_volume": 101}
            )
            set_put_code, set_put = http_json(
                base_url, "PUT", "/api/system/settings", {"max_concurrent_subagents": 16}
            )
            set_notify_off_code, set_notify_off = http_json(
                base_url,
                "PUT",
                "/api/system/settings",
                {
                    "completion_notifications_enabled": False,
                    "completion_sound_enabled": False,
                    "completion_sound_volume": 42,
                },
            )
            ntest_off_code, ntest_off = http_json(
                base_url, "POST", "/api/system/notifications/test", {}
            )
            disk_after_put = {}
            if os.path.isfile(settings_disk_path):
                with open(settings_disk_path, "r", encoding="utf-8") as f:
                    disk_after_put = json.load(f)
            # Simulate direct agent edit to config/settings.json -> live hot-reload without restart
            with open(settings_disk_path, "w", encoding="utf-8") as f:
                json.dump(
                    {
                        "max_concurrent_subagents": 11,
                        "completion_notifications_enabled": True,
                        "completion_sound_enabled": False,
                        "completion_sound_volume": 90,
                        "agent_note": "ok",
                    },
                    f,
                    indent=2,
                )
            set_hot_code, set_hot = http_json(base_url, "GET", "/api/system/settings")
            ntest_on_code, ntest_on = http_json(
                base_url, "POST", "/api/system/notifications/test", {}
            )
            # Verify default notification sound stream, custom sound upload (MP4 via ffmpeg or WAV), and reset
            snd_def_code, snd_def_hdrs, snd_def_bytes = http_bytes(
                base_url, "/api/system/notifications/sound"
            )
            upload_name = "custom_tone.wav"
            # Minimal valid 16-bit mono PCM WAV fallback (200 samples @ 44.1kHz)
            pcm_samples = b"".join(struct.pack("<h", (i * 137) % 12000) for i in range(200))
            upload_bytes = (
                b"RIFF"
                + struct.pack("<I", 36 + len(pcm_samples))
                + b"WAVEfmt "
                + struct.pack("<IHHIIHH", 16, 1, 1, 44100, 88200, 2, 16)
                + b"data"
                + struct.pack("<I", len(pcm_samples))
                + pcm_samples
            )
            if shutil.which("ffmpeg"):
                with tempfile.TemporaryDirectory(prefix="h2k_mp4_") as mp4_dir:
                    mp4_path = os.path.join(mp4_dir, "custom_clip.mp4")
                    ff = subprocess.run(
                        [
                            "ffmpeg",
                            "-y",
                            "-v",
                            "error",
                            "-f",
                            "lavfi",
                            "-i",
                            "sine=frequency=660:duration=0.25",
                            "-f",
                            "lavfi",
                            "-i",
                            "color=c=black:s=16x16:d=0.25",
                            "-shortest",
                            mp4_path,
                        ],
                        capture_output=True,
                        timeout=15,
                    )
                    if ff.returncode == 0 and os.path.isfile(mp4_path):
                        with open(mp4_path, "rb") as f:
                            upload_bytes = f.read()
                        upload_name = "custom_clip.mp4"
            snd_up_req = urllib.request.Request(
                base_url + "/api/system/notifications/sound",
                data=upload_bytes,
                method="POST",
                headers={
                    "X-Filename": upload_name,
                    "Content-Type": "application/octet-stream",
                },
            )
            try:
                with urllib.request.urlopen(snd_up_req, timeout=25.0) as resp:
                    snd_up_code = resp.status
                    snd_up = json.loads(resp.read().decode("utf-8"))
            except urllib.error.HTTPError as exc:
                snd_up_code = exc.code
                snd_up = {"raw": exc.read().decode("utf-8", errors="replace")}
            snd_custom_exists = os.path.isfile(custom_sound_disk_path)
            snd_custom_code, snd_custom_hdrs, snd_custom_bytes = http_bytes(
                base_url, "/api/system/notifications/sound"
            )
            snd_del_code, snd_del = http_json(
                base_url, "DELETE", "/api/system/notifications/sound"
            )
            snd_custom_removed = not os.path.exists(custom_sound_disk_path)
            # Reset back to default 8 + notifications enabled + volume 75 so later tests run with default settings
            set_reset_code, set_reset = http_json(
                base_url,
                "PUT",
                "/api/system/settings",
                {
                    "max_concurrent_subagents": 8,
                    "completion_notifications_enabled": True,
                    "completion_sound_enabled": True,
                    "completion_sound_volume": 75,
                },
            )
            disk_after_reset = {}
            if os.path.isfile(settings_disk_path):
                with open(settings_disk_path, "r", encoding="utf-8") as f:
                    disk_after_reset = json.load(f)
            logger.check(
                "system_settings_json_and_hot_reload: default 8 + notifications/volume/custom-sound in config/settings.json, PUT validates/persists, disk edits hot-reload live",
                os.path.isfile(settings_disk_path)
                and set_get1_code == 200
                and isinstance(set_get1, dict)
                and set_get1.get("max_concurrent_subagents") == 8
                and set_get1.get("default_max_concurrent_subagents") == 8
                and set_get1.get("completion_notifications_enabled") is True
                and set_get1.get("completion_sound_enabled") is True
                and set_get1.get("completion_sound_volume") == 75
                and set_get1.get("completion_sound_name") is None
                and set_get1.get("usage_guard_enabled") is False
                and set_bad0_code == 400
                and set_bad_hi_code == 400
                and set_bad_vol_code == 400
                and set_put_code == 200
                and isinstance(set_put, dict)
                and set_put.get("max_concurrent_subagents") == 16
                and set_notify_off_code == 200
                and isinstance(set_notify_off, dict)
                and set_notify_off.get("max_concurrent_subagents") == 16
                and set_notify_off.get("completion_notifications_enabled") is False
                and set_notify_off.get("completion_sound_enabled") is False
                and set_notify_off.get("completion_sound_volume") == 42
                and ntest_off_code == 200
                and isinstance(ntest_off, dict)
                and ntest_off.get("notified") is False
                and ntest_off.get("sound_played") is False
                and ntest_off.get("suppressed") is False
                and disk_after_put.get("max_concurrent_subagents") == 16
                and disk_after_put.get("completion_notifications_enabled") is False
                and disk_after_put.get("completion_sound_enabled") is False
                and disk_after_put.get("completion_sound_volume") == 42
                and set_hot_code == 200
                and isinstance(set_hot, dict)
                and set_hot.get("max_concurrent_subagents") == 11
                and set_hot.get("completion_notifications_enabled") is True
                and set_hot.get("completion_sound_enabled") is False
                and set_hot.get("completion_sound_volume") == 90
                and ntest_on_code == 200
                and isinstance(ntest_on, dict)
                and ntest_on.get("suppressed") is True
                and snd_def_code == 200
                and "audio/wav" in snd_def_hdrs.get("content-type", "")
                and snd_def_bytes[:4] == b"RIFF"
                and snd_def_bytes[8:12] == b"WAVE"
                and snd_up_code == 200
                and isinstance(snd_up, dict)
                and snd_up.get("completion_sound_name") == upload_name
                and snd_custom_exists
                and snd_custom_code == 200
                and "audio/wav" in snd_custom_hdrs.get("content-type", "")
                and snd_custom_bytes[:4] == b"RIFF"
                and snd_custom_bytes[8:12] == b"WAVE"
                and snd_custom_bytes != snd_def_bytes
                and snd_del_code == 200
                and isinstance(snd_del, dict)
                and snd_del.get("completion_sound_name") is None
                and snd_custom_removed
                and set_reset_code == 200
                and isinstance(set_reset, dict)
                and set_reset.get("max_concurrent_subagents") == 8
                and set_reset.get("completion_notifications_enabled") is True
                and set_reset.get("completion_sound_enabled") is True
                and set_reset.get("completion_sound_volume") == 75
                and set_reset.get("completion_sound_name") is None
                and disk_after_reset.get("agent_note") == "ok",
                f"get1={set_get1_code}:{set_get1} bad=({set_bad0_code},{set_bad_hi_code},{set_bad_vol_code}) put={set_put_code}:{set_put} off={set_notify_off_code}:{set_notify_off} ntest=({ntest_off_code}:{ntest_off},{ntest_on_code}:{ntest_on}) hot={set_hot_code}:{set_hot} snd=(def={snd_def_code}:{len(snd_def_bytes)},up={snd_up_code}:{snd_up},custom={snd_custom_code}:{len(snd_custom_bytes)}/{snd_custom_exists},del={snd_del_code}:{snd_del}/{snd_custom_removed}) reset={set_reset_code}:{set_reset} disk={disk_after_reset}",
            )

            # Test 5: btw_auto_title_and_base64_sanitize
            _, btw_parent = http_json(
                base_url,
                "POST",
                "/api/chats",
                {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
            )
            btw_parent_id = btw_parent["id"]
            btw_sc_code, btw_sc = http_json(
                base_url, "POST", f"/api/chats/{btw_parent_id}/side-chats", {}
            )
            btw_sc_id = btw_sc.get("id", "") if isinstance(btw_sc, dict) else ""
            btw_b64_payload = "A" * 160
            btw_b64_prompt = (
                f"BTW_BASE64_SANITIZE_PROBE Check screenshot "
                f"![image](data:image/png;base64,{btw_b64_payload}) please"
            )
            btw_send_code, _, btw_send_err = http_sse(
                base_url,
                f"/api/chats/{btw_sc_id}/send",
                {"content": btw_b64_prompt},
                timeout=15.0,
            )
            btw_title = ""
            btw_title_deadline = time.perf_counter() + 5.0
            while time.perf_counter() < btw_title_deadline:
                _, btw_det = http_json(base_url, "GET", f"/api/chats/{btw_sc_id}")
                btw_title = (
                    str(btw_det.get("chat", {}).get("title", "")).strip()
                    if isinstance(btw_det, dict)
                    else ""
                )
                if btw_title and btw_title != "New Chat":
                    break
                time.sleep(0.1)

            # Inspect the actual non-SSE title request recorded by mock LLM
            btw_title_req_user = ""
            for req in reversed(mock_state.snapshot_chats()):
                req_body = req.get("body", {})
                if req_body.get("stream", False):
                    continue
                for msg in req_body.get("messages", []):
                    if msg.get("role") == "user":
                        raw_c = msg.get("content", "")
                        if isinstance(raw_c, list):
                            flat_c = "\n".join(
                                str(p.get("text", ""))
                                for p in raw_c
                                if isinstance(p, dict) and p.get("type") == "text"
                            )
                        else:
                            flat_c = str(raw_c or "")
                        if "BTW_BASE64_SANITIZE_PROBE" in flat_c:
                            btw_title_req_user = flat_c
                            break
                if btw_title_req_user:
                    break

            logger.check(
                "btw_auto_title_and_base64_sanitize: /btw auto-title generated and strips data:image/;base64, from title input",
                btw_sc_code == 201
                and btw_send_code == 200
                and btw_send_err is None
                and btw_title == "Clean BTW Sanitized Title"
                and "data:image" not in btw_title
                and ";base64," not in btw_title
                and bool(btw_title_req_user)
                and "data:image" not in btw_title_req_user
                and ";base64," not in btw_title_req_user,
                f"sc={btw_sc_code} send={btw_send_code} title={btw_title!r} req_user={btw_title_req_user!r}",
            )

            # === Create_Chat tool E2E (auto-project, async+notify, sync wait+followup, subagent permissions) ===
            logger.info("\n=== Create_Chat Tool & Subagent Permission E2E ===")
            with tempfile.TemporaryDirectory(prefix="h2k_create_chat_") as cc_tmp_dir:
                _, cc_owner = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
                )
                cc_owner_id = cc_owner["id"]
                cc_new_proj_dir = os.path.join(cc_tmp_dir, "AutoCreatedProj")

                # 1) Async Create_Chat (default wait=false) with nonexistent folder + notify_on_complete=true
                cc_async_payload = {
                    "steps": [
                        [
                            {
                                "name": "Create_Chat",
                                "args": {
                                    "project": cc_new_proj_dir,
                                    "title": "Agent Auto Chat",
                                    "model": "mock-fast-v1",
                                    "prompt": '[CASE:RW_SCRIPT] {"steps": [], "reply": "CREATED_CHAT_ALPHA_DONE"}',
                                    "notify_on_complete": True,
                                },
                            }
                        ]
                    ],
                    "reply": "Dispatched Agent Auto Chat.",
                }
                cc_a_code, cc_a_ev, cc_a_err = http_sse(
                    base_url,
                    f"/api/chats/{cc_owner_id}/send",
                    {"content": "[CASE:RW_SCRIPT] " + json.dumps(cc_async_payload)},
                    timeout=20.0,
                )
                cc_a_tcr = [p for n, p in cc_a_ev if n == "tool_call_result"]
                cc_a_out = str(cc_a_tcr[0].get("result", "")) if cc_a_tcr else ""
                cc_a_is_err = bool(cc_a_tcr[0].get("is_error", True)) if cc_a_tcr else True

                _, projs_after_cc = http_json(base_url, "GET", "/api/projects")
                auto_proj = next(
                    (p for p in (projs_after_cc if isinstance(projs_after_cc, list) else []) if p.get("name") == "AutoCreatedProj"),
                    None,
                )
                _, chats_after_cc = http_json(base_url, "GET", "/api/chats")
                auto_chat = next(
                    (c for c in (chats_after_cc if isinstance(chats_after_cc, list) else []) if c.get("title") == "Agent Auto Chat"),
                    None,
                )

                # Wait for auto-created chat's first turn AND notify_on_complete wakeup back to creator
                cc_owner_woken = False
                cc_auto_finished = False
                cc_notify_deadline = time.perf_counter() + 12.0
                while time.perf_counter() < cc_notify_deadline:
                    if auto_chat:
                        _, auto_det = http_json(base_url, "GET", f"/api/chats/{auto_chat['id']}")
                        auto_msgs = auto_det.get("messages", []) if isinstance(auto_det, dict) else []
                        if any(
                            m.get("role") == "assistant" and "CREATED_CHAT_ALPHA_DONE" in str(m.get("content", ""))
                            for m in auto_msgs
                        ):
                            cc_auto_finished = True
                    _, owner_det = http_json(base_url, "GET", f"/api/chats/{cc_owner_id}")
                    owner_msgs = owner_det.get("messages", []) if isinstance(owner_det, dict) else []
                    if any(
                        m.get("role") == "user"
                        and "Finished Turn]" in str(m.get("content", ""))
                        and "CREATED_CHAT_ALPHA_DONE" in str(m.get("content", ""))
                        for m in owner_msgs
                    ):
                        cc_owner_woken = True
                    if cc_auto_finished and cc_owner_woken:
                        break
                    time.sleep(0.1)

                logger.check(
                    "create_chat_async_auto_project_and_notify: auto-creates folder & project, creates standard root chat, runs prompt, wakes creator on completion",
                    cc_a_code == 200
                    and cc_a_err is None
                    and not cc_a_is_err
                    and "(created)" in cc_a_out
                    and os.path.isdir(cc_new_proj_dir)
                    and auto_proj is not None
                    and auto_chat is not None
                    and auto_chat.get("project_id") == auto_proj.get("id")
                    and auto_chat.get("can_spawn") is True
                    and auto_chat.get("can_create_chat") is True
                    and auto_chat.get("read_only") is False
                    and auto_chat.get("include_rules") is True
                    and auto_chat.get("parent_chat_id") is None
                    and cc_auto_finished
                    and cc_owner_woken,
                    f"code={cc_a_code} err={cc_a_err} is_err={cc_a_is_err} auto_proj={auto_proj is not None} auto_chat={auto_chat is not None} fin={cc_auto_finished} woken={cc_owner_woken} out={cc_a_out[:200]!r}",
                )

                # Wait briefly for creator's wakeup turn to settle back to idle before next turn
                cc_idle_deadline = time.perf_counter() + 8.0
                while time.perf_counter() < cc_idle_deadline:
                    _, owner_det_idle = http_json(base_url, "GET", f"/api/chats/{cc_owner_id}")
                    if isinstance(owner_det_idle, dict) and owner_det_idle.get("chat", {}).get("status") == "idle":
                        break
                    time.sleep(0.1)

                # 2) Sync Create_Chat (wait=true) reusing project by case-insensitive name + follow-up Send_Agent_Message
                proj_count_before_sync = len(projs_after_cc) if isinstance(projs_after_cc, list) else -1
                cc_sync_payload = {
                    "steps": [
                        [
                            {
                                "name": "Create_Chat",
                                "args": {
                                    "project": "autocreatedproj",
                                    "title": "Sync Chat Target",
                                    "model": "mock-fast-v1",
                                    "prompt": '[CASE:RW_SCRIPT] {"steps": [], "reply": "SYNC_FIRST_TURN_OK"}',
                                    "wait": True,
                                },
                            }
                        ]
                    ],
                    "reply": "Sync chat completed.",
                }
                cc_s_code, cc_s_ev, cc_s_err = http_sse(
                    base_url,
                    f"/api/chats/{cc_owner_id}/send",
                    {"content": "[CASE:RW_SCRIPT] " + json.dumps(cc_sync_payload)},
                    timeout=20.0,
                )
                cc_s_tcr = [p for n, p in cc_s_ev if n == "tool_call_result"]
                cc_s_out = str(cc_s_tcr[0].get("result", "")) if cc_s_tcr else ""
                cc_s_is_err = bool(cc_s_tcr[0].get("is_error", True)) if cc_s_tcr else True

                _, projs_after_sync = http_json(base_url, "GET", "/api/projects")
                _, chats_after_sync = http_json(base_url, "GET", "/api/chats")
                sync_chat = next(
                    (c for c in (chats_after_sync if isinstance(chats_after_sync, list) else []) if c.get("title") == "Sync Chat Target"),
                    None,
                )

                # Follow-up Send_Agent_Message to the newly created chat by short ID
                cc_f_out = ""
                cc_f_ok = False
                if sync_chat:
                    sync_short = str(sync_chat["id"])[:8]
                    cc_follow_payload = {
                        "steps": [
                            [
                                {
                                    "name": "Send_Agent_Message",
                                    "args": {
                                        "to": sync_short,
                                        "message": '[CASE:RW_SCRIPT] {"steps": [], "reply": "FOLLOWUP_REPLY_OK"}',
                                        "wait": True,
                                    },
                                }
                            ]
                        ],
                        "reply": "Followup finished.",
                    }
                    cc_f_code, cc_f_ev, cc_f_err = http_sse(
                        base_url,
                        f"/api/chats/{cc_owner_id}/send",
                        {"content": "[CASE:RW_SCRIPT] " + json.dumps(cc_follow_payload)},
                        timeout=20.0,
                    )
                    cc_f_tcr = [p for n, p in cc_f_ev if n == "tool_call_result"]
                    cc_f_out = str(cc_f_tcr[0].get("result", "")) if cc_f_tcr else ""
                    cc_f_ok = (
                        cc_f_code == 200
                        and cc_f_err is None
                        and bool(cc_f_tcr)
                        and not bool(cc_f_tcr[0].get("is_error", True))
                        and "FOLLOWUP_REPLY_OK" in cc_f_out
                    )

                logger.check(
                    "create_chat_sync_wait_and_followup: wait=true returns first turn output, reuses existing project by name, and Send_Agent_Message works by short ID",
                    cc_s_code == 200
                    and cc_s_err is None
                    and not cc_s_is_err
                    and "SYNC_FIRST_TURN_OK" in cc_s_out
                    and "(created)" not in cc_s_out
                    and isinstance(projs_after_sync, list)
                    and len(projs_after_sync) == proj_count_before_sync
                    and sync_chat is not None
                    and cc_f_ok,
                    f"s_code={cc_s_code} s_is_err={cc_s_is_err} projs={len(projs_after_sync) if isinstance(projs_after_sync, list) else -1}/{proj_count_before_sync} f_ok={cc_f_ok} s_out={cc_s_out[:180]!r} f_out={cc_f_out[:180]!r}",
                )

                # 3) Subagent permission checks: default subagent denied Create_Chat; granted subagent succeeds
                cc_denied_sub_task = "[CASE:RW_SCRIPT] " + json.dumps(
                    {
                        "steps": [
                            [
                                {
                                    "name": "Create_Chat",
                                    "args": {
                                        "project": "AutoCreatedProj",
                                        "title": "Denied Subagent Chat",
                                        "model": "mock-fast-v1",
                                        "prompt": "Should never execute",
                                    },
                                }
                            ]
                        ],
                        "reply": "Subagent tried Create_Chat.",
                    }
                )
                cc_granted_sub_task = "[CASE:RW_SCRIPT] " + json.dumps(
                    {
                        "steps": [
                            [
                                {
                                    "name": "Create_Chat",
                                    "args": {
                                        "project": "AutoCreatedProj",
                                        "title": "Granted Subagent Chat",
                                        "model": "mock-fast-v1",
                                        "prompt": '[CASE:RW_SCRIPT] {"steps": [], "reply": "SUB_GRANTED_CHAT_OK"}',
                                        "wait": True,
                                    },
                                }
                            ]
                        ],
                        "reply": "Subagent created standalone chat.",
                    }
                )
                cc_perm_payload = {
                    "steps": [
                        [
                            {
                                "name": "Spawn_Subagent",
                                "args": {
                                    "name": "no-create-worker",
                                    "task": cc_denied_sub_task,
                                    "wait": True,
                                },
                            },
                            {
                                "name": "Spawn_Subagent",
                                "args": {
                                    "name": "can-create-worker",
                                    "can_create_chat": True,
                                    "task": cc_granted_sub_task,
                                    "wait": True,
                                },
                            },
                        ]
                    ],
                    "reply": "Subagent permission checks done.",
                }
                cc_p_code, cc_p_ev, cc_p_err = http_sse(
                    base_url,
                    f"/api/chats/{cc_owner_id}/send",
                    {"content": "[CASE:RW_SCRIPT] " + json.dumps(cc_perm_payload)},
                    timeout=25.0,
                )
                _, chats_after_sub_perm = http_json(base_url, "GET", "/api/chats")
                denied_exists = any(
                    c.get("title") == "Denied Subagent Chat"
                    for c in (chats_after_sub_perm if isinstance(chats_after_sub_perm, list) else [])
                )
                granted_chat = next(
                    (
                        c
                        for c in (chats_after_sub_perm if isinstance(chats_after_sub_perm, list) else [])
                        if c.get("title") == "Granted Subagent Chat"
                    ),
                    None,
                )
                granted_chat_ok = False
                if granted_chat:
                    _, gc_det = http_json(base_url, "GET", f"/api/chats/{granted_chat['id']}")
                    gc_msgs = gc_det.get("messages", []) if isinstance(gc_det, dict) else []
                    granted_chat_ok = any(
                        m.get("role") == "assistant" and "SUB_GRANTED_CHAT_OK" in str(m.get("content", ""))
                        for m in gc_msgs
                    )

                logger.check(
                    "create_chat_subagent_permissions: default subagent cannot Create_Chat, explicit can_create_chat=true subagent creates full standard root chat",
                    cc_p_code == 200
                    and cc_p_err is None
                    and not denied_exists
                    and granted_chat is not None
                    and granted_chat.get("can_spawn") is True
                    and granted_chat.get("can_create_chat") is True
                    and granted_chat.get("read_only") is False
                    and granted_chat.get("include_rules") is True
                    and granted_chat.get("parent_chat_id") is None
                    and granted_chat_ok,
                    f"p_code={cc_p_code} p_err={cc_p_err} denied_exists={denied_exists} granted_chat={granted_chat is not None} gc_ok={granted_chat_ok}",
                )

            # =====================================================================
            # Section K: Subagent Templates (config/subagents/*.md), Wildcards & denied_tools
            # =====================================================================
            logger.info("\n=== Section K: Subagent Templates, Wildcards & denied_tools ===")
            subagents_tpl_dir = os.path.join(test_config_dir, "subagents")
            logger.check(
                "startup auto-creates config/subagents directory",
                os.path.isdir(subagents_tpl_dir),
                f"dir={subagents_tpl_dir}",
            )

            tpl_guard_path = os.path.join(subagents_tpl_dir, "tpl_guard.md")
            tpl_guard_content = (
                "---\n"
                "name: tpl_guard\n"
                "description: Guarded template worker\n"
                "model: mock-fast-v1\n"
                "reasoning: low\n"
                "read_only: false\n"
                "can_spawn: false\n"
                "include_rules: false\n"
                "wait: true\n"
                "delete: false\n"
                "allowed_tools:\n"
                "  - \"*_File\"\n"
                "  - Grep\n"
                "denied_tools:\n"
                "  - Delete_File\n"
                "---\n"
                "Follow template guard instructions strictly.\n"
            )
            try:
                with open(tpl_guard_path, "w", encoding="utf-8") as f:
                    f.write(tpl_guard_content)
                time.sleep(0.08)

                def _k_tool_names(req: dict) -> set[str]:
                    return {
                        t.get("function", {}).get("name", "")
                        for t in (req.get("body", {}).get("tools") or [])
                        if isinstance(t, dict)
                    }

                _, chat_k_parent = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "medium"},
                )
                parent_k_id = chat_k_parent["id"]

                # Turn K1: hot-loaded template appears in parent system prompt; subagent inherits
                # wildcard allowed_tools (*_File) while denied_tools (Delete_File) overrides it.
                sub_k1_inner = {
                    "steps": [
                        [
                            {
                                "name": "Delete_File",
                                "args": {"path": "nonexistent_k1.txt"},
                            }
                        ]
                    ],
                    "reply": "K1_SUB_DONE",
                }
                parent_k1_spec = {
                    "steps": [
                        [
                            {
                                "name": "Spawn_Subagent",
                                "args": {
                                    "template": "tpl_guard",
                                    "task": f"[CASE:RW_SCRIPT]{json.dumps(sub_k1_inner)}",
                                },
                            }
                        ]
                    ],
                    "reply": "K1_PARENT_DONE",
                }
                req_idx_k1 = len(mock_state.snapshot_chats())
                st_k1, events_k1, err_k1 = http_sse(
                    base_url,
                    f"/api/chats/{parent_k_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(parent_k1_spec)}"},
                )
                k1_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_k1:]
                    if r["body"].get("stream") is True
                ]
                parent_k1_reqs = [
                    r for r in k1_reqs if r.get("headers", {}).get("x-session-id") == parent_k_id
                ]
                sub_k1_reqs = [
                    r for r in k1_reqs if r.get("headers", {}).get("x-session-id") != parent_k_id
                ]
                parent_sys_k1 = ""
                if parent_k1_reqs:
                    for m in parent_k1_reqs[0].get("body", {}).get("messages") or []:
                        if m.get("role") == "system":
                            parent_sys_k1 = str(m.get("content", ""))
                            break
                sub_k1_tools = _k_tool_names(sub_k1_reqs[0]) if sub_k1_reqs else set()
                sub_k1_denied_err = any(
                    any(
                        "denied_tools" in str(m.get("content", ""))
                        for m in (r.get("body", {}).get("messages") or [])
                        if m.get("role") == "tool"
                    )
                    for r in sub_k1_reqs
                )
                _, swarm_k1 = http_json(base_url, "GET", f"/api/chats/{parent_k_id}/subagents")
                sub_k1_row = next(
                    (
                        s
                        for s in (swarm_k1.get("subagents", []) if isinstance(swarm_k1, dict) else [])
                        if s.get("agent_name") == "tpl_guard"
                    ),
                    None,
                )
                logger.check(
                    "subagent template hot-loads into <agent_network>, inherits role/model/reasoning/wildcards, and denied_tools overrides allowed_tools",
                    st_k1 == 200
                    and err_k1 is None
                    and any(n == "done" for n, _ in events_k1)
                    and "Subagent templates" in parent_sys_k1
                    and "`tpl_guard`" in parent_sys_k1
                    and "denied_tools=[Delete_File]" in parent_sys_k1
                    and "Read_File" in sub_k1_tools
                    and "Write_File" in sub_k1_tools
                    and "Grep" in sub_k1_tools
                    and "Delete_File" not in sub_k1_tools
                    and "Powershell" not in sub_k1_tools
                    and sub_k1_denied_err
                    and sub_k1_row is not None
                    and sub_k1_row.get("reasoning") == "low"
                    and sub_k1_row.get("can_spawn") is False
                    and sub_k1_row.get("allowed_tools") == ["*_File", "Grep"]
                    and sub_k1_row.get("denied_tools") == ["Delete_File"]
                    and sub_k1_row.get("agent_role") == "Follow template guard instructions strictly.",
                    f"st={st_k1} err={err_k1} sys_has_tpl={'`tpl_guard`' in parent_sys_k1} sub_tools={sorted(sub_k1_tools)} denied_err={sub_k1_denied_err} row={sub_k1_row}",
                )

                # Turn K2: one-off overrides apply only to this spawn without modifying tpl_guard.md,
                # and unknown template fails closed listing available templates.
                sub_k2_inner = {
                    "steps": [],
                    "reply": "K2_OVERRIDE_DONE",
                }
                parent_k2_spec = {
                    "steps": [
                        [
                            {
                                "name": "Spawn_Subagent",
                                "args": {
                                    "template": "tpl_guard",
                                    "name": "tpl-override",
                                    "reasoning": "high",
                                    "denied_tools": [],
                                    "role": "One-off override role",
                                    "task": f"[CASE:RW_SCRIPT]{json.dumps(sub_k2_inner)}",
                                },
                            },
                            {
                                "name": "Spawn_Subagent",
                                "args": {
                                    "template": "no_such_template_xyz",
                                    "task": "Should fail",
                                },
                            },
                        ]
                    ],
                    "reply": "K2_PARENT_DONE",
                }
                req_idx_k2 = len(mock_state.snapshot_chats())
                st_k2, events_k2, err_k2 = http_sse(
                    base_url,
                    f"/api/chats/{parent_k_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(parent_k2_spec)}"},
                )
                k2_results = [
                    p for n, p in events_k2 if n == "tool_call_result" and isinstance(p, dict)
                ]
                k2_unknown_res = next(
                    (p for p in k2_results if p.get("id") == "call_rw_0_1"), {}
                )
                k2_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_k2:]
                    if r["body"].get("stream") is True
                ]
                sub_k2_reqs = [
                    r for r in k2_reqs if r.get("headers", {}).get("x-session-id") != parent_k_id
                ]
                sub_k2_tools = _k_tool_names(sub_k2_reqs[0]) if sub_k2_reqs else set()
                _, swarm_k2 = http_json(base_url, "GET", f"/api/chats/{parent_k_id}/subagents")
                sub_k2_row = next(
                    (
                        s
                        for s in (swarm_k2.get("subagents", []) if isinstance(swarm_k2, dict) else [])
                        if s.get("agent_name") == "tpl-override"
                    ),
                    None,
                )
                with open(tpl_guard_path, "r", encoding="utf-8") as f:
                    tpl_disk_after = f.read()
                logger.check(
                    "subagent template one-off overrides leave .md file untouched and unknown template errors cleanly",
                    st_k2 == 200
                    and err_k2 is None
                    and any(n == "done" for n, _ in events_k2)
                    and sub_k2_row is not None
                    and sub_k2_row.get("reasoning") == "high"
                    and sub_k2_row.get("can_spawn") is False
                    and sub_k2_row.get("denied_tools") is None
                    and sub_k2_row.get("agent_role") == "One-off override role"
                    and "Delete_File" in sub_k2_tools
                    and "Powershell" not in sub_k2_tools
                    and k2_unknown_res.get("is_error") is True
                    and "Unknown subagent template" in str(k2_unknown_res.get("result", ""))
                    and "tpl_guard" in str(k2_unknown_res.get("result", ""))
                    and tpl_disk_after == tpl_guard_content,
                    f"st={st_k2} err={err_k2} row={sub_k2_row} sub_k2_tools={sorted(sub_k2_tools)} unknown={k2_unknown_res}",
                )
            finally:
                if os.path.exists(tpl_guard_path):
                    os.remove(tpl_guard_path)

            test_turn_file_changes_and_viewer(base_url, provider_id, logger)
            test_subagent_matryoshka_and_slot_fairness(base_url, provider_id, logger)
            test_localhost_browser_proxy(base_url, logger)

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
            if events_sub is not None:
                events_sub.stop()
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

            run_frontend_hmr_check(logger)
            run_frontend_draft_persistence_check(logger)
            run_frontend_send_failure_restore_check(logger)
            run_frontend_compact_check(logger)
            run_frontend_stop_steer_and_side_rewind_check(logger)
            run_frontend_sync_regression_check(logger)
            run_frontend_perf_store_check(logger)


def test_turn_file_changes_and_viewer(
    base_url: str, provider_id: str, logger: SuiteLogger
) -> None:
    logger.info("\n=== Turn File Changes & File Viewer (/api/files/read) ===")

    def _index_changes(changes: object) -> dict[str, dict]:
        if not isinstance(changes, list):
            return {}
        out: dict[str, dict] = {}
        for item in changes:
            if isinstance(item, dict) and isinstance(item.get("path"), str):
                key = os.path.basename(item["path"]).lower()
                out[key] = item
        return out

    def _read_viewer(path_param: str, cid: str | None) -> tuple[int, object]:
        params = {"path": path_param}
        if cid is not None:
            params["chat_id"] = cid
        qs = urllib.parse.urlencode(params)
        return http_json(base_url, "GET", f"/api/files/read?{qs}")

    with temp_dir_force(prefix="h2k_file_changes_") as tmp_root:
        proj_dir = os.path.join(tmp_root, "viewer proj")
        os.makedirs(proj_dir, exist_ok=True)
        proj_id: str | None = None
        chat_id: str | None = None
        try:
            p_code, proj = http_json(
                base_url,
                "POST",
                "/api/projects",
                {"name": "FileChangesProj", "path": proj_dir},
            )
            proj_id = proj.get("id") if isinstance(proj, dict) else None
            c_code, chat = http_json(
                base_url,
                "POST",
                "/api/chats",
                {
                    "provider_id": provider_id,
                    "model": "mock-fast-v1",
                    "reasoning": "medium",
                    "project_id": proj_id,
                },
            )
            chat_id = chat.get("id") if isinstance(chat, dict) else None
            logger.check(
                "file_changes: temp project and chat created",
                p_code in (200, 201)
                and c_code in (200, 201)
                and bool(proj_id)
                and bool(chat_id),
                f"p_code={p_code} c_code={c_code} proj_id={proj_id} chat_id={chat_id}",
            )
            if not chat_id:
                return

            # Turn 1: Write 4 files, Edit app.rs (+2 net lines), Delete temp.txt (ephemeral), Move notes.txt -> renamed.txt
            app_rs_initial = (
                "fn main() {\n"
                "    let a = 1;\n"
                "    let b = 2;\n"
                "    let c = a + b;\n"
                '    println!("{}", c);\n'
                "}\n"
            )
            readme_initial = (
                "# Demo Project\n"
                "Overview line 2\n"
                "Details line 3\n"
                "Footer line 4\n"
            )
            notes_initial = "note 1\nnote 2\nnote 3\n"
            temp_initial = "temp 1\ntemp 2\n"

            t1_spec = {
                "steps": [
                    [
                        {"name": "Write_File", "args": {"path": "app.rs", "content": app_rs_initial}},
                        {"name": "Write_File", "args": {"path": "README.md", "content": readme_initial}},
                        {"name": "Write_File", "args": {"path": "notes.txt", "content": notes_initial}},
                        {"name": "Write_File", "args": {"path": "temp.txt", "content": temp_initial}},
                    ],
                    [
                        {
                            "name": "Edit_File",
                            "args": {
                                "path": "app.rs",
                                "target": "    let a = 1;\n    let b = 2;\n",
                                "replacement": (
                                    "    let a = 10;\n"
                                    "    let b = 20;\n"
                                    "    let x = 30;\n"
                                    "    let y = 40;\n"
                                ),
                            },
                        },
                        {"name": "Delete_File", "args": {"path": "temp.txt"}},
                        {
                            "name": "Move_File",
                            "args": {"source": "notes.txt", "destination": "renamed.txt"},
                        },
                    ],
                ],
                "reply": "TURN1_FILES_DONE",
            }
            st_t1, events_t1, err_t1 = http_sse(
                base_url,
                f"/api/chats/{chat_id}/send",
                {"content": f"[CASE:RW_SCRIPT]{json.dumps(t1_spec)}"},
            )
            done_t1 = next(
                (p for n, p in events_t1 if n == "done" and isinstance(p, dict)), {}
            )
            done_t1_changes = done_t1.get("message", {}).get("file_changes", [])
            _, detail_t1 = http_json(base_url, "GET", f"/api/chats/{chat_id}")
            msgs_t1 = detail_t1.get("messages", []) if isinstance(detail_t1, dict) else []
            asst_t1 = [m for m in msgs_t1 if m.get("role") == "assistant"]
            db_t1_changes = asst_t1[-1].get("file_changes", []) if asst_t1 else []

            def _t1_changes_ok(changes: object) -> bool:
                if not isinstance(changes, list) or len(changes) != 3:
                    return False
                by_name = _index_changes(changes)
                if "temp.txt" in by_name or "notes.txt" in by_name:
                    return False
                app_c = by_name.get("app.rs") or {}
                rm_c = by_name.get("readme.md") or {}
                rn_c = by_name.get("renamed.txt") or {}
                return (
                    app_c.get("change_kind") == "created"
                    and app_c.get("added_lines") == 8
                    and app_c.get("removed_lines") == 0
                    and rm_c.get("change_kind") == "created"
                    and rm_c.get("added_lines") == 4
                    and rm_c.get("removed_lines") == 0
                    and rn_c.get("change_kind") == "created"
                    and rn_c.get("added_lines") == 3
                    and rn_c.get("removed_lines") == 0
                )

            logger.check(
                "file_changes: Turn 1 net diff in SSE done and GET /api/chats/:id tracks created/edited/moved and drops ephemeral files",
                st_t1 == 200
                and err_t1 is None
                and _t1_changes_ok(done_t1_changes)
                and _t1_changes_ok(db_t1_changes),
                f"st={st_t1} err={err_t1} done={done_t1_changes} db={db_t1_changes}",
            )

            # /api/files/read checks after Turn 1
            rc_app, rv_app = _read_viewer("app.rs", chat_id)
            logger.check(
                "file_viewer: GET /api/files/read on app.rs returns rust, non-markdown, 8 lines",
                rc_app == 200
                and isinstance(rv_app, dict)
                and rv_app.get("status") == "ok"
                and rv_app.get("language") == "rust"
                and rv_app.get("is_markdown") is False
                and rv_app.get("line_count") == 8
                and "let x = 30;" in str(rv_app.get("content", "")),
                f"rc={rc_app} rv={rv_app}",
            )

            rc_md, rv_md = _read_viewer("README.md", chat_id)
            logger.check(
                "file_viewer: GET /api/files/read on README.md returns markdown with is_markdown=True",
                rc_md == 200
                and isinstance(rv_md, dict)
                and rv_md.get("status") == "ok"
                and rv_md.get("language") == "markdown"
                and rv_md.get("is_markdown") is True
                and rv_md.get("line_count") == 4,
                f"rc={rc_md} rv={rv_md}",
            )

            rc_txt, rv_txt = _read_viewer("renamed.txt", chat_id)
            logger.check(
                "file_viewer: GET /api/files/read on renamed.txt returns plaintext with is_markdown=False",
                rc_txt == 200
                and isinstance(rv_txt, dict)
                and rv_txt.get("status") == "ok"
                and rv_txt.get("language") == "plaintext"
                and rv_txt.get("is_markdown") is False
                and rv_txt.get("line_count") == 3,
                f"rc={rc_txt} rv={rv_txt}",
            )

            abs_app_rs = os.path.join(proj_dir, "app.rs").replace("\\", "/")
            file_uri = "file:///" + urllib.parse.quote(abs_app_rs, safe="/:") + "#L2-L5"
            rc_uri, rv_uri = _read_viewer(file_uri, None)
            logger.check(
                "file_viewer: GET /api/files/read resolves percent-encoded file:///...#L2-L5 URI",
                rc_uri == 200
                and "%20" in file_uri
                and isinstance(rv_uri, dict)
                and rv_uri.get("status") == "ok"
                and rv_uri.get("language") == "rust"
                and rv_uri.get("line_count") == 8,
                f"uri={file_uri} rc={rc_uri} rv={rv_uri}",
            )

            rc_miss, rv_miss = _read_viewer("nonexistent_missing_file.rs", chat_id)
            logger.check(
                "file_viewer: GET /api/files/read on nonexistent file returns status=deleted",
                rc_miss == 200
                and isinstance(rv_miss, dict)
                and rv_miss.get("status") == "deleted",
                f"rc={rc_miss} rv={rv_miss}",
            )

            bin_path = os.path.join(proj_dir, "sample.bin")
            with open(bin_path, "wb") as bf:
                bf.write(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
            rc_bin, rv_bin = _read_viewer("sample.bin", chat_id)
            logger.check(
                "file_viewer: GET /api/files/read on binary file with NUL byte returns status=binary",
                rc_bin == 200
                and isinstance(rv_bin, dict)
                and rv_bin.get("status") == "binary"
                and rv_bin.get("content") is None,
                f"rc={rc_bin} rv={rv_bin}",
            )

            # HTML Preview E2E: /api/files/read is_html + /api/files/preview/* assets/MIME/no-store/Range/redirect
            site_dir = os.path.join(proj_dir, "site")
            os.makedirs(os.path.join(site_dir, "css"), exist_ok=True)
            os.makedirs(os.path.join(site_dir, "js"), exist_ok=True)
            os.makedirs(os.path.join(site_dir, "assets"), exist_ok=True)
            os.makedirs(os.path.join(site_dir, "sub"), exist_ok=True)
            html_file = os.path.join(site_dir, "index.html")
            css_file = os.path.join(site_dir, "css", "style.css")
            mjs_file = os.path.join(site_dir, "js", "app.mjs")
            png_file = os.path.join(site_dir, "assets", "logo.png")
            sub_dir = os.path.join(site_dir, "sub")
            with open(html_file, "w", encoding="utf-8") as hf:
                hf.write(
                    '<!doctype html><html><head>'
                    '<link rel="stylesheet" href="/css/style.css">'
                    '<script type="module" src="./js/app.mjs"></script>'
                    '</head><body><script>const raw = \'<img src="/assets/logo.png">\';</script></body></html>'
                )
            with open(css_file, "w", encoding="utf-8") as cf:
                cf.write("body { background: url('/assets/logo.png'); color: #222; }\n")
            with open(mjs_file, "w", encoding="utf-8") as jf:
                jf.write("export const answer = 42;\n")
            with open(png_file, "wb") as pf:
                pf.write(b"\x89PNG\r\n\x1a\nPREVIEWPNG")
            with open(os.path.join(sub_dir, "index.html"), "w", encoding="utf-8") as sf:
                sf.write("<h1>Subpage</h1>")

            rc_html_read, rv_html_read = _read_viewer("site/index.html", chat_id)
            logger.check(
                "file_viewer: GET /api/files/read detects HTML files with is_html=True and language=xml",
                rc_html_read == 200
                and isinstance(rv_html_read, dict)
                and rv_html_read.get("status") == "ok"
                and rv_html_read.get("language") == "xml"
                and rv_html_read.get("is_markdown") is False
                and rv_html_read.get("is_html") is True,
                f"rc={rc_html_read} rv={rv_html_read}",
            )

            def _preview_url_for(abs_path: str) -> str:
                norm = abs_path.replace("\\", "/").lstrip("/")
                parts = norm.split("/")
                encoded = []
                for idx, seg in enumerate(parts):
                    if not seg:
                        continue
                    if idx == 0 and len(seg) == 2 and seg[0].isalpha() and seg[1] == ":":
                        encoded.append(seg)
                    else:
                        encoded.append(urllib.parse.quote(seg, safe="-._~"))
                return "/api/files/preview/" + "/".join(encoded)

            class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
                def redirect_request(self, req, fp, code, msg, headers, newurl):
                    return None

            _no_redirect_opener = urllib.request.build_opener(_NoRedirectHandler)

            def _fetch_preview(rel_url: str, extra_headers: dict[str, str] | None = None) -> tuple[int, dict[str, str], bytes]:
                req = urllib.request.Request(f"{base_url}{rel_url}", headers=extra_headers or {})
                try:
                    with _no_redirect_opener.open(req, timeout=10) as resp:
                        hdrs = {k.lower(): v for k, v in resp.headers.items()}
                        return resp.status, hdrs, resp.read()
                except urllib.error.HTTPError as e:
                    hdrs = {k.lower(): v for k, v in e.headers.items()}
                    return e.code, hdrs, e.read()

            html_preview_url = _preview_url_for(html_file)
            css_preview_url = _preview_url_for(css_file)
            mjs_preview_url = _preview_url_for(mjs_file)
            png_preview_url = _preview_url_for(png_file)
            sub_preview_url = _preview_url_for(sub_dir)

            p_code, p_hdrs, p_body = _fetch_preview(html_preview_url)
            p_text = p_body.decode("utf-8", errors="replace")
            logger.check(
                "file_viewer: GET /api/files/preview serves HTML with no-store, rewritten root-relative CSS, and intact JS",
                p_code == 200
                and p_hdrs.get("content-type") == "text/html; charset=utf-8"
                and "no-store" in p_hdrs.get("cache-control", "")
                and css_preview_url in p_text
                and 'src="./js/app.mjs"' in p_text
                and 'const raw = \'<img src="/assets/logo.png">\';' in p_text,
                f"code={p_code} hdrs={p_hdrs} body={p_text[:300]}",
            )

            c_code_css, c_hdrs_css, c_body_css = _fetch_preview(
                css_preview_url, {"Referer": f"{base_url}{html_preview_url}"}
            )
            c_text_css = c_body_css.decode("utf-8", errors="replace")
            logger.check(
                "file_viewer: GET /api/files/preview serves CSS with text/css MIME and Referer root-relative url()",
                c_code_css == 200
                and c_hdrs_css.get("content-type") == "text/css; charset=utf-8"
                and "no-store" in c_hdrs_css.get("cache-control", "")
                and png_preview_url in c_text_css,
                f"code={c_code_css} hdrs={c_hdrs_css} body={c_text_css[:200]}",
            )

            j_code, j_hdrs, j_body = _fetch_preview(mjs_preview_url)
            logger.check(
                "file_viewer: GET /api/files/preview serves ES module .mjs with strict text/javascript MIME",
                j_code == 200
                and j_hdrs.get("content-type") == "text/javascript; charset=utf-8"
                and "no-store" in j_hdrs.get("cache-control", "")
                and b"export const answer = 42;" in j_body,
                f"code={j_code} hdrs={j_hdrs}",
            )

            img_code, img_hdrs, img_body = _fetch_preview(png_preview_url, {"Range": "bytes=0-3"})
            logger.check(
                "file_viewer: GET /api/files/preview supports Range 206 Partial Content and exact image/png MIME",
                img_code == 206
                and img_hdrs.get("content-type") == "image/png"
                and img_body == b"\x89PNG",
                f"code={img_code} hdrs={img_hdrs} body={img_body!r}",
            )

            r_code, r_hdrs, _ = _fetch_preview(sub_preview_url)
            s_code, s_hdrs, s_body = _fetch_preview(f"{sub_preview_url}/")
            m_code, m_hdrs, _ = _fetch_preview(_preview_url_for(os.path.join(site_dir, "missing.js")))
            logger.check(
                "file_viewer: GET /api/files/preview redirects dir index (307->200) and returns 404 no-store on missing",
                r_code == 307
                and r_hdrs.get("location") == f"{sub_preview_url}/"
                and s_code == 200
                and s_body == b"<h1>Subpage</h1>"
                and m_code == 404
                and "no-store" in m_hdrs.get("cache-control", ""),
                f"r={r_code}/{r_hdrs.get('location')} s={s_code} m={m_code}",
            )

            # Turn 2: Edit app.rs (+1 -2), Spawn_Subagent(wait=True) writing sub_helper.ts (5 lines), Delete README.md (+0 -4)
            sub_helper_content = (
                "export function helper(n: number): number {\n"
                "  const doubled = n * 2;\n"
                "  const bumped = doubled + 1;\n"
                "  return bumped;\n"
                "}\n"
            )
            sub_t2_script = {
                "steps": [
                    [
                        {
                            "name": "Write_File",
                            "args": {"path": "sub_helper.ts", "content": sub_helper_content},
                        }
                    ]
                ],
                "reply": "SUB_T2_DONE",
            }
            t2_spec = {
                "steps": [
                    [
                        {
                            "name": "Edit_File",
                            "args": {
                                "path": "app.rs",
                                "target": "    let x = 30;\n    let y = 40;\n",
                                "replacement": "    let z = 70;\n",
                            },
                        },
                        {
                            "name": "Spawn_Subagent",
                            "args": {
                                "name": "fc-helper",
                                "wait": True,
                                "can_spawn": False,
                                "task": f"[CASE:RW_SCRIPT]{json.dumps(sub_t2_script)}",
                            },
                        },
                        {"name": "Delete_File", "args": {"path": "README.md"}},
                    ]
                ],
                "reply": "TURN2_FILES_DONE",
            }
            st_t2, events_t2, err_t2 = http_sse(
                base_url,
                f"/api/chats/{chat_id}/send",
                {"content": f"[CASE:RW_SCRIPT]{json.dumps(t2_spec)}"},
            )
            done_t2 = next(
                (p for n, p in events_t2 if n == "done" and isinstance(p, dict)), {}
            )
            done_t2_changes = done_t2.get("message", {}).get("file_changes", [])
            _, detail_t2 = http_json(base_url, "GET", f"/api/chats/{chat_id}")
            msgs_t2 = detail_t2.get("messages", []) if isinstance(detail_t2, dict) else []
            asst_t2 = [m for m in msgs_t2 if m.get("role") == "assistant"]
            db_t2_changes = asst_t2[-1].get("file_changes", []) if len(asst_t2) >= 2 else []

            def _t2_changes_ok(changes: object) -> bool:
                if not isinstance(changes, list) or len(changes) != 3:
                    return False
                by_name = _index_changes(changes)
                app_c = by_name.get("app.rs") or {}
                rm_c = by_name.get("readme.md") or {}
                sub_c = by_name.get("sub_helper.ts") or {}
                return (
                    app_c.get("change_kind") == "modified"
                    and app_c.get("added_lines") == 1
                    and app_c.get("removed_lines") == 2
                    and rm_c.get("change_kind") == "deleted"
                    and rm_c.get("added_lines") == 0
                    and rm_c.get("removed_lines") == 4
                    and sub_c.get("change_kind") == "created"
                    and sub_c.get("added_lines") == 5
                    and sub_c.get("removed_lines") == 0
                )

            logger.check(
                "file_changes: Turn 2 bubbles subagent edits into main turn alongside parent edits/deletes",
                st_t2 == 200
                and err_t2 is None
                and _t2_changes_ok(done_t2_changes)
                and _t2_changes_ok(db_t2_changes),
                f"st={st_t2} err={err_t2} done={done_t2_changes} db={db_t2_changes}",
            )

            rc_rm_del, rv_rm_del = _read_viewer("README.md", chat_id)
            logger.check(
                "file_viewer: GET /api/files/read on deleted README.md returns status=deleted",
                rc_rm_del == 200
                and isinstance(rv_rm_del, dict)
                and rv_rm_del.get("status") == "deleted",
                f"rc={rc_rm_del} rv={rv_rm_del}",
            )

            # Rewind Turn 2: restores app.rs and README.md, keeps Turn 1 file_changes intact, drops Turn 2 records
            user_msgs_t2 = [m for m in msgs_t2 if m.get("role") == "user"]
            t2_user_seq = user_msgs_t2[1].get("seq") if len(user_msgs_t2) >= 2 else 3
            rw_code, rw_body = http_json(
                base_url,
                "POST",
                f"/api/chats/{chat_id}/rewind",
                {"message_seq": t2_user_seq},
            )
            app_disk_after_rw = ""
            app_disk_path = os.path.join(proj_dir, "app.rs")
            if os.path.isfile(app_disk_path):
                with open(app_disk_path, "r", encoding="utf-8") as f:
                    app_disk_after_rw = f.read()
            readme_disk_after_rw = ""
            readme_disk_path = os.path.join(proj_dir, "README.md")
            if os.path.isfile(readme_disk_path):
                with open(readme_disk_path, "r", encoding="utf-8") as f:
                    readme_disk_after_rw = f.read()
            _, detail_after_rw = http_json(base_url, "GET", f"/api/chats/{chat_id}")
            msgs_after_rw = (
                detail_after_rw.get("messages", [])
                if isinstance(detail_after_rw, dict)
                else []
            )
            asst_after_rw = [m for m in msgs_after_rw if m.get("role") == "assistant"]
            t1_changes_after_rw = (
                asst_after_rw[0].get("file_changes", []) if len(asst_after_rw) == 1 else []
            )
            rc_rm_restored, rv_rm_restored = _read_viewer("README.md", chat_id)
            logger.check(
                "file_changes: rewind of Turn 2 restores app.rs & README.md, preserves Turn 1 file_changes, and drops Turn 2 records",
                rw_code == 200
                and "let x = 30;" in app_disk_after_rw
                and "let y = 40;" in app_disk_after_rw
                and "let z = 70;" not in app_disk_after_rw
                and readme_disk_after_rw == readme_initial
                and rc_rm_restored == 200
                and isinstance(rv_rm_restored, dict)
                and rv_rm_restored.get("status") == "ok"
                and len(msgs_after_rw) == 2
                and len(asst_after_rw) == 1
                and _t1_changes_ok(t1_changes_after_rw),
                f"rw_code={rw_code} rw_body={rw_body} msgs={len(msgs_after_rw)} t1_after={t1_changes_after_rw} rm_rv={rv_rm_restored}",
            )
        finally:
            if chat_id:
                http_json(base_url, "DELETE", f"/api/chats/{chat_id}")
            if proj_id:
                http_json(base_url, "DELETE", f"/api/projects/{proj_id}")


def test_subagent_matryoshka_and_slot_fairness(
    base_url: str,
    provider_id: str,
    logger: SuiteLogger,
) -> None:
    logger.info("\n=== Subagent Matryoshka Deadlock Immunity & Cross-Chat Slot Fairness E2E ===")
    heavy_chat_id: str | None = None
    peer_chat_id: str | None = None
    try:
        c1_code, c1 = http_json(
            base_url,
            "POST",
            "/api/chats",
            {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "off"},
        )
        c2_code, c2 = http_json(
            base_url,
            "POST",
            "/api/chats",
            {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "off"},
        )
        heavy_chat_id = c1.get("id") if isinstance(c1, dict) else None
        peer_chat_id = c2.get("id") if isinstance(c2, dict) else None
        if not (c1_code in (200, 201) and c2_code in (200, 201) and heavy_chat_id and peer_chat_id):
            logger.check(
                "matryoshka_e2e: created heavy and peer root chats",
                False,
                f"c1={c1_code} c2={c2_code}",
            )
            return

        # 10 parallel parents (> default 8 slots) each synchronously spawning a delete=true leaf child.
        parent_count = 10
        leaf_spec = {
            "delay_ms": 40,
            "steps": [],
            "reply": "MATRYOSHKA_LEAF_OK",
        }
        parent_calls = []
        for idx in range(parent_count):
            parent_spec = {
                "delay_ms": 40,
                "steps": [
                    [
                        {
                            "name": "Spawn_Subagent",
                            "args": {
                                "name": f"leaf-{idx}",
                                "task": "[CASE:RW_SCRIPT] " + json.dumps(leaf_spec),
                                "wait": True,
                                "can_spawn": False,
                                "include_rules": False,
                                "delete": True,
                            },
                        }
                    ]
                ],
                "reply": f"MATRYOSHKA_PARENT_DONE_{idx}",
            }
            parent_calls.append(
                {
                    "name": "Spawn_Subagent",
                    "args": {
                        "name": f"mat-parent-{idx}",
                        "task": "[CASE:RW_SCRIPT] " + json.dumps(parent_spec),
                        "wait": True,
                        "can_spawn": True,
                        "include_rules": False,
                        "delete": False,
                    },
                }
            )
        heavy_root_spec = {
            "delay_ms": 15,
            "steps": [parent_calls],
            "reply": "MATRYOSHKA_ROOT_DONE",
        }

        peer_worker_spec = {
            "delay_ms": 40,
            "steps": [],
            "reply": "PEER_WORKER_OK",
        }
        peer_root_spec = {
            "delay_ms": 15,
            "steps": [
                [
                    {
                        "name": "Spawn_Subagent",
                        "args": {
                            "name": "peer-worker-0",
                            "task": "[CASE:RW_SCRIPT] " + json.dumps(peer_worker_spec),
                            "wait": True,
                            "can_spawn": False,
                            "include_rules": False,
                            "delete": True,
                        },
                    },
                    {
                        "name": "Spawn_Subagent",
                        "args": {
                            "name": "peer-worker-1",
                            "task": "[CASE:RW_SCRIPT] " + json.dumps(peer_worker_spec),
                            "wait": True,
                            "can_spawn": False,
                            "include_rules": False,
                            "delete": True,
                        },
                    },
                ]
            ],
            "reply": "PEER_ROOT_DONE",
        }

        results: dict[str, tuple[int, list[tuple[str, object]], str | None, float]] = {}

        def _run_root(key: str, target_chat_id: str, spec: dict) -> None:
            t0 = time.monotonic()
            st, evs, err = http_sse(
                base_url,
                f"/api/chats/{target_chat_id}/send",
                {"content": "[CASE:RW_SCRIPT] " + json.dumps(spec)},
                timeout=25.0,
            )
            results[key] = (st, evs, err, time.monotonic() - t0)

        t_heavy = threading.Thread(
            target=_run_root, args=("heavy", heavy_chat_id, heavy_root_spec), daemon=True
        )
        t_peer = threading.Thread(
            target=_run_root, args=("peer", peer_chat_id, peer_root_spec), daemon=True
        )
        t_heavy.start()
        time.sleep(0.06)
        t_peer.start()
        t_heavy.join(timeout=30.0)
        t_peer.join(timeout=30.0)

        heavy_res = results.get("heavy")
        peer_res = results.get("peer")
        heavy_ok = False
        peer_ok = False
        heavy_tool_count = 0
        peer_tool_count = 0
        if heavy_res:
            h_st, h_ev, h_err, _ = heavy_res
            h_tool_res = [
                p for n, p in h_ev if n == "tool_call_result" and isinstance(p, dict)
            ]
            heavy_tool_count = len(h_tool_res)
            h_text = "".join(
                str(p.get("delta", ""))
                for n, p in h_ev
                if n == "content" and isinstance(p, dict)
            )
            heavy_ok = (
                h_st == 200
                and h_err is None
                and "MATRYOSHKA_ROOT_DONE" in h_text
                and len(h_tool_res) == parent_count
                and all(
                    not p.get("is_error") and "MATRYOSHKA_PARENT_DONE_" in str(p.get("result", ""))
                    for p in h_tool_res
                )
            )
        if peer_res:
            p_st, p_ev, p_err, _ = peer_res
            p_tool_res = [
                p for n, p in p_ev if n == "tool_call_result" and isinstance(p, dict)
            ]
            peer_tool_count = len(p_tool_res)
            p_text = "".join(
                str(p.get("delta", ""))
                for n, p in p_ev
                if n == "content" and isinstance(p, dict)
            )
            peer_ok = (
                p_st == 200
                and p_err is None
                and "PEER_ROOT_DONE" in p_text
                and len(p_tool_res) == 2
                and all(
                    not p.get("is_error") and "PEER_WORKER_OK" in str(p.get("result", ""))
                    for p in p_tool_res
                )
            )

        _, heavy_subs = http_json(base_url, "GET", f"/api/chats/{heavy_chat_id}/subagents")
        _, peer_subs = http_json(base_url, "GET", f"/api/chats/{peer_chat_id}/subagents")
        heavy_sub_list = heavy_subs.get("subagents", []) if isinstance(heavy_subs, dict) else []
        peer_sub_list = peer_subs.get("subagents", []) if isinstance(peer_subs, dict) else []

        _, activity = http_json(base_url, "GET", "/api/system/activity")
        generating_list = activity.get("generating", []) if isinstance(activity, dict) else None
        active_count = len(generating_list) if isinstance(generating_list, list) else -1

        heavy_dur = f"{heavy_res[3]:.2f}s" if heavy_res else "timeout"
        peer_dur = f"{peer_res[3]:.2f}s" if peer_res else "timeout"
        logger.check(
            "matryoshka_e2e: 10 nested parents (>8 slots) + parallel peer root chat finish without deadlock or zombie leaves",
            heavy_ok
            and peer_ok
            and len(heavy_sub_list) == parent_count
            and len(peer_sub_list) == 0
            and active_count == 0,
            f"heavy_ok={heavy_ok}(tools={heavy_tool_count},dur={heavy_dur}) "
            f"peer_ok={peer_ok}(tools={peer_tool_count},dur={peer_dur}) "
            f"heavy_subs={len(heavy_sub_list)} peer_subs={len(peer_sub_list)} active_count={active_count}",
        )
    finally:
        if heavy_chat_id:
            http_json(base_url, "DELETE", f"/api/chats/{heavy_chat_id}")
        if peer_chat_id:
            http_json(base_url, "DELETE", f"/api/chats/{peer_chat_id}")


def test_localhost_browser_proxy(base_url: str, logger: SuiteLogger) -> None:
    logger.info("\n=== Localhost Browser Port Discovery & Reverse Proxy E2E ===")

    class _DemoLocalHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, format: str, *args: object) -> None:
            return

        def do_GET(self) -> None:
            if self.path == "/":
                cookie = self.headers.get("Cookie", "")
                html = (
                    "<!doctype html><html><head>"
                    '<link rel="stylesheet" href="/style.css">'
                    '<script type="module" src="/app.js"></script>'
                    "</head><body>"
                    f'<a href="/sub">Sub</a><span id="ck">{cookie}</span>'
                    "</body></html>"
                ).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("X-Frame-Options", "DENY")
                self.send_header("Content-Security-Policy", "frame-ancestors 'none'")
                self.send_header(
                    "Set-Cookie",
                    "demo_sid=xyz; Domain=localhost; Path=/; Secure; SameSite=Strict",
                )
                self.send_header("Content-Length", str(len(html)))
                self.end_headers()
                self.wfile.write(html)
            elif self.path == "/style.css":
                css = b"body { background: url('/bg.png'); }"
                self.send_response(200)
                self.send_header("Content-Type", "text/css; charset=utf-8")
                self.send_header("Content-Length", str(len(css)))
                self.end_headers()
                self.wfile.write(css)
            elif self.path == "/app.js":
                js = b'import "/chunk.js"; export const ok = true;'
                self.send_response(200)
                self.send_header("Content-Type", "text/javascript; charset=utf-8")
                self.send_header("Content-Length", str(len(js)))
                self.end_headers()
                self.wfile.write(js)
            elif self.path == "/redir":
                self.send_response(302)
                self.send_header("Location", "/landing?from=redir")
                self.send_header("Content-Length", "0")
                self.end_headers()
            else:
                self.send_response(404)
                self.end_headers()

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length).decode("utf-8", errors="replace")
            payload = json.dumps({"echo": raw}).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    class _NoRedirect(urllib.request.HTTPRedirectHandler):
        def redirect_request(self, req, fp, code, msg, headers, newurl):
            return None

    opener = urllib.request.build_opener(_NoRedirect)

    def _raw_req(
        method: str,
        rel_path: str,
        headers: dict[str, str] | None = None,
        body: bytes | None = None,
    ) -> tuple[int, dict[str, str], bytes]:
        req = urllib.request.Request(
            f"{base_url}{rel_path}", data=body, headers=headers or {}, method=method
        )
        try:
            with opener.open(req, timeout=10) as resp:
                hdrs = {k.lower(): v for k, v in resp.headers.items()}
                return resp.status, hdrs, resp.read()
        except urllib.error.HTTPError as e:
            hdrs = {k.lower(): v for k, v in e.headers.items()}
            return e.code, hdrs, e.read()

    demo_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _DemoLocalHandler)
    demo_port = demo_server.server_address[1]
    demo_thread = threading.Thread(target=demo_server.serve_forever, daemon=True)
    demo_thread.start()
    harness_port = urllib.parse.urlparse(base_url).port or 0
    prefix = f"/api/browser/proxy/http/127.0.0.1/{demo_port}"

    try:
        # 1. Port discovery detects live Python server and excludes Harness's own port
        ports_code, ports_data = http_json(base_url, "GET", "/api/browser/ports")
        found = (
            next((p for p in ports_data if isinstance(p, dict) and p.get("port") == demo_port), None)
            if isinstance(ports_data, list)
            else None
        )
        has_harness_port = (
            any(isinstance(p, dict) and p.get("port") == harness_port for p in ports_data)
            if isinstance(ports_data, list)
            else True
        )
        logger.check(
            "browser: GET /api/browser/ports discovers live local server and hides Harness port",
            ports_code == 200
            and found is not None
            and found.get("url") == f"http://localhost:{demo_port}"
            and not has_harness_port,
            f"code={ports_code} found={found} harness_port={harness_port}",
        )

        # 2. No-slash GET redirects to trailing slash
        ns_code, ns_hdrs, _ = _raw_req("GET", prefix)
        logger.check(
            "browser: proxy redirects no-slash root GET with 307 to trailing slash",
            ns_code == 307 and ns_hdrs.get("location") == f"{prefix}/",
            f"code={ns_code} loc={ns_hdrs.get('location')}",
        )

        # 3. Proxied HTML strips XFO/CSP, strips h2k_session, scopes Set-Cookie, rewrites links & injects shim
        h_code, h_hdrs, h_body = _raw_req(
            "GET",
            f"{prefix}/",
            {"Cookie": "h2k_session=tunnel_secret; keep_me=1"},
        )
        h_text = h_body.decode("utf-8", errors="replace")
        set_cookie = h_hdrs.get("set-cookie", "")
        logger.check(
            "browser: proxy HTML rewrites URLs, injects shim, strips XFO/CSP/h2k_session, and scopes Set-Cookie",
            h_code == 200
            and "x-frame-options" not in h_hdrs
            and "content-security-policy" not in h_hdrs
            and f"Path={prefix}/" in set_cookie
            and "Secure" not in set_cookie
            and "Domain=" not in set_cookie
            and "keep_me=1" in h_text
            and "tunnel_secret" not in h_text
            and f'href="{prefix}/style.css"' in h_text
            and f'src="{prefix}/app.js"' in h_text
            and f'href="{prefix}/sub"' in h_text
            and 'data-h2k-proxy-shim="1"' in h_text,
            f"code={h_code} hdrs={h_hdrs} body={h_text[:300]}",
        )

        # 4. CSS and JS ES-module imports rewritten under proxy prefix
        css_code, _, css_body = _raw_req("GET", f"{prefix}/style.css")
        js_code, _, js_body = _raw_req("GET", f"{prefix}/app.js")
        logger.check(
            "browser: proxy rewrites CSS url() and JS ESM root imports",
            css_code == 200
            and f"url('{prefix}/bg.png')" in css_body.decode("utf-8", errors="replace")
            and js_code == 200
            and f'import "{prefix}/chunk.js"' in js_body.decode("utf-8", errors="replace"),
            f"css={css_code}/{css_body!r} js={js_code}/{js_body!r}",
        )

        # 5. POST body forwarding and 302 Location rewriting
        p_code, _, p_body = _raw_req(
            "POST",
            f"{prefix}/api/ping",
            {"Content-Type": "text/plain"},
            b"ping-from-phone",
        )
        r_code, r_hdrs, _ = _raw_req("GET", f"{prefix}/redir")
        logger.check(
            "browser: proxy forwards POST payload and rewrites 302 Location header",
            p_code == 200
            and json.loads(p_body.decode("utf-8")).get("echo") == "ping-from-phone"
            and r_code == 302
            and r_hdrs.get("location") == f"{prefix}/landing?from=redir",
            f"post={p_code}/{p_body!r} redir={r_code}/{r_hdrs.get('location')}",
        )

        # 6. Security guards: SSRF, subdomain spoof, self-port block, loop header, unreachable 502 HTML
        s1_code, _, _ = _raw_req("GET", "/api/browser/proxy/https/example.com/443/")
        s2_code, _, _ = _raw_req("GET", "/api/browser/proxy/http/localhost.evil.com/80/")
        s3_code, _, _ = _raw_req("GET", f"/api/browser/proxy/http/localhost/{harness_port}/")
        l_code, _, _ = _raw_req("GET", f"{prefix}/", {"X-Harness-Browser-Proxy": "1"})
        logger.check(
            "browser: proxy rejects SSRF, spoofed hosts, Harness self-port, and loop headers",
            s1_code == 400 and s2_code == 400 and s3_code == 400 and l_code == 508,
            f"ssrf={s1_code} spoof={s2_code} self={s3_code} loop={l_code}",
        )
    finally:
        demo_server.shutdown()
        demo_server.server_close()

    # 7. Unreachable local port returns 502 with styled HTML error page
    dead_code, dead_hdrs, dead_body = _raw_req(
        "GET", f"{prefix}/", {"Accept": "text/html,application/xhtml+xml"}
    )
    logger.check(
        "browser: proxy returns 502 HTML error page when local server is offline",
        dead_code == 502
        and "text/html" in dead_hdrs.get("content-type", "")
        and "Could not reach local server" in dead_body.decode("utf-8", errors="replace"),
        f"code={dead_code} ct={dead_hdrs.get('content-type')}",
    )


def run_frontend_hmr_check(logger: SuiteLogger) -> None:
    logger.info("\n=== Frontend Store HMR Handoff ===")
    store_path = os.path.join(ROOT, "frontend", "src", "state", "store.ts")
    node_script = (
        "import fs from 'node:fs';"
        "import { stripTypeScriptTypes } from 'node:module';"
        "import vm from 'node:vm';"
        f"const raw = fs.readFileSync({json.dumps(store_path)}, 'utf8');"
        "const body = stripTypeScriptTypes(raw)"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'react';/, 'const { useRef, useSyncExternalStore } = globalThis.__mockReact;')"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'\\.\\.\\/api\\/client';/, 'const { api } = globalThis.__mockClient;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/segments';/, 'const { areComposerSegmentsEqual, extractCompactCommandSegments, fromWireSegments, hasSendableDraftContent, normalizeComposerSegments, segmentsToPlainText, toWireSegments } = globalThis.__mockSegments;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/filePaths';/, 'const normalizeFilePathKey = (p) => String(p || \"\").trim().replace(/\\\\\\\\/g, \"/\").toLowerCase(); const makeFileTabId = (p) => \"file:\" + normalizeFilePathKey(p);')\n"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/browserUrls';/, 'const makeBrowserTabId = () => \"browser:\" + Date.now(); const parseLocalhostUrl = (u) => { const s = String(u || \"\").trim(); if (!s) return null; try { const p = new URL(s.startsWith(\"http://\") || s.startsWith(\"https://\") ? s : \"http://\" + s); return (p.hostname === \"localhost\" || p.hostname === \"127.0.0.1\") ? p.href : null; } catch { return null; } };')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/notifications';/, 'const handleBrowserCompletionNotification = () => {}; const handleBrowserUrgentAlert = () => {};')"
        "  .replace(/export\\s+const\\s+harnessActions\\s*=/, 'const harnessActions = globalThis.__lastActions =')"
        "  .replace(/export\\s+function\\s+useHarnessStore/, 'globalThis.__lastUseStore = function useHarnessStore')"
        "  .replace(/export\\s+function\\s+useStoreSelector/, 'globalThis.__lastUseStoreSelector = function useStoreSelector')"
        "  .replace(/export\\s+function\\s+shallowEqual/, 'globalThis.__lastShallowEqual = function shallowEqual')"
        "  .replace(/export\\s+function\\s+/g, 'function ')"
        "  .replace(/import\\.meta\\.hot/g, 'globalThis.__currentHot');"
        "const js = '(() => {\\n' + body + '\\n})();';"
        "const signals = [];"
        "const ctx = vm.createContext({"
        "  console, setTimeout, clearTimeout, queueMicrotask, AbortController, DOMException,"
        "  requestAnimationFrame: () => 1, cancelAnimationFrame: () => {},"
        "  __mockReact: { useRef: (init) => ({ current: init }), useSyncExternalStore: (_sub, get) => get() },"
        "  __mockSegments: { normalizeComposerSegments: (x) => x, hasSendableDraftContent: () => false, extractCompactCommandSegments: () => ({ matched: false, focus: '' }), areComposerSegmentsEqual: () => false, segmentsToPlainText: () => '', toWireSegments: (x) => x, fromWireSegments: (x) => x },"
        "  __mockClient: {"
        "    api: {"
        "      listProviders: async () => [{ id: 'p1', name: 'Gemini', base_url: 'http://x', selected_models: ['m1'] }],"
        "      listProjects: async () => [{ id: 'pr1', name: 'Harness2000', path: 'C:/x' }],"
        "      listChats: async () => [{ id: 'c1', title: 'Test', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "      listTerminals: async () => [],"
        "      getChat: async () => ({ chat: { id: 'c1', title: 'Test', status: 'idle' }, messages: [] }),"
        "      getChatSubagents: async () => ({ root_chat_id: 'c1', subagents: [], side_chats: [], messages: [] }),"
        "      listChatTasks: async () => [{ id: 'tsk1', chat_id: 'c1', content: 'Verify HMR', completed: false, position: 0, created_at: '', updated_at: '' }],"
        "      getChatTaskState: async () => null,"
        "      updateEventsWatch: async () => ({ live_turns: [] }),"
        "      getToolCallDetail: async () => ({ id: 't1', arguments: '{}', result: 'ok' }),"
        "      subscribeGlobalEvents: (_handlers, signal) => { signals.push(signal); return new Promise(() => {}); },"
        "    }"
        "  }"
        "});"
        "ctx.globalThis = ctx;"
        "ctx.__currentHot = { data: {}, dispose() {} };"
        "vm.runInContext(js, ctx);"
        "await ctx.__lastActions.init();"
        "const snapBefore = ctx.__lastUseStore();"
        "ctx.__currentHot = { data: {}, dispose() {} };"
        "vm.runInContext(js, ctx);"
        "const snapAfter = ctx.__lastUseStore();"
        "console.log(JSON.stringify({"
        "  beforeProjects: snapBefore.projects.length,"
        "  afterProjects: snapAfter.projects.length,"
        "  afterProviders: snapAfter.providers.length,"
        "  afterChats: snapAfter.chats.length,"
        "  afterTasks: snapAfter.tasksByChat?.c1?.length ?? 0,"
        "  oldSseAborted: signals[0]?.aborted === true,"
        "  newSseAlive: signals[1]?.aborted === false,"
        "}));"
    )
    res = subprocess.run(
        ["node", "--no-warnings", "--input-type=module", "-e", node_script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    parsed = {}
    if res.returncode == 0 and res.stdout.strip():
        try:
            parsed = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            parsed = {}
    ok = (
        res.returncode == 0
        and parsed.get("beforeProjects") == 1
        and parsed.get("afterProjects") == 1
        and parsed.get("afterProviders") == 1
        and parsed.get("afterChats") == 1
        and parsed.get("afterTasks") == 1
        and parsed.get("oldSseAborted") is True
        and parsed.get("newSseAlive") is True
    )
    logger.check(
        "store.ts preserves providers/projects/chats and aborts old SSE on Vite parent-boundary HMR",
        ok,
        f"rc={res.returncode} result={parsed} stderr={res.stderr.strip()[:160]}",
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

    run_frontend_hmr_check(logger)
    run_frontend_draft_persistence_check(logger)
    run_frontend_send_failure_restore_check(logger)
    run_frontend_compact_check(logger)
    run_frontend_stop_steer_and_side_rewind_check(logger)
    run_frontend_sync_regression_check(logger)
    run_frontend_perf_store_check(logger)


def run_frontend_draft_persistence_check(logger: SuiteLogger) -> None:
    logger.info("\n=== Frontend Composer Draft & Reload Persistence ===")
    store_path = os.path.join(ROOT, "frontend", "src", "state", "store.ts")
    node_script = (
        "import fs from 'node:fs';"
        "import { stripTypeScriptTypes } from 'node:module';"
        "import vm from 'node:vm';"
        f"const raw = fs.readFileSync({json.dumps(store_path)}, 'utf8');"
        "const body = stripTypeScriptTypes(raw)"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'react';/, 'const { useRef, useSyncExternalStore } = globalThis.__mockReact;')"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'\\.\\.\\/api\\/client';/, 'const { api } = globalThis.__mockClient;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/segments';/, 'const { areComposerSegmentsEqual, extractCompactCommandSegments, fromWireSegments, hasSendableDraftContent, normalizeComposerSegments, segmentsToPlainText, toWireSegments } = globalThis.__mockSegments;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/filePaths';/, 'const normalizeFilePathKey = (p) => String(p || \"\").trim().replace(/\\\\\\\\/g, \"/\").toLowerCase(); const makeFileTabId = (p) => \"file:\" + normalizeFilePathKey(p);')\n"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/browserUrls';/, 'const makeBrowserTabId = () => \"browser:\" + Date.now(); const parseLocalhostUrl = (u) => { const s = String(u || \"\").trim(); if (!s) return null; try { const p = new URL(s.startsWith(\"http://\") || s.startsWith(\"https://\") ? s : \"http://\" + s); return (p.hostname === \"localhost\" || p.hostname === \"127.0.0.1\") ? p.href : null; } catch { return null; } };')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/notifications';/, 'const handleBrowserCompletionNotification = () => {}; const handleBrowserUrgentAlert = () => {};')"
        "  .replace(/export\\s+const\\s+harnessActions\\s*=/, 'const harnessActions = globalThis.__lastActions =')"
        "  .replace(/export\\s+function\\s+useHarnessStore/, 'globalThis.__lastUseStore = function useHarnessStore')"
        "  .replace(/export\\s+function\\s+useStoreSelector/, 'globalThis.__lastUseStoreSelector = function useStoreSelector')"
        "  .replace(/export\\s+function\\s+shallowEqual/, 'globalThis.__lastShallowEqual = function shallowEqual')"
        "  .replace(/export\\s+function\\s+/g, 'function ')"
        "  .replace(/import\\.meta\\.hot/g, 'undefined');"
        "const js = '(() => {\\n' + body + '\\n})();';"
        "function makeStorage() {"
        "  const m = new Map();"
        "  return {"
        "    get length() { return m.size; },"
        "    key(i) { return Array.from(m.keys())[i] ?? null; },"
        "    getItem(k) { return m.has(k) ? m.get(k) : null; },"
        "    setItem(k, v) { m.set(String(k), String(v)); },"
        "    removeItem(k) { m.delete(String(k)); },"
        "    clear() { m.clear(); },"
        "  };"
        "}"
        "const localStorage = makeStorage();"
        "const sessionStorage = makeStorage();"
        "function makeWindow() {"
        "  const listeners = new Map();"
        "  return {"
        "    localStorage, sessionStorage,"
        "    addEventListener(ev, fn) { if (!listeners.has(ev)) listeners.set(ev, new Set()); listeners.get(ev).add(fn); },"
        "    removeEventListener(ev, fn) { listeners.get(ev)?.delete(fn); },"
        "    dispatch(ev) { for (const fn of (listeners.get(ev) ?? [])) fn(); },"
        "  };"
        "}"
        "function makeCtx(win) {"
        "  const c = vm.createContext({"
        "    console, setTimeout, clearTimeout, queueMicrotask, AbortController, DOMException, performance,"
        "    window: win, localStorage, sessionStorage,"
        "    requestAnimationFrame: () => 1, cancelAnimationFrame: () => {},"
        "    __mockReact: { useRef: (init) => ({ current: init }), useSyncExternalStore: (_sub, get) => get() },"
        "    __mockSegments: {"
        "      normalizeComposerSegments: (x) => Array.isArray(x) ? x.filter((s) => s && ((s.type === 'text' && s.text.length > 0) || (s.type === 'quote' && s.text.length > 0))) : [],"
        "      areComposerSegmentsEqual: (a, b) => JSON.stringify(a) === JSON.stringify(b),"
        "      extractCompactCommandSegments: () => ({ matched: false, focus: '' }),"
        "      hasSendableDraftContent: (x) => Array.isArray(x) && x.length > 0,"
        "      segmentsToPlainText: (x) => (x || []).map((s) => s.text).join(''),"
        "      toWireSegments: (x) => x,"
        "      fromWireSegments: (x) => x,"
        "    },"
        "    __mockClient: {"
        "      api: {"
        "        listProviders: async () => [{ id: 'p1', name: 'Gemini', base_url: 'http://x', selected_models: ['m1'] }],"
        "        listProjects: async () => [],"
        "        listChats: async () => [{ id: 'c1', title: 'Existing', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "        listTerminals: async () => [],"
        "        getChat: async (id) => ({ chat: { id, title: id, status: 'idle', is_side_chat: id === 'sc1', root_chat_id: id === 'sc1' ? 'c1' : null }, messages: [] }),"
        "        getChatSubagents: async () => ({ root_chat_id: 'c1', subagents: [], side_chats: [{ id: 'sc1', title: 'Btw', status: 'idle', root_chat_id: 'c1', is_side_chat: true }], messages: [] }),"
        "        updateEventsWatch: async () => ({ live_turns: [] }),"
        "        getToolCallDetail: async () => ({ id: 't1', arguments: '{}', result: 'ok' }),"
        "        subscribeGlobalEvents: () => new Promise(() => {}),"
        "      }"
        "    }"
        "  });"
        "  c.globalThis = c;"
        "  return c;"
        "}"
        "const bigText = Array.from({ length: 1200 }, (_, i) => `Line ${i + 1}: persistent prompt payload`).join('\\n');"
        "const richDraft = [{ type: 'quote', id: 'q1', text: 'quoted snippet' }, { type: 'text', text: bigText }];"
        "const win1 = makeWindow();"
        "const ctx1 = makeCtx(win1);"
        "vm.runInContext(js, ctx1);"
        "await ctx1.__lastActions.init();"
        "await ctx1.__lastActions.openRightPanelChatTab('sc1', 'side_chat');"
        "ctx1.__lastActions.setComposerDraft('c1', richDraft);"
        "ctx1.__lastActions.setComposerDraft('sc1', [{ type: 'text', text: 'side chat draft' }]);"
        "ctx1.__lastActions.newChat();"
        "ctx1.__lastActions.setComposerDraft('', [{ type: 'text', text: bigText }]);"
        "win1.dispatch('beforeunload');"
        "const win2 = makeWindow();"
        "const ctx2 = makeCtx(win2);"
        "vm.runInContext(js, ctx2);"
        "const syncSnap = ctx2.__lastUseStore();"
        "const syncHydratedLines = (syncSnap.composerDraftByChat['']?.[0]?.text ?? '').split('\\n').length;"
        "const syncC1Quote = syncSnap.composerDraftByChat['c1']?.[0]?.id === 'q1';"
        "await ctx2.__lastActions.init();"
        "const afterInit = ctx2.__lastUseStore();"
        "const stayedOnNewChat = afterInit.activeChatId === null;"
        "const rightTabSurvived = afterInit.activeRightTabIdByRoot['c1'] === 'sc1';"
        "const sideDraftSurvived = afterInit.composerDraftByChat['sc1']?.[0]?.text === 'side chat draft';"
        "ctx2.__lastActions.setComposerDraft('c1', []);"
        "const clearedImmediately = localStorage.getItem('harness2000.composerDraft:c1') === null;"
        "console.log(JSON.stringify({"
        "  syncHydratedLines, syncC1Quote, stayedOnNewChat, rightTabSurvived, sideDraftSurvived, clearedImmediately"
        "}));"
    )
    res = subprocess.run(
        ["node", "--no-warnings", "--input-type=module", "-e", node_script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    parsed = {}
    if res.returncode == 0 and res.stdout.strip():
        try:
            parsed = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            parsed = {}
    ok = (
        res.returncode == 0
        and parsed.get("syncHydratedLines") == 1200
        and parsed.get("syncC1Quote") is True
        and parsed.get("stayedOnNewChat") is True
        and parsed.get("rightTabSurvived") is True
        and parsed.get("sideDraftSurvived") is True
        and parsed.get("clearedImmediately") is True
    )
    logger.check(
        "store.ts persists 1200-line rich drafts, + New Chat landing, and /btw tabs across F5 reload",
        ok,
        f"rc={res.returncode} result={parsed} stderr={res.stderr.strip()[:200]}",
    )


def run_concurrent_db_http_stress(base_url: str, logger: SuiteLogger) -> None:
    logger.info("\n=== Concurrent DB Pool HTTP Write/Delete/Read Stress ===")
    delete_chat_ids: list[str] = []
    update_chat_ids: list[str] = []
    for idx in range(17):
        code, body = http_json(base_url, "POST", "/api/chats", {"title": f"pool-del-{idx}"})
        if code == 201 and isinstance(body, dict) and body.get("id"):
            delete_chat_ids.append(body["id"])
    for idx in range(5):
        code, body = http_json(base_url, "POST", "/api/chats", {"title": f"pool-upd-{idx}"})
        if code == 201 and isinstance(body, dict) and body.get("id"):
            update_chat_ids.append(body["id"])

    setup_ok = len(delete_chat_ids) == 17 and len(update_chat_ids) == 5
    logger.check(
        "created 22 chats for concurrent DB pool stress test",
        setup_ok,
        f"del={len(delete_chat_ids)} upd={len(update_chat_ids)}",
    )
    if not setup_ok:
        return

    worker_count = 17 + 5 + 6
    barrier = threading.Barrier(worker_count)
    errors: list[str] = []
    err_lock = threading.Lock()

    def record_error(msg: str) -> None:
        with err_lock:
            errors.append(msg)

    def delete_worker(cid: str) -> None:
        try:
            barrier.wait(timeout=15.0)
            code, body = http_json(base_url, "DELETE", f"/api/chats/{cid}", timeout=25.0)
            if code not in (200, 204):
                record_error(f"DELETE {cid}: status={code} body={body}")
        except Exception as exc:
            record_error(f"DELETE {cid}: exc={exc}")

    def write_worker(idx: int, cid: str) -> None:
        try:
            barrier.wait(timeout=15.0)
            for step in range(4):
                code, body = http_json(
                    base_url,
                    "PATCH",
                    f"/api/chats/{cid}",
                    {"title": f"pool-upd-{idx}-{step}"},
                    timeout=25.0,
                )
                if code >= 500:
                    record_error(f"PATCH {cid}: status={code} body={body}")
            sc_code, sc_body = http_json(
                base_url,
                "POST",
                f"/api/chats/{cid}/side-chats",
                {},
                timeout=25.0,
            )
            if sc_code >= 500:
                record_error(f"POST side-chat {cid}: status={sc_code} body={sc_body}")
        except Exception as exc:
            record_error(f"WRITE {cid}: exc={exc}")

    def read_worker(cid: str) -> None:
        try:
            barrier.wait(timeout=15.0)
            for _ in range(10):
                code_list, body_list = http_json(base_url, "GET", "/api/chats", timeout=25.0)
                if code_list >= 500:
                    record_error(f"GET /api/chats: status={code_list} body={body_list}")
                code_one, body_one = http_json(base_url, "GET", f"/api/chats/{cid}", timeout=25.0)
                if code_one >= 500:
                    record_error(f"GET /api/chats/{cid}: status={code_one} body={body_one}")
        except Exception as exc:
            record_error(f"READ {cid}: exc={exc}")

    threads: list[threading.Thread] = []
    for cid in delete_chat_ids:
        threads.append(threading.Thread(target=delete_worker, args=(cid,), daemon=True))
    for idx, cid in enumerate(update_chat_ids):
        threads.append(threading.Thread(target=write_worker, args=(idx, cid), daemon=True))
    for idx in range(6):
        threads.append(threading.Thread(target=read_worker, args=(update_chat_ids[idx % len(update_chat_ids)],), daemon=True))

    for t in threads:
        t.start()
    for t in threads:
        t.join(timeout=40.0)

    alive_threads = sum(1 for t in threads if t.is_alive())
    for cid in update_chat_ids:
        http_json(base_url, "DELETE", f"/api/chats/{cid}", timeout=10.0)

    logger.check(
        "28 concurrent HTTP delete/write/read workers finish with zero 500s or pool timeouts",
        len(errors) == 0 and alive_threads == 0,
        f"errors={errors[:5]} alive={alive_threads}",
    )


def run_frontend_send_failure_restore_check(logger: SuiteLogger) -> None:
    logger.info("\n=== Frontend Send Failure & /btw Draft Restore ===")
    store_path = os.path.join(ROOT, "frontend", "src", "state", "store.ts")
    node_script = (
        "import fs from 'node:fs';"
        "import { stripTypeScriptTypes } from 'node:module';"
        "import vm from 'node:vm';"
        f"const raw = fs.readFileSync({json.dumps(store_path)}, 'utf8');"
        "const body = stripTypeScriptTypes(raw)"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'react';/, 'const { useRef, useSyncExternalStore } = globalThis.__mockReact;')"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'\\.\\.\\/api\\/client';/, 'const { api } = globalThis.__mockClient;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/segments';/, 'const { areComposerSegmentsEqual, extractCompactCommandSegments, fromWireSegments, hasSendableDraftContent, normalizeComposerSegments, segmentsToPlainText, toWireSegments } = globalThis.__mockSegments;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/filePaths';/, 'const normalizeFilePathKey = (p) => String(p || \"\").trim().replace(/\\\\\\\\/g, \"/\").toLowerCase(); const makeFileTabId = (p) => \"file:\" + normalizeFilePathKey(p);')\n"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/browserUrls';/, 'const makeBrowserTabId = () => \"browser:\" + Date.now(); const parseLocalhostUrl = (u) => { const s = String(u || \"\").trim(); if (!s) return null; try { const p = new URL(s.startsWith(\"http://\") || s.startsWith(\"https://\") ? s : \"http://\" + s); return (p.hostname === \"localhost\" || p.hostname === \"127.0.0.1\") ? p.href : null; } catch { return null; } };')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/notifications';/, 'const handleBrowserCompletionNotification = () => {}; const handleBrowserUrgentAlert = () => {};')"
        "  .replace(/export\\s+const\\s+harnessActions\\s*=/, 'const harnessActions = globalThis.__lastActions =')"
        "  .replace(/export\\s+function\\s+useHarnessStore/, 'globalThis.__lastUseStore = function useHarnessStore')"
        "  .replace(/export\\s+function\\s+useStoreSelector/, 'globalThis.__lastUseStoreSelector = function useStoreSelector')"
        "  .replace(/export\\s+function\\s+shallowEqual/, 'globalThis.__lastShallowEqual = function shallowEqual')"
        "  .replace(/export\\s+function\\s+/g, 'function ')"
        "  .replace(/import\\.meta\\.hot/g, 'undefined');"
        "const js = '(() => {\\n' + body + '\\n})();';"
        "let streamMode = 'fail500';"
        "let releaseActiveStream = null;"
        "const ctx = vm.createContext({"
        "  console, Error, setTimeout, clearTimeout, queueMicrotask, AbortController, DOMException, performance,"
        "  requestAnimationFrame: () => 1, cancelAnimationFrame: () => {},"
        "  __mockReact: { useRef: (init) => ({ current: init }), useSyncExternalStore: (_sub, get) => get() },"
        "  __mockSegments: {"
        "    normalizeComposerSegments: (x) => Array.isArray(x) ? x.filter((s) => s && ((s.type === 'text' && s.text.length > 0) || (s.type === 'quote' && s.text.length > 0))) : [],"
        "    areComposerSegmentsEqual: (a, b) => JSON.stringify(a) === JSON.stringify(b),"
        "    extractCompactCommandSegments: () => ({ matched: false, focus: '' }),"
        "    hasSendableDraftContent: (x) => Array.isArray(x) && x.length > 0,"
        "    segmentsToPlainText: (x) => (x || []).map((s) => s.text).join(''),"
        "    toWireSegments: (x) => x,"
        "    fromWireSegments: (x) => x,"
        "  },"
        "  __mockClient: {"
        "    api: {"
        "      listProviders: async () => [{ id: 'p1', name: 'Gemini', base_url: 'http://x', selected_models: ['m1'] }],"
        "      listProjects: async () => [],"
        "      listChats: async () => [{ id: 'c1', title: 'Existing', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "      listTerminals: async () => [],"
        "      getChat: async (id) => ({ chat: { id, title: id, status: 'idle' }, messages: [] }),"
        "      getChatSubagents: async () => ({ root_chat_id: 'c1', subagents: [], side_chats: [], messages: [] }),"
        "      updateEventsWatch: async () => ({ live_turns: [] }),"
        "      getToolCallDetail: async () => ({ id: 't1', arguments: '{}', result: 'ok' }),"
        "      subscribeGlobalEvents: () => new Promise(() => {}),"
        "      sendChatStream: async (_chatId, _req, handlers) => {"
        "        if (streamMode === 'holdActive') {"
        "          handlers.onUserSaved({ id: 'm1', chat_id: 'c1', seq: 1, role: 'user', content: 'running', thinking: '', created_at: '2026-01-01T00:00:00Z' }, { runId: 'run-active-1', seq: 1 });"
        "          await new Promise((resolve) => { releaseActiveStream = resolve; });"
        "          handlers.onDone({ message: { id: 'm2', chat_id: 'c1', seq: 2, role: 'assistant', content: 'ok', thinking: '', created_at: '2026-01-01T00:00:01Z' } }, { runId: 'run-active-1', seq: 2 });"
        "          return;"
        "        }"
        "        throw new Error('Database error: pool timed out while waiting for an open connection');"
        "      },"
        "    }"
        "  }"
        "});"
        "ctx.globalThis = ctx;"
        "vm.runInContext(js, ctx);"
        "await ctx.__lastActions.init();"
        "const img1 = { id: 'img-1', filename: 'a.png', mimeType: 'image/png', dataBase64: 'AA==', previewUrl: 'data:image/png;base64,AA==' };"
        "const idleSegs = [{ type: 'text', text: 'idle failed prompt' }];"
        "ctx.__lastActions.setComposerDraft('c1', idleSegs);"
        "ctx.__lastActions.addComposerImages('c1', [img1]);"
        "await ctx.__lastActions.sendMessage('c1', idleSegs, [img1]);"
        "const afterIdleFail = ctx.__lastUseStore();"
        "const idleDraftRestored = afterIdleFail.composerDraftByChat['c1']?.[0]?.text === 'idle failed prompt';"
        "const idleImgRestored = afterIdleFail.composerImagesByChat['c1']?.[0]?.id === 'img-1';"
        "const idleErrorShown = String(afterIdleFail.errorsByChat['c1'] || '').includes('pool timed out') && afterIdleFail.error === null;"
        "const idleStreamCleared = !afterIdleFail.liveStreamsByChat['c1'];"
        "ctx.__lastActions.setComposerDraft('c1', []);"
        "ctx.__lastActions.removeComposerImage('c1', 'img-1');"
        "streamMode = 'holdActive';"
        "const activeRunPromise = ctx.__lastActions.sendMessage('c1', [{ type: 'text', text: 'base turn' }], []);"
        "await new Promise((r) => setTimeout(r, 20));"
        "streamMode = 'fail500';"
        "const img2 = { id: 'img-2', filename: 'b.png', mimeType: 'image/png', dataBase64: 'BB==', previewUrl: 'data:image/png;base64,BB==' };"
        "const steerSegs = [{ type: 'text', text: 'steer failed prompt' }];"
        "await ctx.__lastActions.sendMessage('c1', steerSegs, [img2]);"
        "const afterSteerFail = ctx.__lastUseStore();"
        "const steerCleared = (afterSteerFail.queuedSteersByChat['c1']?.length ?? 0) === 0;"
        "const steerDraftRestored = afterSteerFail.composerDraftByChat['c1']?.[0]?.text === 'steer failed prompt';"
        "const steerImgRestored = afterSteerFail.composerImagesByChat['c1']?.[0]?.id === 'img-2';"
        "const steerErrorShown = String(afterSteerFail.errorsByChat['c1'] || '').includes('pool timed out') && afterSteerFail.error === null;"
        "const activeStreamKept = Boolean(afterSteerFail.liveStreamsByChat['c1']);"
        "releaseActiveStream?.();"
        "await activeRunPromise;"
        "ctx.__lastActions.setComposerDraft('c1', [{ type: 'text', text: 'already typed' }]);"
        "ctx.__lastActions.restoreComposerDraftIfEmpty('c1', [{ type: 'text', text: 'should not overwrite' }], [img2]);"
        "const noOverwrite = ctx.__lastUseStore().composerDraftByChat['c1']?.[0]?.text === 'already typed';"
        "ctx.__lastActions.setComposerDraft('c1', []);"
        "ctx.__lastActions.removeComposerImage('c1', 'img-2');"
        "ctx.__lastActions.restoreComposerDraftIfEmpty('c1', [{ type: 'text', text: '/btw preserved' }], [img2]);"
        "const afterBtwRestore = ctx.__lastUseStore();"
        "const btwRestored = afterBtwRestore.composerDraftByChat['c1']?.[0]?.text === '/btw preserved' && afterBtwRestore.composerImagesByChat['c1']?.[0]?.id === 'img-2';"
        "ctx.__lastActions.setChatError('side-1', 'Unsupported attachment');"
        "const afterSideErr = ctx.__lastUseStore();"
        "const sideErrorIsolated = afterSideErr.errorsByChat['side-1'] === 'Unsupported attachment' && afterSideErr.errorsByChat['c1'] !== 'Unsupported attachment' && afterSideErr.error === null;"
        "ctx.__lastActions.clearChatError(null);"
        "ctx.__lastActions.clearChatError('side-1');"
        "const sideErrorCleared = ctx.__lastUseStore().errorsByChat['side-1'] === undefined;"
        "console.log(JSON.stringify({"
        "  idleDraftRestored, idleImgRestored, idleErrorShown, idleStreamCleared,"
        "  steerCleared, steerDraftRestored, steerImgRestored, steerErrorShown, activeStreamKept,"
        "  noOverwrite, btwRestored, sideErrorIsolated, sideErrorCleared"
        "}));"
    )
    res = subprocess.run(
        ["node", "--no-warnings", "--input-type=module", "-e", node_script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    parsed = {}
    if res.returncode == 0 and res.stdout.strip():
        try:
            parsed = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            parsed = {}
    ok = res.returncode == 0 and all(
        parsed.get(k) is True
        for k in (
            "idleDraftRestored",
            "idleImgRestored",
            "idleErrorShown",
            "idleStreamCleared",
            "steerCleared",
            "steerDraftRestored",
            "steerImgRestored",
            "steerErrorShown",
            "activeStreamKept",
            "noOverwrite",
            "btwRestored",
            "sideErrorIsolated",
            "sideErrorCleared",
        )
    )
    logger.check(
        "store.ts restores draft, images, and error banner on HTTP 500 when idle or generating",
        ok,
        f"rc={res.returncode} result={parsed} stderr={res.stderr.strip()[:200]}",
    )


def run_frontend_compact_check(logger: SuiteLogger) -> None:
    logger.info("\n=== Frontend /compact Command & Draft Restore ===")
    store_path = os.path.join(ROOT, "frontend", "src", "state", "store.ts")
    node_script = (
        "import fs from 'node:fs';"
        "import { stripTypeScriptTypes } from 'node:module';"
        "import vm from 'node:vm';"
        f"const raw = fs.readFileSync({json.dumps(store_path)}, 'utf8');"
        "const body = stripTypeScriptTypes(raw)"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'react';/, 'const { useRef, useSyncExternalStore } = globalThis.__mockReact;')"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'\\.\\.\\/api\\/client';/, 'const { api } = globalThis.__mockClient;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/segments';/, 'const { areComposerSegmentsEqual, extractCompactCommandSegments, fromWireSegments, hasSendableDraftContent, normalizeComposerSegments, segmentsToPlainText, toWireSegments } = globalThis.__mockSegments;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/filePaths';/, 'const normalizeFilePathKey = (p) => String(p || \"\").trim().replace(/\\\\\\\\/g, \"/\").toLowerCase(); const makeFileTabId = (p) => \"file:\" + normalizeFilePathKey(p);')\n"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/browserUrls';/, 'const makeBrowserTabId = () => \"browser:\" + Date.now(); const parseLocalhostUrl = (u) => { const s = String(u || \"\").trim(); if (!s) return null; try { const p = new URL(s.startsWith(\"http://\") || s.startsWith(\"https://\") ? s : \"http://\" + s); return (p.hostname === \"localhost\" || p.hostname === \"127.0.0.1\") ? p.href : null; } catch { return null; } };')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/notifications';/, 'const handleBrowserCompletionNotification = () => {}; const handleBrowserUrgentAlert = () => {};')"
        "  .replace(/export\\s+const\\s+harnessActions\\s*=/, 'const harnessActions = globalThis.__lastActions =')"
        "  .replace(/export\\s+function\\s+useHarnessStore/, 'globalThis.__lastUseStore = function useHarnessStore')"
        "  .replace(/export\\s+function\\s+useStoreSelector/, 'globalThis.__lastUseStoreSelector = function useStoreSelector')"
        "  .replace(/export\\s+function\\s+shallowEqual/, 'globalThis.__lastShallowEqual = function shallowEqual')"
        "  .replace(/export\\s+function\\s+/g, 'function ')"
        "  .replace(/import\\.meta\\.hot/g, 'undefined');"
        "const js = '(() => {\\n' + body + '\\n})();';"
        "let compactMode = 'ok';"
        "let compactCalls = [];"
        "let sendStreamCalled = false;"
        "const ctx = vm.createContext({"
        "  console, Error, setTimeout, clearTimeout, queueMicrotask, AbortController, DOMException, performance,"
        "  requestAnimationFrame: () => 1, cancelAnimationFrame: () => {},"
        "  __mockReact: { useRef: (init) => ({ current: init }), useSyncExternalStore: (_sub, get) => get() },"
        "  __mockSegments: {"
        "    normalizeComposerSegments: (x) => Array.isArray(x) ? x.filter((s) => s && ((s.type === 'text' && s.text.length > 0) || (s.type === 'quote' && s.text.length > 0))) : [],"
        "    areComposerSegmentsEqual: (a, b) => JSON.stringify(a) === JSON.stringify(b),"
        "    extractCompactCommandSegments: (segs) => {"
        "      const re = /^\\s*\\/compact(?:[ \\t]+|\\r?\\n|$)/i;"
        "      const idx = (segs || []).findIndex((s) => s && s.text && s.text.trim().length > 0);"
        "      if (idx === -1 || segs[idx].type !== 'text' || !re.test(segs[idx].text)) return { matched: false, focus: '' };"
        "      const parts = [segs[idx].text.replace(re, '')];"
        "      for (let i = idx + 1; i < segs.length; i += 1) parts.push(segs[i].text);"
        "      return { matched: true, focus: parts.join(' ').trim() };"
        "    },"
        "    hasSendableDraftContent: (x) => Array.isArray(x) && x.length > 0,"
        "    segmentsToPlainText: (x) => (x || []).map((s) => s.text).join(''),"
        "    toWireSegments: (x) => x,"
        "    fromWireSegments: (x) => x,"
        "  },"
        "  __mockClient: {"
        "    api: {"
        "      listProviders: async () => [{ id: 'p1', name: 'Gemini', base_url: 'http://x', selected_models: ['m1'] }],"
        "      listProjects: async () => [],"
        "      listChats: async () => [{ id: 'c1', title: 'Existing', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "      listTerminals: async () => [],"
        "      getChat: async (id) => ({ chat: { id, title: id, status: 'idle' }, messages: [], compactions: [] }),"
        "      getChatSubagents: async () => ({ root_chat_id: 'c1', subagents: [], side_chats: [], messages: [] }),"
        "      updateEventsWatch: async () => ({ live_turns: [] }),"
        "      getToolCallDetail: async () => ({ id: 't1', arguments: '{}', result: 'ok' }),"
        "      subscribeGlobalEvents: () => new Promise(() => {}),"
        "      sendChatStream: async () => { sendStreamCalled = true; },"
        "      compactChat: async (chatId, focus, onEvent) => {"
        "        compactCalls.push({ chatId, focus });"
        "        if (compactMode === 'failBeforeCompacted') {"
        "          throw new Error('Cannot compact an empty chat');"
        "        }"
        "        onEvent({ event: 'stage', data: { stage: 'compacting', completed: [], elapsed_total_ms: 12 } });"
        "        onEvent({ event: 'compacted', data: {"
        "          compaction: {"
        "            id: 'cmp-1', chat_id: chatId, after_seq: 4, focus,"
        "            summary: '## 1. User Intent\\n- HANDOFF_OK', tokens_before: 4200, tokens_after: 512,"
        "            created_at: '2026-01-01T00:00:00Z'"
        "          },"
        "          context_tokens: 512, context_window: 256000"
        "        } });"
        "        onEvent({ event: 'context_usage', data: { context_tokens: 512, context_window: 256000 } });"
        "        onEvent({ event: 'done', data: { message: null, stopped: false, title_pending: false } });"
        "      },"
        "    }"
        "  }"
        "});"
        "ctx.globalThis = ctx;"
        "vm.runInContext(js, ctx);"
        "await ctx.__lastActions.init();"
        "const okSegs = [{ type: 'text', text: '/compact keep auth details' }];"
        "ctx.__lastActions.setComposerDraft('c1', okSegs);"
        "await ctx.__lastActions.sendMessage('c1', okSegs, []);"
        "const afterOk = ctx.__lastUseStore();"
        "const interceptedOk = !sendStreamCalled && compactCalls.length === 1 && compactCalls[0].chatId === 'c1' && compactCalls[0].focus === 'keep auth details';"
        "const compactionStored = afterOk.compactionsByChat['c1']?.length === 1 && afterOk.compactionsByChat['c1'][0].id === 'cmp-1' && afterOk.compactionsByChat['c1'][0].focus === 'keep auth details';"
        "const tokensUpdated = afterOk.contextTokensByChat['c1'] === 512;"
        "const draftClearedOnOk = (afterOk.composerDraftByChat['c1']?.length ?? 0) === 0;"
        "compactMode = 'failBeforeCompacted';"
        "const failSegs = [{ type: 'text', text: '/compact precious focus text' }];"
        "ctx.__lastActions.setComposerDraft('c1', failSegs);"
        "await ctx.__lastActions.sendMessage('c1', failSegs, []);"
        "const afterFail = ctx.__lastUseStore();"
        "const failDraftRestored = afterFail.composerDraftByChat['c1']?.[0]?.text === '/compact precious focus text';"
        "const failErrorShown = String(afterFail.errorsByChat['c1'] || '').includes('Cannot compact an empty chat') && afterFail.error === null;"
        "const failStreamCleared = !afterFail.liveStreamsByChat['c1'];"
        "console.log(JSON.stringify({"
        "  interceptedOk, compactionStored, tokensUpdated, draftClearedOnOk,"
        "  failDraftRestored, failErrorShown, failStreamCleared"
        "}));"
    )
    res = subprocess.run(
        ["node", "--no-warnings", "--input-type=module", "-e", node_script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    parsed = {}
    if res.returncode == 0 and res.stdout.strip():
        try:
            parsed = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            parsed = {}
    ok = res.returncode == 0 and all(
        parsed.get(k) is True
        for k in (
            "interceptedOk",
            "compactionStored",
            "tokensUpdated",
            "draftClearedOnOk",
            "failDraftRestored",
            "failErrorShown",
            "failStreamCleared",
        )
    )
    logger.check(
        "store.ts intercepts /compact in sendMessage, updates compactionsByChat & contextTokensByChat, and restores draft on error",
        ok,
        f"rc={res.returncode} result={parsed} stderr={res.stderr.strip()[:200]}",
    )


def run_frontend_stop_steer_and_side_rewind_check(logger: SuiteLogger) -> None:
    logger.info("\n=== Frontend Single-Click Stop, Steer LiveStream Handoff & /btw Rewind ===")
    store_path = os.path.join(ROOT, "frontend", "src", "state", "store.ts")
    right_panel_path = os.path.join(ROOT, "frontend", "src", "components", "RightPanel.tsx")
    node_script = (
        "import fs from 'node:fs';"
        "import { stripTypeScriptTypes } from 'node:module';"
        "import vm from 'node:vm';"
        f"const raw = fs.readFileSync({json.dumps(store_path)}, 'utf8');"
        f"const rightPanelRaw = fs.readFileSync({json.dumps(right_panel_path)}, 'utf8');"
        "const body = stripTypeScriptTypes(raw)"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'react';/, 'const { useRef, useSyncExternalStore } = globalThis.__mockReact;')"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'\\.\\.\\/api\\/client';/, 'const { api } = globalThis.__mockClient;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/segments';/, 'const { areComposerSegmentsEqual, extractCompactCommandSegments, fromWireSegments, hasSendableDraftContent, normalizeComposerSegments, segmentsToPlainText, toWireSegments } = globalThis.__mockSegments;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/filePaths';/, 'const normalizeFilePathKey = (p) => String(p || \"\").trim().replace(/\\\\\\\\/g, \"/\").toLowerCase(); const makeFileTabId = (p) => \"file:\" + normalizeFilePathKey(p);')\n"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/browserUrls';/, 'const makeBrowserTabId = () => \"browser:\" + Date.now(); const parseLocalhostUrl = (u) => { const s = String(u || \"\").trim(); if (!s) return null; try { const p = new URL(s.startsWith(\"http://\") || s.startsWith(\"https://\") ? s : \"http://\" + s); return (p.hostname === \"localhost\" || p.hostname === \"127.0.0.1\") ? p.href : null; } catch { return null; } };')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/notifications';/, 'const handleBrowserCompletionNotification = () => {}; const handleBrowserUrgentAlert = () => {};')"
        "  .replace(/export\\s+const\\s+harnessActions\\s*=/, 'const harnessActions = globalThis.__lastActions =')"
        "  .replace(/export\\s+function\\s+useHarnessStore/, 'globalThis.__lastUseStore = function useHarnessStore')"
        "  .replace(/export\\s+function\\s+useStoreSelector/, 'globalThis.__lastUseStoreSelector = function useStoreSelector')"
        "  .replace(/export\\s+function\\s+shallowEqual/, 'globalThis.__lastShallowEqual = function shallowEqual')"
        "  .replace(/export\\s+function\\s+/g, 'function ')"
        "  .replace(/import\\.meta\\.hot/g, 'undefined');"
        "const js = '(() => {\\n' + body + '\\n})();';"
        "let activeSignalAborted = false;"
        "let steerSignalAborted = false;"
        "let streamCallIdx = 0;"
        "let finishRun2 = null;"
        "let finishSteer2 = null;"
        "let getChatAfterStopCount = 0;"
        "let stopTriggered = false;"
        "const ctx = vm.createContext({"
        "  console, Error, setTimeout, clearTimeout, queueMicrotask, AbortController, DOMException, performance,"
        "  requestAnimationFrame: () => 1, cancelAnimationFrame: () => {},"
        "  __mockReact: { useRef: (init) => ({ current: init }), useSyncExternalStore: (_sub, get) => get() },"
        "  __mockSegments: {"
        "    normalizeComposerSegments: (x) => Array.isArray(x) ? x.filter((s) => s && ((s.type === 'text' && s.text.length > 0) || (s.type === 'quote' && s.text.length > 0))) : [],"
        "    areComposerSegmentsEqual: (a, b) => JSON.stringify(a) === JSON.stringify(b),"
        "    extractCompactCommandSegments: () => ({ matched: false, focus: '' }),"
        "    hasSendableDraftContent: (x) => Array.isArray(x) && x.length > 0,"
        "    segmentsToPlainText: (x) => (x || []).map((s) => s.text).join(''),"
        "    toWireSegments: (x) => x,"
        "    fromWireSegments: (_segs, text) => text ? [{ type: 'text', text }] : [],"
        "  },"
        "  __mockClient: {"
        "    api: {"
        "      listProviders: async () => [{ id: 'p1', name: 'Gemini', base_url: 'http://x', selected_models: ['m1'] }],"
        "      listProjects: async () => [],"
        "      listChats: async () => [{ id: 'c1', title: 'Existing', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "      listTerminals: async () => [],"
        "      getChat: async (id) => {"
        "        if (stopTriggered && id === 'c1' && getChatAfterStopCount === 0) {"
        "          getChatAfterStopCount += 1;"
        "          return { chat: { id: 'c1', title: 'Existing', status: 'generating', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: [] };"
        "        }"
        "        return { chat: { id, title: id, status: 'idle', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: [] };"
        "      },"
        "      getChatSubagents: async () => ({"
        "        root_chat_id: 'c1',"
        "        subagents: [],"
        "        side_chats: [{ id: 'sc1', root_chat_id: 'c1', is_side_chat: true, title: 'Side 1', status: 'idle', model: 'm1', reasoning: 'medium', updated_at: '2026-01-01T00:00:00Z' }],"
        "        messages: [],"
        "      }),"
        "      updateEventsWatch: async () => ({ live_turns: [] }),"
        "      getToolCallDetail: async () => ({ id: 't1', arguments: '{}', result: 'ok' }),"
        "      subscribeGlobalEvents: () => new Promise(() => {}),"
        "      stopChat: async () => { stopTriggered = true; return { stopped: true, stopped_count: 1 }; },"
        "      rewindChat: async (chatId, seq) => ({"
        "        chat_id: chatId,"
        "        rewound_from_seq: seq,"
        "        restored_text: 'side rewound prompt',"
        "        restored_images: [],"
        "        messages: [],"
        "        compactions: [],"
        "        context_tokens: 0,"
        "      }),"
        "      sendChatStream: async (_chatId, _req, handlers, signal) => {"
        "        streamCallIdx += 1;"
        "        const idx = streamCallIdx;"
        "        if (idx === 1) {"
        "          handlers.onUserSaved({ id: 'u1', chat_id: 'c1', seq: 1, role: 'user', content: 'turn 1', thinking: '', created_at: '2026-01-01T00:00:00Z' }, { runId: 'srv-1', seq: 1 });"
        "          handlers.onStage({ stage: 'waiting_response', completed: [], elapsed_total_ms: 10 }, { runId: 'srv-1', seq: 2 });"
        "          await new Promise((_res, rej) => {"
        "            if (signal?.aborted) { activeSignalAborted = true; rej(new DOMException('Aborted', 'AbortError')); return; }"
        "            signal?.addEventListener('abort', () => { activeSignalAborted = true; rej(new DOMException('Aborted', 'AbortError')); }, { once: true });"
        "          });"
        "          return;"
        "        }"
        "        if (idx === 2) {"
        "          await new Promise((_res, rej) => {"
        "            if (signal?.aborted) { steerSignalAborted = true; rej(new DOMException('Aborted', 'AbortError')); return; }"
        "            signal?.addEventListener('abort', () => { steerSignalAborted = true; rej(new DOMException('Aborted', 'AbortError')); }, { once: true });"
        "          });"
        "          return;"
        "        }"
        "        if (idx === 3) {"
        "          handlers.onUserSaved({ id: 'u3', chat_id: 'c1', seq: 3, role: 'user', content: 'turn 3', thinking: '', created_at: '2026-01-01T00:00:02Z' }, { runId: 'srv-3', seq: 1 });"
        "          handlers.onStage({ stage: 'streaming', completed: [], elapsed_total_ms: 20 }, { runId: 'srv-3', seq: 2 });"
        "          await new Promise((r) => { finishRun2 = r; });"
        "          handlers.onDone({ message: { id: 'a3', chat_id: 'c1', seq: 4, role: 'assistant', content: 'partial', thinking: '', stopped: true, created_at: '2026-01-01T00:00:03Z' }, stopped: true }, { runId: 'srv-3', seq: 3 });"
        "          return;"
        "        }"
        "        if (idx === 4) {"
        "          await new Promise((r) => { finishSteer2 = r; });"
        "          handlers.onUserSaved({ id: 'u4', chat_id: 'c1', seq: 5, role: 'user', content: 'steer 4', thinking: '', created_at: '2026-01-01T00:00:04Z' }, { runId: 'srv-4', seq: 1 });"
        "          handlers.onDone({ message: { id: 'a4', chat_id: 'c1', seq: 6, role: 'assistant', content: 'steered reply', thinking: '', stopped: false, created_at: '2026-01-01T00:00:05Z' }, stopped: false }, { runId: 'srv-4', seq: 2 });"
        "        }"
        "      },"
        "    }"
        "  }"
        "});"
        "ctx.globalThis = ctx;"
        "vm.runInContext(js, ctx);"
        "await ctx.__lastActions.init();"
        "const p1 = ctx.__lastActions.sendMessage('c1', [{ type: 'text', text: 'turn 1' }], []);"
        "await new Promise((r) => setTimeout(r, 15));"
        "const p2 = ctx.__lastActions.sendMessage('c1', [{ type: 'text', text: 'pending steer' }], []);"
        "await new Promise((r) => setTimeout(r, 15));"
        "await ctx.__lastActions.stopGeneration('c1');"
        "const afterStop = ctx.__lastUseStore();"
        "const chatIdleAfterSingleStop = afterStop.chats.find((c) => c.id === 'c1')?.status === 'idle';"
        "const liveClearedAfterSingleStop = afterStop.liveStreamsByChat['c1'] === undefined;"
        "const steerClearedAfterSingleStop = (afterStop.queuedSteersByChat['c1']?.length ?? 0) === 0;"
        "const noAbortErrorBanner = afterStop.error === null && afterStop.errorsByChat['c1'] === undefined;"
        "if (activeSignalAborted && steerSignalAborted) { await Promise.all([p1, p2]); }"
        "stopTriggered = false;"
        "const p3 = ctx.__lastActions.sendMessage('c1', [{ type: 'text', text: 'turn 3' }], []);"
        "await new Promise((r) => setTimeout(r, 15));"
        "const p4 = ctx.__lastActions.sendMessage('c1', [{ type: 'text', text: 'steer 4' }], []);"
        "await new Promise((r) => setTimeout(r, 15));"
        "finishRun2?.();"
        "await p3;"
        "const midSteerState = ctx.__lastUseStore();"
        "const steerKeepsLiveStream = Boolean(midSteerState.liveStreamsByChat['c1']) && midSteerState.chats.find((c) => c.id === 'c1')?.status === 'generating';"
        "finishSteer2?.();"
        "await p4;"
        "const sideRewindOk = await ctx.__lastActions.rewindToMessage('sc1', 1);"
        "const afterSideRewind = ctx.__lastUseStore();"
        "const sideDraftRestored = afterSideRewind.composerDraftByChat['sc1']?.[0]?.text === 'side rewound prompt';"
        "const rightPanelWiresSideRewind = rightPanelRaw.includes('!activeChatItem.is_side_chat') && rightPanelRaw.includes('onRewindChat') && rightPanelRaw.includes('sideComposerRef.current?.focus()');"
        "console.log(JSON.stringify({"
        "  activeSignalAborted, steerSignalAborted, chatIdleAfterSingleStop, liveClearedAfterSingleStop,"
        "  steerClearedAfterSingleStop, noAbortErrorBanner, steerKeepsLiveStream,"
        "  sideRewindOk, sideDraftRestored, rightPanelWiresSideRewind"
        "}));"
    )
    res = subprocess.run(
        ["node", "--no-warnings", "--input-type=module", "-e", node_script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    parsed = {}
    if res.returncode == 0 and res.stdout.strip():
        try:
            parsed = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            parsed = {}
    ok = res.returncode == 0 and all(
        parsed.get(k) is True
        for k in (
            "activeSignalAborted",
            "steerSignalAborted",
            "chatIdleAfterSingleStop",
            "liveClearedAfterSingleStop",
            "steerClearedAfterSingleStop",
            "noAbortErrorBanner",
            "steerKeepsLiveStream",
            "sideRewindOk",
            "sideDraftRestored",
            "rightPanelWiresSideRewind",
        )
    )
    logger.check(
        "store.ts & RightPanel: single-click stop aborts stream+steer to idle, steer handoff keeps liveStream stage timer, and /btw side chat rewind returns true & focuses composer",
        ok,
        f"rc={res.returncode} result={parsed} stderr={res.stderr.strip()[:200]}",
    )


def run_frontend_sync_regression_check(logger: SuiteLogger) -> None:
    logger.info("\n=== Frontend Store Sync Regression Checks ===")
    store_path = os.path.join(ROOT, "frontend", "src", "state", "store.ts")
    node_script = (
        "import fs from 'node:fs';"
        "import { stripTypeScriptTypes } from 'node:module';"
        "import vm from 'node:vm';"
        f"const raw = fs.readFileSync({json.dumps(store_path)}, 'utf8');"
        "const body = stripTypeScriptTypes(raw)"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'react';/, 'const { useRef, useSyncExternalStore } = globalThis.__mockReact;')"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'\\.\\.\\/api\\/client';/, 'const { api } = globalThis.__mockClient;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/segments';/, 'const { areComposerSegmentsEqual, extractCompactCommandSegments, fromWireSegments, hasSendableDraftContent, normalizeComposerSegments, segmentsToPlainText, toWireSegments } = globalThis.__mockSegments;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/filePaths';/, 'const normalizeFilePathKey = (p) => String(p || \"\").trim().replace(/\\\\\\\\/g, \"/\").toLowerCase(); const makeFileTabId = (p) => \"file:\" + normalizeFilePathKey(p);')\n"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/browserUrls';/, 'const makeBrowserTabId = () => \"browser:\" + Date.now(); const parseLocalhostUrl = (u) => { const s = String(u || \"\").trim(); if (!s) return null; try { const p = new URL(s.startsWith(\"http://\") || s.startsWith(\"https://\") ? s : \"http://\" + s); return (p.hostname === \"localhost\" || p.hostname === \"127.0.0.1\") ? p.href : null; } catch { return null; } };')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/notifications';/, 'const handleBrowserCompletionNotification = () => {}; const handleBrowserUrgentAlert = () => {};')"
        "  .replace(/export\\s+const\\s+harnessActions\\s*=/, 'const harnessActions = globalThis.__lastActions =')"
        "  .replace(/export\\s+function\\s+useHarnessStore/, 'globalThis.__lastUseStore = function useHarnessStore')"
        "  .replace(/export\\s+function\\s+useStoreSelector/, 'globalThis.__lastUseStoreSelector = function useStoreSelector')"
        "  .replace(/export\\s+function\\s+shallowEqual/, 'globalThis.__lastShallowEqual = function shallowEqual')"
        "  .replace(/export\\s+function\\s+/g, 'function ')"
        "  .replace(/import\\.meta\\.hot/g, 'undefined');"
        "const js = '(() => {\\n' + body + '\\n})();';"
        "const makeStorage = (init = {}) => {"
        "  const map = new Map(Object.entries(init));"
        "  return {"
        "    get length() { return map.size; },"
        "    key: (i) => Array.from(map.keys())[i] ?? null,"
        "    getItem: (k) => (map.has(k) ? map.get(k) : null),"
        "    setItem: (k, v) => { map.set(k, String(v)); },"
        "    removeItem: (k) => { map.delete(k); },"
        "  };"
        "};"
        "let delayC1Ms = 0;"
        "let sub1Removed = false;"
        "let scEmptyCreated = false;"
        "let stopChatThrows = false;"
        "let globalHandlers = null;"
        "let c1Messages = [];"
        "let sc1Messages = ["
        "  { id: 'sc1-m1', chat_id: 'sc1', seq: 1, role: 'user', content: 'side q1', thinking: '', blocks: [], created_at: '2026-01-01T00:00:00Z' },"
        "  { id: 'sc1-m2', chat_id: 'sc1', seq: 2, role: 'assistant', content: 'side a1', thinking: '', blocks: [], created_at: '2026-01-01T00:00:01Z' },"
        "];"
        "const sc2Messages = ["
        "  { id: 'sc2-m1', chat_id: 'sc2', seq: 1, role: 'user', content: 'side2 q1', thinking: '', blocks: [], created_at: '2026-01-01T00:00:00Z' },"
        "  { id: 'sc2-m2', chat_id: 'sc2', seq: 2, role: 'assistant', content: 'side2 a1', thinking: '', blocks: [], created_at: '2026-01-01T00:00:01Z' },"
        "];"
        "let scEmptyMessages = [];"
        "const ctx = vm.createContext({"
        "  console, Error, setTimeout, clearTimeout, queueMicrotask, AbortController, DOMException, performance,"
        "  requestAnimationFrame: () => 1, cancelAnimationFrame: () => {},"
        "  window: {"
        "    localStorage: makeStorage({"
        "      'harness2000.rightPanelOpen': '1',"
        "      'harness2000.rightPanelTabs': JSON.stringify({"
        "        c1: [{ id: 'sc1', kind: 'side_chat', chatId: 'sc1' }, { id: 'sub1', kind: 'subagent', chatId: 'sub1' }],"
        "        c2: [{ id: 'sc2', kind: 'side_chat', chatId: 'sc2' }, { id: 'sub2', kind: 'subagent', chatId: 'sub2' }],"
        "      }),"
        "      'harness2000.activeRightTab': JSON.stringify({ c1: 'sub1', c2: 'sub2' }),"
        "    }),"
        "    sessionStorage: makeStorage(),"
        "    addEventListener: () => {},"
        "    removeEventListener: () => {},"
        "  },"
        "  __mockReact: { useRef: (init) => ({ current: init }), useSyncExternalStore: (_sub, get) => get() },"
        "  __mockSegments: {"
        "    normalizeComposerSegments: (x) => Array.isArray(x) ? x.filter((s) => s && ((s.type === 'text' && s.text.length > 0) || (s.type === 'quote' && s.text.length > 0))) : [],"
        "    areComposerSegmentsEqual: (a, b) => JSON.stringify(a) === JSON.stringify(b),"
        "    extractCompactCommandSegments: () => ({ matched: false, focus: '' }),"
        "    hasSendableDraftContent: (x) => Array.isArray(x) && x.length > 0,"
        "    segmentsToPlainText: (x) => (x || []).map((s) => s.text).join(''),"
        "    toWireSegments: (x) => x,"
        "    fromWireSegments: (_segs, text) => text ? [{ type: 'text', text }] : [],"
        "  },"
        "  __mockClient: {"
        "    api: {"
        "      listProviders: async () => [{ id: 'p1', name: 'Gemini', base_url: 'http://x', selected_models: ['m1'] }],"
        "      listProjects: async () => [],"
        "      listChats: async () => ["
        "        { id: 'c1', title: 'Chat 1', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' },"
        "        { id: 'c2', title: 'Chat 2', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' },"
        "      ],"
        "      listTerminals: async () => [],"
        "      updateEventsWatch: async () => ({ live_turns: [] }),"
        "      getToolCallDetail: async () => ({ id: 't1', arguments: '{}', result: 'ok' }),"
        "      getChat: async (id) => {"
        "        if (id === 'c1' && delayC1Ms > 0) await new Promise((r) => setTimeout(r, delayC1Ms));"
        "        if (id === 'c1') return { chat: { id: 'c1', title: 'Chat 1', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: c1Messages, compactions: [] };"
        "        if (id === 'c2') return { chat: { id: 'c2', title: 'Chat 2', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: [], compactions: [] };"
        "        if (id === 'sc1') return { chat: { id: 'sc1', root_chat_id: 'c1', is_side_chat: true, title: 'Side 1', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: sc1Messages, compactions: [] };"
        "        if (id === 'sc2') return { chat: { id: 'sc2', root_chat_id: 'c2', is_side_chat: true, title: 'Side 2', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: sc2Messages, compactions: [] };"
        "        if (id === 'sc-empty') return { chat: { id: 'sc-empty', root_chat_id: 'c2', is_side_chat: true, title: 'Side Empty', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: scEmptyMessages, compactions: [] };"
        "        if (id === 'sub1') return { chat: { id: 'sub1', root_chat_id: 'c1', parent_chat_id: 'c1', title: 'Sub 1', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: [], compactions: [] };"
        "        if (id === 'sub2') return { chat: { id: 'sub2', root_chat_id: 'c2', parent_chat_id: 'c2', title: 'Sub 2', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: [], compactions: [] };"
        "        return { chat: { id, title: id, status: 'idle', updated_at: '2026-01-01T00:00:00Z' }, live_turn: null, messages: [], compactions: [] };"
        "      },"
        "      getChatSubagents: async (rootId) => {"
        "        if (rootId === 'c1') {"
        "          return {"
        "            root_chat_id: 'c1',"
        "            subagents: sub1Removed ? [] : [{ id: 'sub1', root_chat_id: 'c1', parent_chat_id: 'c1', title: 'Sub 1', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "            side_chats: [{ id: 'sc1', root_chat_id: 'c1', is_side_chat: true, title: 'Side 1', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "            messages: [],"
        "          };"
        "        }"
        "        if (rootId === 'c2') {"
        "          const sideChats = [{ id: 'sc2', root_chat_id: 'c2', is_side_chat: true, title: 'Side 2', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }];"
        "          if (scEmptyCreated) sideChats.push({ id: 'sc-empty', root_chat_id: 'c2', is_side_chat: true, title: 'Side Empty', status: 'idle', updated_at: '2026-01-01T00:00:00Z' });"
        "          return {"
        "            root_chat_id: 'c2',"
        "            subagents: [{ id: 'sub2', root_chat_id: 'c2', parent_chat_id: 'c2', title: 'Sub 2', status: 'idle', updated_at: '2026-01-01T00:00:00Z' }],"
        "            side_chats: sideChats,"
        "            messages: [],"
        "          };"
        "        }"
        "        return { root_chat_id: rootId, subagents: [], side_chats: [], messages: [] };"
        "      },"
        "      createSideChat: async (sourceId) => {"
        "        scEmptyCreated = true;"
        "        return { id: 'sc-empty', root_chat_id: sourceId, is_side_chat: true, title: 'Side Empty', status: 'idle', provider_id: 'p1', model: 'm1', reasoning: 'off', updated_at: '2026-01-01T00:00:00Z' };"
        "      },"
        "      subscribeGlobalEvents: (handlers) => { globalHandlers = handlers; return new Promise(() => {}); },"
        "      stopChat: async () => {"
        "        if (stopChatThrows) throw new Error('network down');"
        "        return { stopped: true, stopped_count: 1 };"
        "      },"
        "      sendChatStream: async (_chatId, _req, handlers, signal) => {"
        "        handlers.onUserSaved({ id: 'u-stop', chat_id: 'c1', seq: 4, role: 'user', content: 'fail stop', thinking: '', blocks: [], created_at: '2026-01-01T00:00:04Z' }, { runId: 'srv-stop-fail', seq: 1 });"
        "        handlers.onStage({ stage: 'waiting_response', completed: [], elapsed_total_ms: 5 }, { runId: 'srv-stop-fail', seq: 2 });"
        "        await new Promise((_res, rej) => {"
        "          if (signal?.aborted) { rej(new DOMException('Aborted', 'AbortError')); return; }"
        "          signal?.addEventListener('abort', () => rej(new DOMException('Aborted', 'AbortError')), { once: true });"
        "        });"
        "      },"
        "    }"
        "  }"
        "});"
        "ctx.globalThis = ctx;"
        "vm.runInContext(js, ctx);"
        "await ctx.__lastActions.init();"
        "await new Promise((r) => setTimeout(r, 20));"
        "const globalHandlersCaptured = Boolean(globalHandlers && typeof globalHandlers.onChatCreated === 'function' && typeof globalHandlers.onChatUpdated === 'function' && typeof globalHandlers.onChatDeleted === 'function');"
        "const sc1UnloadedBefore = ctx.__lastUseStore().messagesByChat['sc1'] === undefined;"
        "sub1Removed = true;"
        "globalHandlers.onSubagentsRemoved({ root_chat_id: 'c1', chat_ids: ['sub1'] });"
        "const afterSubRmSync = ctx.__lastUseStore();"
        "const switchedToSc1OnRemove = afterSubRmSync.activeRightTabIdByRoot['c1'] === 'sc1' && afterSubRmSync.activeSubagentIdByRoot['c1'] === 'sc1';"
        "await new Promise((r) => setTimeout(r, 25));"
        "const afterSubRmAsync = ctx.__lastUseStore();"
        "const sc1LoadedOnRemove = afterSubRmAsync.messagesByChat['sc1']?.length === 2;"
        "await ctx.__lastActions.selectChat('c2');"
        "await new Promise((r) => setTimeout(r, 20));"
        "const sc2UnloadedBefore = ctx.__lastUseStore().messagesByChat['sc2'] === undefined;"
        "ctx.__lastActions.closeRightPanelTab('sub2');"
        "const afterCloseTabSync = ctx.__lastUseStore();"
        "const switchedToSc2OnClose = afterCloseTabSync.activeRightTabIdByRoot['c2'] === 'sc2' && afterCloseTabSync.activeSubagentIdByRoot['c2'] === 'sc2';"
        "await new Promise((r) => setTimeout(r, 25));"
        "const sc2LoadedOnClose = ctx.__lastUseStore().messagesByChat['sc2']?.length === 2;"
        "delayC1Ms = 20;"
        "c1Messages = [{ id: 'm1', chat_id: 'c1', seq: 1, role: 'user', content: 'fetched msg 1', thinking: '', blocks: [], created_at: '2026-01-01T00:00:00Z' }];"
        "const selRaceP = ctx.__lastActions.selectChat('c1');"
        "await new Promise((r) => setTimeout(r, 5));"
        "globalHandlers.onTurnEvent({ chat_id: 'c1', run_id: 'sse-race-1', seq: 1, event: 'user_saved', data: { id: 'm2', chat_id: 'c1', seq: 2, role: 'user', content: 'sse msg 2', thinking: '', blocks: [], created_at: '2026-01-01T00:00:01Z' } });"
        "globalHandlers.onTurnEvent({ chat_id: 'c1', run_id: 'sse-race-1', seq: 2, event: 'done', data: { message: { id: 'm3', chat_id: 'c1', seq: 3, role: 'assistant', content: 'sse msg 3', thinking: '', blocks: [], created_at: '2026-01-01T00:00:02Z' }, stopped: false, title_pending: false } });"
        "await selRaceP;"
        "delayC1Ms = 0;"
        "const raceMsgs = ctx.__lastUseStore().messagesByChat['c1'] || [];"
        "const racePreservedAllThree = raceMsgs.length === 3 && raceMsgs.map((m) => m.seq).join(',') === '1,2,3';"
        "globalHandlers.onTurnEvent({ chat_id: 'c1', run_id: 'meta-run-1', seq: 1, event: 'title_updated', data: { chat_id: 'c1', title: 'Meta Sync Title' } });"
        "globalHandlers.onTurnEvent({ chat_id: 'c1', run_id: 'meta-run-2', seq: 1, event: 'compacted', data: { compaction: { id: 'cmp-meta-1', chat_id: 'c1', after_seq: 3, focus: '', summary: 'compacted summary', tokens_before: 1200, tokens_after: 200, created_at: '2026-01-01T00:00:03Z' }, context_tokens: 200, context_window: 256000 } });"
        "const afterMeta = ctx.__lastUseStore();"
        "const metaDidNotResurrectLive = afterMeta.liveStreamsByChat['c1'] === undefined && afterMeta.chats.find((c) => c.id === 'c1')?.status === 'idle' && afterMeta.chats.find((c) => c.id === 'c1')?.title === 'Meta Sync Title' && afterMeta.compactionsByChat['c1']?.length === 1;"
        "await ctx.__lastActions.selectChat('c2');"
        "sc1Messages = ["
        "  ...sc1Messages,"
        "  { id: 'sc1-m3', chat_id: 'sc1', seq: 3, role: 'user', content: 'side q2', thinking: '', blocks: [], created_at: '2026-01-01T00:00:02Z' },"
        "];"
        "await ctx.__lastActions.selectChat('c1');"
        "await new Promise((r) => setTimeout(r, 25));"
        "const sc1RefreshedOnReturn = ctx.__lastUseStore().messagesByChat['sc1']?.length === 3;"
        "await ctx.__lastActions.selectChat('c2');"
        "await ctx.__lastActions.createAndOpenSideChat({ sourceChatId: 'c2' });"
        "const emptyBeforeReturn = ctx.__lastUseStore().messagesByChat['sc-empty']?.length === 0;"
        "await ctx.__lastActions.selectChat('c1');"
        "scEmptyMessages = ["
        "  { id: 'sce-1', chat_id: 'sc-empty', seq: 1, role: 'user', content: 'm1', thinking: '', blocks: [], created_at: '2026-01-01T00:00:00Z' },"
        "  { id: 'sce-2', chat_id: 'sc-empty', seq: 2, role: 'assistant', content: 'm2', thinking: '', blocks: [], created_at: '2026-01-01T00:00:01Z' },"
        "  { id: 'sce-3', chat_id: 'sc-empty', seq: 3, role: 'user', content: 'm3', thinking: '', blocks: [], created_at: '2026-01-01T00:00:02Z' },"
        "];"
        "await ctx.__lastActions.selectChat('c2');"
        "await new Promise((r) => setTimeout(r, 25));"
        "const scEmptyRefreshedOnReturn = emptyBeforeReturn && ctx.__lastUseStore().messagesByChat['sc-empty']?.length === 3;"
        "await ctx.__lastActions.selectChat('c1');"
        "stopChatThrows = true;"
        "const pFailStopSend = ctx.__lastActions.sendMessage('c1', [{ type: 'text', text: 'fail stop' }], []);"
        "await new Promise((r) => setTimeout(r, 10));"
        "await ctx.__lastActions.stopGeneration('c1');"
        "await new Promise((r) => setTimeout(r, 25));"
        "await pFailStopSend;"
        "const afterStopError = ctx.__lastUseStore();"
        "const stopErrorClearsGenerating = afterStopError.liveStreamsByChat['c1'] === undefined && afterStopError.chats.find((c) => c.id === 'c1')?.status === 'idle' && String(afterStopError.errorsByChat['c1'] || '').includes('network down') && afterStopError.error === null;"
        "console.log(JSON.stringify({"
        "  globalHandlersCaptured, sc1UnloadedBefore, switchedToSc1OnRemove, sc1LoadedOnRemove,"
        "  sc2UnloadedBefore, switchedToSc2OnClose, sc2LoadedOnClose,"
        "  racePreservedAllThree, metaDidNotResurrectLive,"
        "  sc1RefreshedOnReturn, scEmptyRefreshedOnReturn, stopErrorClearsGenerating"
        "}));"
    )
    res = subprocess.run(
        ["node", "--no-warnings", "--input-type=module", "-e", node_script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    parsed = {}
    if res.returncode == 0 and res.stdout.strip():
        try:
            parsed = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            parsed = {}
    ok = res.returncode == 0 and all(
        parsed.get(k) is True
        for k in (
            "globalHandlersCaptured",
            "sc1UnloadedBefore",
            "switchedToSc1OnRemove",
            "sc1LoadedOnRemove",
            "sc2UnloadedBefore",
            "switchedToSc2OnClose",
            "sc2LoadedOnClose",
            "racePreservedAllThree",
            "metaDidNotResurrectLive",
            "sc1RefreshedOnReturn",
            "scEmptyRefreshedOnReturn",
            "stopErrorClearsGenerating",
        )
    )
    logger.check(
        "store.ts sync regressions: tab fallback auto-loads side_chat, selectChat race keeps fresher SSE msgs, meta events stay idle, return refreshes open side tab, and stop error clears generating",
        ok,
        f"rc={res.returncode} result={parsed} stderr={res.stderr.strip()[:200]}",
    )


def run_frontend_perf_store_check(logger: SuiteLogger) -> None:
    logger.info("\n=== Frontend Store Perf: shallowEqual, rAF Coalescing & LRU Cache ===")
    store_path = os.path.join(ROOT, "frontend", "src", "state", "store.ts")
    node_script = (
        "import fs from 'node:fs';"
        "import { stripTypeScriptTypes } from 'node:module';"
        "import vm from 'node:vm';"
        f"const raw = fs.readFileSync({json.dumps(store_path)}, 'utf8');"
        "const body = stripTypeScriptTypes(raw)"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'react';/, 'const { useRef, useSyncExternalStore } = globalThis.__mockReact;')"
        "  .replace(/import\\s+\\{[^}]+\\}\\s+from\\s+'\\.\\.\\/api\\/client';/, 'const { api } = globalThis.__mockClient;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/segments';/, 'const { areComposerSegmentsEqual, extractCompactCommandSegments, fromWireSegments, hasSendableDraftContent, normalizeComposerSegments, segmentsToPlainText, toWireSegments } = globalThis.__mockSegments;')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/filePaths';/, 'const normalizeFilePathKey = (p) => String(p || \"\").trim().replace(/\\\\\\\\/g, \"/\").toLowerCase(); const makeFileTabId = (p) => \"file:\" + normalizeFilePathKey(p);')\n"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/browserUrls';/, 'const makeBrowserTabId = () => \"browser:\" + Date.now(); const parseLocalhostUrl = (u) => { const s = String(u || \"\").trim(); if (!s) return null; try { const p = new URL(s.startsWith(\"http://\") || s.startsWith(\"https://\") ? s : \"http://\" + s); return (p.hostname === \"localhost\" || p.hostname === \"127.0.0.1\") ? p.href : null; } catch { return null; } };')"
        "  .replace(/import\\s+\\{[\\s\\S]*?\\}\\s+from\\s+'\\.\\.\\/utils\\/notifications';/, 'const handleBrowserCompletionNotification = () => {}; const handleBrowserUrgentAlert = () => {};')"
        "  .replace(/export\\s+const\\s+harnessActions\\s*=/, 'const harnessActions = globalThis.__lastActions =')"
        "  .replace(/export\\s+function\\s+useHarnessStore/, 'globalThis.__lastUseStore = function useHarnessStore')"
        "  .replace(/export\\s+function\\s+useStoreSelector/, 'globalThis.__lastUseStoreSelector = function useStoreSelector')"
        "  .replace(/export\\s+function\\s+shallowEqual/, 'globalThis.__lastShallowEqual = function shallowEqual')"
        "  .replace(/export\\s+function\\s+/g, 'function ')"
        "  .replace(/import\\.meta\\.hot/g, 'undefined');"
        "const js = '(() => {\\n' + body + '\\n})();';"
        "let rafSeq = 1;"
        "const rafQueue = new Map();"
        "let isMobile = false;"
        "let globalHandlers = null;"
        "let capturedSubscribe = null;"
        "const chatIds = Array.from({ length: 12 }, (_, i) => `c${i + 1}`);"
        "const ctx = vm.createContext({"
        "  console, Error, setTimeout, clearTimeout, queueMicrotask, AbortController, DOMException, performance,"
        "  window: {"
        "    matchMedia: () => ({ matches: isMobile }),"
        "    addEventListener: () => {},"
        "    removeEventListener: () => {},"
        "  },"
        "  requestAnimationFrame: (cb) => { const id = rafSeq++; rafQueue.set(id, cb); return id; },"
        "  cancelAnimationFrame: (id) => { rafQueue.delete(id); },"
        "  __mockReact: {"
        "    useRef: (init) => ({ current: init }),"
        "    useSyncExternalStore: (sub, get) => { capturedSubscribe = sub; return get(); },"
        "  },"
        "  __mockSegments: {"
        "    normalizeComposerSegments: (x) => Array.isArray(x) ? x.filter((s) => s && ((s.type === 'text' && s.text.length > 0) || (s.type === 'quote' && s.text.length > 0))) : [],"
        "    areComposerSegmentsEqual: (a, b) => JSON.stringify(a) === JSON.stringify(b),"
        "    extractCompactCommandSegments: () => ({ matched: false, focus: '' }),"
        "    hasSendableDraftContent: (x) => Array.isArray(x) && x.length > 0,"
        "    segmentsToPlainText: (x) => (x || []).map((s) => s.text).join(''),"
        "    toWireSegments: (x) => x,"
        "    fromWireSegments: (x) => x,"
        "  },"
        "  __mockClient: {"
        "    api: {"
        "      listProviders: async () => [{ id: 'p1', name: 'Gemini', base_url: 'http://x', selected_models: ['m1'] }],"
        "      listProjects: async () => [],"
        "      listChats: async () => chatIds.map((id) => ({ id, title: id, status: 'idle', updated_at: '2026-01-01T00:00:00Z' })),"
        "      listTerminals: async () => [],"
        "      getChat: async (id) => ({"
        "        chat: { id, title: id, status: 'idle', updated_at: '2026-01-01T00:00:00Z' },"
        "        live_turn: null,"
        "        messages: [{ id: `m-${id}`, chat_id: id, seq: 1, role: 'user', content: `msg ${id}`, thinking: '', blocks: [], created_at: '2026-01-01T00:00:00Z' }],"
        "        compactions: [],"
        "      }),"
        "      getChatSubagents: async (rootId) => ({ root_chat_id: rootId, subagents: [], side_chats: [], messages: [] }),"
        "      updateEventsWatch: async () => ({ live_turns: [] }),"
        "      getToolCallDetail: async () => ({ id: 't1', arguments: '{}', result: 'ok' }),"
        "      subscribeGlobalEvents: (handlers) => { globalHandlers = handlers; return new Promise(() => {}); },"
        "    }"
        "  }"
        "});"
        "ctx.globalThis = ctx;"
        "vm.runInContext(js, ctx);"
        "const { shallowPrimitivesOk, shallowArraysOk, shallowObjectsOk } = vm.runInContext(`(() => {"
        "  const se = globalThis.__lastShallowEqual;"
        "  return {"
        "    shallowPrimitivesOk: se(1, 1) === true && se(NaN, NaN) === true && se('a', 'a') === true && se(1, 2) === false && se('a', null) === false && se(null, {}) === false,"
        "    shallowArraysOk: se([1, 'x', true], [1, 'x', true]) === true && se([1, 2], [1, 3]) === false && se([1], [1, 2]) === false && se([], {}) === false,"
        "    shallowObjectsOk: se({ a: 1, b: 'ok' }, { b: 'ok', a: 1 }) === true && se({ a: 1 }, { a: 2 }) === false && se({ a: 1 }, { a: 1, b: undefined }) === false,"
        "  };"
        "})()`, ctx);"
        "await ctx.__lastActions.init();"
        "ctx.__lastUseStore();"
        "isMobile = true;"
        "globalHandlers.onTurnEvent({"
        "  chat_id: 'c1',"
        "  run_id: 'raf-run-1',"
        "  seq: 1,"
        "  event: 'stage',"
        "  data: { stage: 'streaming', completed: [], elapsed_total_ms: 1 },"
        "});"
        "for (const [, cb] of Array.from(rafQueue.entries())) { rafQueue.clear(); cb(performance.now()); }"
        "let notifyCount = 0;"
        "const unsub = capturedSubscribe(() => { notifyCount += 1; });"
        "for (let i = 2; i <= 51; i += 1) {"
        "  globalHandlers.onTurnEvent({"
        "    chat_id: 'c1',"
        "    run_id: 'raf-run-1',"
        "    seq: i,"
        "    event: i % 2 === 0 ? 'thinking' : 'content',"
        "    data: { delta: i % 2 === 0 ? `t${i};` : `c${i};` },"
        "  });"
        "}"
        "const rafSyncNotifyZero = notifyCount === 0;"
        "const rafBatch = Array.from(rafQueue.entries());"
        "rafQueue.clear();"
        "for (const [, cb] of rafBatch) cb(performance.now());"
        "const rafTickNotifyOnce = notifyCount === 1;"
        "const afterRafSnap = ctx.__lastUseStore();"
        "const rafDeltasMerged = Boolean(afterRafSnap.liveStreamsByChat['c1']?.targetContent?.includes('c51;')) && Boolean(afterRafSnap.liveStreamsByChat['c1']?.targetThinking?.includes('t50;'));"
        "unsub();"
        "isMobile = false;"
        "for (let i = 2; i <= 12; i += 1) {"
        "  await ctx.__lastActions.selectChat(`c${i}`);"
        "}"
        "const afterLru = ctx.__lastUseStore();"
        "const cachedKeys = Object.keys(afterLru.messagesByChat);"
        "const lruCountOk = afterLru.activeChatId === 'c12' && cachedKeys.length <= 9 && cachedKeys.length === 9;"
        "const lruEvictedOldest = !('c1' in afterLru.messagesByChat) && !('c2' in afterLru.messagesByChat) && !('c3' in afterLru.messagesByChat);"
        "const lruKeptRecent = 'c12' in afterLru.messagesByChat && 'c11' in afterLru.messagesByChat && 'c4' in afterLru.messagesByChat;"
        "console.log(JSON.stringify({"
        "  shallowPrimitivesOk, shallowArraysOk, shallowObjectsOk,"
        "  rafSyncNotifyZero, rafTickNotifyOnce, rafDeltasMerged,"
        "  lruCountOk, lruEvictedOldest, lruKeptRecent"
        "}));"
    )
    res = subprocess.run(
        ["node", "--no-warnings", "--input-type=module", "-e", node_script],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=15,
    )
    parsed = {}
    if res.returncode == 0 and res.stdout.strip():
        try:
            parsed = json.loads(res.stdout.strip().splitlines()[-1])
        except Exception:
            parsed = {}
    ok = res.returncode == 0 and all(
        parsed.get(k) is True
        for k in (
            "shallowPrimitivesOk",
            "shallowArraysOk",
            "shallowObjectsOk",
            "rafSyncNotifyZero",
            "rafTickNotifyOnce",
            "rafDeltasMerged",
            "lruCountOk",
            "lruEvictedOldest",
            "lruKeptRecent",
        )
    )
    logger.check(
        "store.ts perf checks: shallowEqual works for primitives/arrays/objects, 50 SSE deltas coalesce via rAF into 0 sync + 1 tick notify, and messagesByChat LRU caps at 9 entries",
        ok,
        f"rc={res.returncode} result={parsed} stderr={res.stderr.strip()[:200]}",
    )


class MockTunnelBridgeServer:
    """Minimal RFC 6455 WebSocket tunnel bridge speaking the Harness2000 binary frame protocol."""

    WS_MAGIC = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
    FRAME_REQ_OPEN = 0x01
    FRAME_REQ_BODY = 0x02
    FRAME_REQ_END = 0x03
    FRAME_RES_OPEN = 0x11
    FRAME_RES_BODY = 0x12
    FRAME_RES_END = 0x13
    FRAME_RES_ERR = 0x14
    FRAME_PING = 0x20
    FRAME_PONG = 0x21

    def __init__(self) -> None:
        self._sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self._sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self._sock.bind(("127.0.0.1", 0))
        self.port = int(self._sock.getsockname()[1])
        self._sock.listen(4)
        self._sock.settimeout(0.2)
        self._stop = threading.Event()
        self.connected = threading.Event()
        self.connect_count = 0
        self.connect_path = ""
        self.auth_header = ""
        self._client: socket.socket | None = None
        self._clients: set[socket.socket] = set()
        self._client_lock = threading.Lock()
        self._send_lock = threading.Lock()
        self._resp_cond = threading.Condition()
        self._responses: dict[bytes, dict] = {}
        self._thread = threading.Thread(target=self._accept_loop, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def wait_connected(self, timeout: float = 8.0) -> bool:
        return self.connected.wait(timeout=timeout)

    def stop(self) -> None:
        self._stop.set()
        with self._client_lock:
            clients = list(self._clients)
            self._client = None
        self.connected.clear()
        for client in clients:
            try:
                client.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            try:
                client.close()
            except OSError:
                pass
        try:
            self._sock.close()
        except OSError:
            pass
        self._thread.join(timeout=3.0)

    def _recv_exact(self, conn: socket.socket, n: int) -> bytes | None:
        buf = bytearray()
        while len(buf) < n:
            try:
                chunk = conn.recv(n - len(buf))
            except OSError:
                return None
            if not chunk:
                return None
            buf.extend(chunk)
        return bytes(buf)

    def _read_ws_frame(self, conn: socket.socket) -> tuple[int, bytes] | None:
        hdr = self._recv_exact(conn, 2)
        if hdr is None:
            return None
        b0, b1 = hdr[0], hdr[1]
        opcode = b0 & 0x0F
        masked = (b1 & 0x80) != 0
        length = b1 & 0x7F
        if length == 126:
            ext = self._recv_exact(conn, 2)
            if ext is None:
                return None
            length = struct.unpack(">H", ext)[0]
        elif length == 127:
            ext = self._recv_exact(conn, 8)
            if ext is None:
                return None
            length = struct.unpack(">Q", ext)[0]
        mask_key = b""
        if masked:
            mask_key = self._recv_exact(conn, 4)
            if mask_key is None:
                return None
        payload = self._recv_exact(conn, length) if length > 0 else b""
        if payload is None:
            return None
        if masked and payload:
            payload = bytes(b ^ mask_key[i % 4] for i, b in enumerate(payload))
        return opcode, payload

    def _send_ws_frame(self, opcode: int, payload: bytes) -> None:
        conn = self._client
        if conn is None:
            raise RuntimeError("Tunnel client is not connected")
        length = len(payload)
        header = bytearray([0x80 | (opcode & 0x0F)])
        if length <= 125:
            header.append(length)
        elif length <= 65535:
            header.append(126)
            header.extend(struct.pack(">H", length))
        else:
            header.append(127)
            header.extend(struct.pack(">Q", length))
        with self._send_lock:
            conn.sendall(bytes(header) + payload)

    def _accept_loop(self) -> None:
        while not self._stop.is_set():
            try:
                conn, _ = self._sock.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            conn.settimeout(None)
            with self._client_lock:
                self._clients.add(conn)
            threading.Thread(target=self._handle_client, args=(conn,), daemon=True).start()

    def _handle_client(self, conn: socket.socket) -> None:
        try:
            raw = bytearray()
            while b"\r\n\r\n" not in raw:
                chunk = conn.recv(4096)
                if not chunk:
                    conn.close()
                    return
                raw.extend(chunk)
                if len(raw) > 32768:
                    conn.close()
                    return
            head_bytes = bytes(raw.split(b"\r\n\r\n", 1)[0])
            lines = head_bytes.decode("utf-8", errors="replace").split("\r\n")
            req_parts = lines[0].split(" ")
            self.connect_path = req_parts[1] if len(req_parts) > 1 else ""
            headers: dict[str, str] = {}
            for line in lines[1:]:
                if ":" in line:
                    k, v = line.split(":", 1)
                    headers[k.strip().lower()] = v.strip()
            self.auth_header = headers.get("authorization", "")
            ws_key = headers.get("sec-websocket-key", "")
            accept = base64.b64encode(
                hashlib.sha1((ws_key + self.WS_MAGIC).encode("ascii")).digest()
            ).decode("ascii")
            handshake = (
                "HTTP/1.1 101 Switching Protocols\r\n"
                "Upgrade: websocket\r\n"
                "Connection: Upgrade\r\n"
                f"Sec-WebSocket-Accept: {accept}\r\n"
                "\r\n"
            ).encode("ascii")
            conn.sendall(handshake)
            old_client: socket.socket | None = None
            with self._client_lock:
                if self._client is not None and self._client is not conn:
                    old_client = self._client
                self._client = conn
                self.connect_count += 1
            if old_client is not None:
                try:
                    old_client.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                try:
                    old_client.close()
                except OSError:
                    pass
            self.connected.set()

            while not self._stop.is_set():
                frame = self._read_ws_frame(conn)
                if frame is None:
                    break
                opcode, payload = frame
                if opcode == 0x08:
                    break
                if opcode == 0x09:
                    self._send_ws_frame(0x0A, payload)
                    continue
                if opcode == 0x0A or opcode != 0x02 or not payload:
                    continue
                tag = payload[0]
                if tag == self.FRAME_PING:
                    self._send_ws_frame(0x02, bytes([self.FRAME_PONG]) + payload[1:])
                    continue
                if len(payload) < 17:
                    continue
                req_id = payload[1:17]
                with self._resp_cond:
                    entry = self._responses.get(req_id)
                    if entry is None:
                        continue
                    if tag == self.FRAME_RES_OPEN and len(payload) >= 19:
                        entry["status"] = struct.unpack(">H", payload[17:19])[0]
                        entry["headers"] = json.loads(payload[19:].decode("utf-8"))
                    elif tag == self.FRAME_RES_BODY:
                        entry["body"].extend(payload[17:])
                    elif tag == self.FRAME_RES_END:
                        entry["done"] = True
                        self._resp_cond.notify_all()
                    elif tag == self.FRAME_RES_ERR:
                        entry["error"] = payload[17:].decode("utf-8", errors="replace")
                        entry["done"] = True
                        self._resp_cond.notify_all()
        except OSError:
            pass
        finally:
            dropped_active = False
            with self._client_lock:
                self._clients.discard(conn)
                if self._client is conn:
                    self._client = None
                    self.connected.clear()
                    dropped_active = True
            if dropped_active:
                with self._resp_cond:
                    for entry in self._responses.values():
                        if not entry["done"]:
                            entry["error"] = "Tunnel client disconnected"
                            entry["done"] = True
                    self._resp_cond.notify_all()
            try:
                conn.close()
            except OSError:
                pass

    def tunnel_request(
        self,
        method: str,
        path: str,
        headers: list[tuple[str, str]] | None = None,
        body: bytes = b"",
        client_ip: str = "198.51.100.42",
        timeout: float = 10.0,
    ) -> tuple[int, list[tuple[str, str]], bytes, str | None]:
        req_id = uuid.uuid4().bytes
        entry = {
            "status": 0,
            "headers": [],
            "body": bytearray(),
            "done": False,
            "error": None,
        }
        with self._resp_cond:
            self._responses[req_id] = entry

        meta = json.dumps(
            {
                "method": method,
                "path": path,
                "client_ip": client_ip,
                "headers": headers or [],
            }
        ).encode("utf-8")
        if self._client is None:
            self.wait_connected(timeout=min(timeout, 2.0))
        self._send_ws_frame(
            0x02,
            bytes([self.FRAME_REQ_OPEN]) + req_id + struct.pack(">I", len(meta)) + meta,
        )
        if body:
            self._send_ws_frame(0x02, bytes([self.FRAME_REQ_BODY]) + req_id + body)
        self._send_ws_frame(0x02, bytes([self.FRAME_REQ_END]) + req_id)

        deadline = time.monotonic() + timeout
        with self._resp_cond:
            while not entry["done"]:
                rem = deadline - time.monotonic()
                if rem <= 0:
                    self._responses.pop(req_id, None)
                    raise TimeoutError(f"Tunnel request {method} {path} timed out")
                self._resp_cond.wait(timeout=rem)
            self._responses.pop(req_id, None)
            return entry["status"], entry["headers"], bytes(entry["body"]), entry["error"]


def run_remote_tunnel_suite(exe_path: str, logger: SuiteLogger) -> None:
    logger.info("\n=== Remote Tunnel, PIN Auth & Dist Static Serving ===")
    dist_dir = os.path.join(ROOT, "frontend", "dist")
    has_dist = os.path.isfile(os.path.join(dist_dir, "index.html"))
    logger.check("frontend/dist/index.html exists for static serving", has_dist, f"dist={dist_dir}")
    if not has_dist:
        return

    bridge = MockTunnelBridgeServer()
    bridge.start()
    backend_port = pick_free_port()
    base_url = f"http://127.0.0.1:{backend_port}"
    tunnel_secret = "test-tunnel-secret-alpha-01"

    with temp_dir_force(prefix="harness2000_remote_test_") as tmpdir:
        test_db = os.path.join(tmpdir, "remote_test.db")
        test_attachments = os.path.join(tmpdir, "remote_attachments")
        test_log = os.path.join(tmpdir, "remote_AppLogs.txt")
        test_config = os.path.join(tmpdir, "remote_config")
        proc_out_path = os.path.join(tmpdir, "remote_stdout.log")

        cmd = resolve_backend_command(exe_path, logger)
        env = os.environ.copy()
        env["HARNESS_HOST"] = "127.0.0.1"
        env["HARNESS_PORT"] = str(backend_port)
        env["HARNESS_DB_PATH"] = test_db
        env["HARNESS_ATTACHMENTS_DIR"] = test_attachments
        env["HARNESS_LOG_PATH"] = test_log
        env["HARNESS_CONFIG_DIR"] = test_config
        env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
        env["HARNESS_DISABLE_USAGE_GUARD"] = "1"
        env["HARNESS_FRONTEND_DIST_DIR"] = dist_dir
        env["HARNESS_STT_PRELOAD"] = "0"
        env["HARNESS_TUNNEL_ENABLED"] = "true"
        env["HARNESS_TUNNEL_URL"] = f"http://127.0.0.1:{bridge.port}"
        env["HARNESS_TUNNEL_SECRET"] = tunnel_secret
        env["NO_PROXY"] = "127.0.0.1,localhost,127.0.0.2,::1"
        env["no_proxy"] = "127.0.0.1,localhost,127.0.0.2,::1"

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
            logger.check("remote test backend healthy", healthy, f"url={base_url}")
            if not healthy:
                return

            # 1. Local static SPA serving + local session bypasses PIN
            idx_code, idx_headers, idx_bytes = http_bytes(base_url, "/")
            idx_html = idx_bytes.decode("utf-8", errors="replace")
            logger.check(
                "local GET / serves built frontend/dist HTML",
                idx_code == 200 and "<html" in idx_html.lower() and "harness2000" in idx_html.lower(),
                f"status={idx_code} ctype={idx_headers.get('content-type')} bytes={len(idx_bytes)}",
            )

            sess_code, sess_body = http_json(base_url, "GET", "/api/remote/session")
            logger.check(
                "local GET /api/remote/session bypasses PIN",
                sess_code == 200
                and isinstance(sess_body, dict)
                and sess_body.get("is_tunnel") is False
                and sess_body.get("authenticated") is True,
                f"status={sess_code} body={sess_body}",
            )

            # 2. Wait for WebSocket tunnel bridge connection and check settings
            connected = bridge.wait_connected(timeout=8.0)
            logger.check(
                "backend connects outbound WebSocket to bridge with Bearer secret",
                connected
                and bridge.connect_path == "/_tunnel/connect"
                and bridge.auth_header == f"Bearer {tunnel_secret}",
                f"connected={connected} path={bridge.connect_path}",
            )
            if not connected:
                return

            rt_deadline = time.monotonic() + 3.0
            rt_settings = None
            while time.monotonic() < rt_deadline:
                sc, sb = http_json(base_url, "GET", "/api/remote/settings")
                if sc == 200 and isinstance(sb, dict) and sb.get("connected") is True:
                    rt_settings = sb
                    break
                time.sleep(0.05)
            logger.check(
                "local GET /api/remote/settings reports connected=true and default PIN",
                isinstance(rt_settings, dict)
                and rt_settings.get("enabled") is True
                and rt_settings.get("has_secret") is True
                and rt_settings.get("connected") is True
                and rt_settings.get("using_default_pin") is True,
                f"settings={rt_settings}",
            )

            # 3. Settings validation + live PIN change locally
            bad_pin_code, _ = http_json(base_url, "PUT", "/api/remote/settings", {"pin": "12"})
            bad_url_code, _ = http_json(base_url, "PUT", "/api/remote/settings", {"url": "ftp://bad"})
            good_pin_code, good_pin_body = http_json(
                base_url, "PUT", "/api/remote/settings", {"pin": "4321"}
            )
            logger.check(
                "local PUT /api/remote/settings validates PIN/URL and rotates PIN without dropping tunnel",
                bad_pin_code == 400
                and bad_url_code == 400
                and good_pin_code == 200
                and isinstance(good_pin_body, dict)
                and good_pin_body.get("using_default_pin") is False
                and bridge.connected.is_set()
                and bridge.connect_count == 1,
                f"bad_pin={bad_pin_code} bad_url={bad_url_code} good_pin={good_pin_code} connects={bridge.connect_count}",
            )

            # 4. Tunnel security gates (unauth 401, local-only 403, static HTML 200)
            t_chats_unauth, _, _, _ = bridge.tunnel_request("GET", "/api/chats")
            t_settings_forbid, _, _, _ = bridge.tunnel_request("GET", "/api/remote/settings")
            t_pick_forbid, _, _, _ = bridge.tunnel_request("POST", "/api/projects/pick-folder")
            t_sess_status, _, t_sess_bytes, _ = bridge.tunnel_request("GET", "/api/remote/session")
            t_sess_json = json.loads(t_sess_bytes.decode("utf-8"))
            t_root_status, _, t_root_bytes, _ = bridge.tunnel_request("GET", "/")
            logger.check(
                "tunnel blocks unauth /api/chats (401), local-only endpoints (403), and serves SPA (200)",
                t_chats_unauth == 401
                and t_settings_forbid == 403
                and t_pick_forbid == 403
                and t_sess_status == 200
                and t_sess_json.get("is_tunnel") is True
                and t_sess_json.get("authenticated") is False
                and t_root_status == 200
                and b"<html" in t_root_bytes.lower(),
                f"unauth={t_chats_unauth} settings={t_settings_forbid} pick={t_pick_forbid} root={t_root_status}",
            )

            # 5. Tunnel PIN auth -> HttpOnly Secure cookie -> authorized API -> logout
            wrong_pin_status, _, wrong_pin_bytes, _ = bridge.tunnel_request(
                "POST",
                "/api/remote/auth",
                headers=[("content-type", "application/json")],
                body=json.dumps({"pin": "0000"}).encode("utf-8"),
            )
            wrong_pin_json = json.loads(wrong_pin_bytes.decode("utf-8"))
            ok_pin_status, ok_pin_headers, _, _ = bridge.tunnel_request(
                "POST",
                "/api/remote/auth",
                headers=[("content-type", "application/json")],
                body=json.dumps({"pin": "4321"}).encode("utf-8"),
            )
            set_cookie_vals = [v for k, v in ok_pin_headers if k.lower() == "set-cookie"]
            raw_set_cookie = set_cookie_vals[0] if set_cookie_vals else ""
            cookie_pair = raw_set_cookie.split(";", 1)[0].strip() if raw_set_cookie else ""
            lower_sc = raw_set_cookie.lower()
            cookie_flags_ok = (
                cookie_pair.startswith("h2k_session=")
                and "httponly" in lower_sc
                and "samesite=lax" in lower_sc
                and "secure" in lower_sc
            )
            t_chats_auth, _, t_chats_bytes, _ = bridge.tunnel_request(
                "GET",
                "/api/chats",
                headers=[("cookie", cookie_pair)],
            )
            t_logout_status, t_logout_headers, _, _ = bridge.tunnel_request(
                "POST",
                "/api/remote/logout",
                headers=[("cookie", cookie_pair)],
            )
            logout_sc = " ".join(v for k, v in t_logout_headers if k.lower() == "set-cookie").lower()
            logger.check(
                "tunnel PIN auth issues HttpOnly+Secure cookie, unlocks /api/chats, and logout clears cookie",
                wrong_pin_status == 401
                and wrong_pin_json.get("remaining_attempts") == 4
                and ok_pin_status == 200
                and cookie_flags_ok
                and t_chats_auth == 200
                and t_chats_bytes.startswith(b"[")
                and t_logout_status == 200
                and "max-age=0" in logout_sc,
                f"wrong={wrong_pin_status} ok={ok_pin_status} flags={cookie_flags_ok} chats={t_chats_auth} logout={t_logout_status}",
            )

            # 6. Rate-limit lock after 5 failed PIN attempts from an external IP
            rl_statuses = []
            for _ in range(6):
                st, _, _, _ = bridge.tunnel_request(
                    "POST",
                    "/api/remote/auth",
                    headers=[("content-type", "application/json")],
                    body=json.dumps({"pin": "9999"}).encode("utf-8"),
                    client_ip="203.0.113.77",
                )
                rl_statuses.append(st)
            logger.check(
                "tunnel PIN auth locks on 5th failed attempt and returns 429",
                rl_statuses == [401, 401, 401, 401, 429, 429],
                f"statuses={rl_statuses}",
            )
        finally:
            try:
                if proc.poll() is None:
                    proc.terminate()
                    try:
                        proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait(timeout=5)
            finally:
                try:
                    proc_out_file.close()
                except OSError:
                    pass
                bridge.stop()


def run_graceful_restart_suite(exe_path: str, logger: SuiteLogger) -> None:
    logger.info("\n=== Graceful Restart & Idle Gating Suite ===")
    mock_state = MockProviderState(SECRET_API_KEY)
    mock_port = pick_free_port()
    mock_server = ThreadingMockHTTPServer(("127.0.0.1", mock_port), MockOpenAIHandler, mock_state)
    mock_thread = threading.Thread(target=mock_server.serve_forever, daemon=True)
    mock_thread.start()
    mock_base_url = f"http://127.0.0.1:{mock_port}"

    def spawn_isolated_backend(tmpdir: str, label: str):
        port = pick_free_port()
        base_url = f"http://127.0.0.1:{port}"
        sub_dir = os.path.join(tmpdir, label)
        os.makedirs(sub_dir, exist_ok=True)
        staged_dummy = os.path.join(sub_dir, "harness2000_staged.exe")
        with open(staged_dummy, "wb") as sf:
            sf.write(b"MZ-STAGED-DUMMY")

        cmd = resolve_backend_command(exe_path, logger)
        env = os.environ.copy()
        env["HARNESS_HOST"] = "127.0.0.1"
        env["HARNESS_PORT"] = str(port)
        env["HARNESS_DB_PATH"] = os.path.join(sub_dir, "restart_test.db")
        env["HARNESS_ATTACHMENTS_DIR"] = os.path.join(sub_dir, "attachments")
        env["HARNESS_LOG_PATH"] = os.path.join(sub_dir, "AppLogs.txt")
        env["HARNESS_CONFIG_DIR"] = os.path.join(sub_dir, "config")
        env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
        env["HARNESS_DISABLE_USAGE_GUARD"] = "1"
        env["HARNESS_STAGED_EXE"] = staged_dummy
        env["HARNESS_STT_PRELOAD"] = "0"
        env["HARNESS_TUNNEL_ENABLED"] = "false"
        env["NO_PROXY"] = "127.0.0.1,localhost,127.0.0.2,::1"
        env["no_proxy"] = "127.0.0.1,localhost,127.0.0.2,::1"

        out_path = os.path.join(sub_dir, "stdout.log")
        out_file = open(out_path, "w", encoding="utf-8")
        proc = subprocess.Popen(
            cmd,
            cwd=BACKEND_DIR,
            env=env,
            stdout=out_file,
            stderr=subprocess.STDOUT,
            text=True,
        )
        return port, base_url, proc, out_file

    def cleanup_backend(proc: subprocess.Popen, out_file, sub: GlobalEventsSubscriber | None) -> None:
        if sub is not None:
            sub.stop()
        try:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
        finally:
            try:
                out_file.close()
            except OSError:
                pass

    def create_mock_provider(base_url: str) -> str:
        code, p_created = http_json(
            base_url,
            "POST",
            "/api/providers",
            {"name": "MockOpenAI", "base_url": f"{mock_base_url}/", "api_key": SECRET_API_KEY},
        )
        if code not in (200, 201) or not isinstance(p_created, dict) or not p_created.get("id"):
            raise RuntimeError(f"failed to create mock provider: {code} {p_created}")
        return p_created["id"]

    def start_slow_chat(base_url: str, provider_id: str, label: str):
        code, chat = http_json(
            base_url,
            "POST",
            "/api/chats",
            {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "low"},
        )
        if code not in (200, 201) or not isinstance(chat, dict) or not chat.get("id"):
            raise RuntimeError(f"failed to create chat: {code} {chat}")
        chat_id = chat["id"]
        t = threading.Thread(
            target=http_sse,
            args=(
                base_url,
                f"/api/chats/{chat_id}/send",
                {"content": f"[CASE:SLOW_STOP] Hold busy for {label}"},
            ),
            kwargs={"timeout": 15.0},
            daemon=True,
        )
        t.start()
        deadline = time.perf_counter() + 5.0
        saw_active = False
        while time.perf_counter() < deadline:
            ac, ab = http_json(base_url, "GET", "/api/system/activity")
            if ac == 200 and isinstance(ab, dict):
                gen = ab.get("generating", [])
                if any(isinstance(it, dict) and it.get("chat_id") == chat_id for it in gen):
                    saw_active = True
                    break
            time.sleep(0.05)
        return chat_id, t, saw_active

    def wait_exit_code(proc: subprocess.Popen, timeout: float = 6.0) -> int | None:
        try:
            return proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            return None

    try:
        with temp_dir_force(prefix="harness2000_restart_suite_") as tmpdir:
            # 1. mode="when_idle" when already idle (active_generating_chats == 0, stt_recording == False)
            _, base_url, proc, out_file = spawn_isolated_backend(tmpdir, "when_idle_already_idle")
            sub = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                sub = GlobalEventsSubscriber(base_url, path="/api/events?selective=1")
                sub_ok = healthy and sub.start(timeout=5.0)
                if sub_ok:
                    sub.wait_for(lambda name, _: name == "active_turns_sync", timeout=4.0)
                code, body = http_json(
                    base_url, "POST", "/api/system/restart", {"mode": "when_idle"}
                )
                sse_ev = (
                    sub.wait_for(
                        lambda name, payload: name == "system_update_changed"
                        and isinstance(payload, dict)
                        and isinstance(payload.get("status"), dict)
                        and payload["status"].get("restarting") is True,
                        timeout=3.0,
                    )
                    if sub_ok
                    else None
                )
                exit_code = wait_exit_code(proc, timeout=6.0)
                logger.check(
                    "graceful_restart_when_idle_while_already_idle: returns restarting=true, emits SSE restarting=true, and exits 42",
                    healthy
                    and sub_ok
                    and code == 200
                    and isinstance(body, dict)
                    and body.get("restarting") is True
                    and body.get("active_generating_chats") == 0
                    and body.get("stt_recording") is False
                    and sse_ev is not None
                    and exit_code == 42,
                    f"healthy={healthy} sub_ok={sub_ok} code={code} body={body} sse_ev={sse_ev} exit_code={exit_code}",
                )
            finally:
                cleanup_backend(proc, out_file, sub)

            # 2. mode="now" while busy emits SSE system_update_changed with restarting=true (never resets to false)
            _, base_url, proc, out_file = spawn_isolated_backend(tmpdir, "mode_now_sse")
            sub = None
            busy_t = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                provider_id = create_mock_provider(base_url) if healthy else ""
                chat_id, busy_t, saw_active = (
                    start_slow_chat(base_url, provider_id, "mode_now") if healthy else ("", None, False)
                )
                sub = GlobalEventsSubscriber(base_url, path="/api/events?selective=1")
                sub_ok = healthy and sub.start(timeout=5.0)
                if sub_ok:
                    sub.wait_for(lambda name, _: name == "active_turns_sync", timeout=4.0)

                code, body = http_json(base_url, "POST", "/api/system/restart", {"mode": "now"})
                sse_ev = (
                    sub.wait_for(
                        lambda name, payload: name == "system_update_changed"
                        and isinstance(payload, dict)
                        and isinstance(payload.get("status"), dict)
                        and payload["status"].get("restarting") is True,
                        timeout=3.0,
                    )
                    if sub_ok
                    else None
                )
                exit_code = wait_exit_code(proc, timeout=6.0)
                update_events = [
                    payload.get("status")
                    for name, payload in (sub.snapshot() if sub_ok else [])
                    if name == "system_update_changed"
                    and isinstance(payload, dict)
                    and isinstance(payload.get("status"), dict)
                ]
                first_restarting_idx = next(
                    (i for i, ev in enumerate(update_events) if ev.get("restarting") is True),
                    None,
                )
                never_reverted = first_restarting_idx is not None and all(
                    ev.get("restarting") is True for ev in update_events[first_restarting_idx:]
                )
                logger.check(
                    "graceful_restart_now_keeps_restarting_true_over_sse: mode=now returns & emits restarting=true without reverting and exits 42",
                    healthy
                    and saw_active
                    and sub_ok
                    and code == 200
                    and isinstance(body, dict)
                    and body.get("restarting") is True
                    and body.get("restart_pending") is True
                    and sse_ev is not None
                    and never_reverted
                    and exit_code == 42,
                    f"saw_active={saw_active} code={code} body={body} events={update_events} exit_code={exit_code}",
                )
            finally:
                cleanup_backend(proc, out_file, sub)
                if busy_t is not None:
                    busy_t.join(timeout=3.0)

            # 3. mode="when_idle" waits for active turn (1 -> 0) and broadcasts restarting=true before exit 42
            _, base_url, proc, out_file = spawn_isolated_backend(tmpdir, "when_idle_wait_turn")
            sub = None
            busy_t = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                provider_id = create_mock_provider(base_url) if healthy else ""
                chat_id, busy_t, saw_active = (
                    start_slow_chat(base_url, provider_id, "when_idle_wait") if healthy else ("", None, False)
                )
                sub = GlobalEventsSubscriber(base_url, path="/api/events?selective=1")
                sub_ok = healthy and sub.start(timeout=5.0)
                if sub_ok:
                    sub.wait_for(lambda name, _: name == "active_turns_sync", timeout=4.0)

                code, body = http_json(
                    base_url, "POST", "/api/system/restart", {"mode": "when_idle"}
                )
                time.sleep(0.45)
                still_alive_while_busy = proc.poll() is None

                if chat_id:
                    http_json(base_url, "POST", f"/api/chats/{chat_id}/stop", {})
                if busy_t is not None:
                    busy_t.join(timeout=5.0)

                sse_restarting = (
                    sub.wait_for(
                        lambda name, payload: name == "system_update_changed"
                        and isinstance(payload, dict)
                        and isinstance(payload.get("status"), dict)
                        and payload["status"].get("restarting") is True
                        and payload["status"].get("active_generating_chats") == 0,
                        timeout=3.0,
                    )
                    if sub_ok
                    else None
                )
                exit_code = wait_exit_code(proc, timeout=6.0)
                logger.check(
                    "graceful_restart_waits_for_active_turn_then_transitions_to_restarting_on_completion: waits while 1 active, emits restarting=true on 1->0, exits 42",
                    healthy
                    and saw_active
                    and sub_ok
                    and code == 200
                    and isinstance(body, dict)
                    and body.get("restart_pending") is True
                    and body.get("restarting") is False
                    and body.get("active_generating_chats") == 1
                    and still_alive_while_busy
                    and sse_restarting is not None
                    and exit_code == 42,
                    f"saw_active={saw_active} code={code} body={body} alive={still_alive_while_busy} sse_restarting={sse_restarting} exit_code={exit_code}",
                )
            finally:
                cleanup_backend(proc, out_file, sub)
                if busy_t is not None:
                    busy_t.join(timeout=3.0)

            # 4. Live SSE active_generating_chats count update (2 -> 1) + cancel prevents restart
            _, base_url, proc, out_file = spawn_isolated_backend(tmpdir, "live_count_and_cancel")
            sub = None
            t1 = None
            t2 = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                provider_id = create_mock_provider(base_url) if healthy else ""
                c1, t1, ok1 = start_slow_chat(base_url, provider_id, "live_count_1") if healthy else ("", None, False)
                c2, t2, ok2 = start_slow_chat(base_url, provider_id, "live_count_2") if healthy else ("", None, False)
                sub = GlobalEventsSubscriber(base_url, path="/api/events?selective=1")
                sub_ok = healthy and sub.start(timeout=5.0)
                if sub_ok:
                    sub.wait_for(lambda name, _: name == "active_turns_sync", timeout=4.0)

                pend_code, pend_body = http_json(
                    base_url, "POST", "/api/system/restart", {"mode": "when_idle"}
                )
                http_json(base_url, "POST", f"/api/chats/{c1}/stop", {})
                if t1 is not None:
                    t1.join(timeout=5.0)

                t_drop = time.perf_counter()
                sse_one = (
                    sub.wait_for(
                        lambda name, payload: name == "system_update_changed"
                        and isinstance(payload, dict)
                        and isinstance(payload.get("status"), dict)
                        and payload["status"].get("restart_pending") is True
                        and payload["status"].get("restarting") is False
                        and payload["status"].get("active_generating_chats") == 1,
                        timeout=1.8,
                    )
                    if sub_ok
                    else None
                )
                sse_one_ms = int((time.perf_counter() - t_drop) * 1000)

                can_code, can_body = http_json(
                    base_url, "POST", "/api/system/restart", {"mode": "cancel"}
                )
                http_json(base_url, "POST", f"/api/chats/{c2}/stop", {})
                if t2 is not None:
                    t2.join(timeout=5.0)
                time.sleep(0.45)
                stayed_alive_after_cancel = proc.poll() is None

                logger.check(
                    "graceful_restart_live_count_update_and_cancel_prevents_exit: 2->1 updates immediately over SSE and cancel prevents exit",
                    healthy
                    and ok1
                    and ok2
                    and sub_ok
                    and pend_code == 200
                    and isinstance(pend_body, dict)
                    and pend_body.get("restart_pending") is True
                    and pend_body.get("restarting") is False
                    and pend_body.get("active_generating_chats") == 2
                    and sse_one is not None
                    and can_code == 200
                    and isinstance(can_body, dict)
                    and can_body.get("restart_pending") is False
                    and can_body.get("restarting") is False
                    and stayed_alive_after_cancel,
                    f"pend={pend_code}:{pend_body} sse_one={sse_one}({sse_one_ms}ms) can={can_code}:{can_body} alive={stayed_alive_after_cancel}",
                )
            finally:
                cleanup_backend(proc, out_file, sub)
                if t1 is not None:
                    t1.join(timeout=3.0)
                if t2 is not None:
                    t2.join(timeout=3.0)

            # 5. Active STT recording blocks idle restart while active_generating_chats == 0, then unlocks cleanly
            _, base_url, proc, out_file = spawn_isolated_backend(tmpdir, "stt_blocks_idle_restart")
            sub = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                sub = GlobalEventsSubscriber(base_url, path="/api/events?selective=1")
                sub_ok = healthy and sub.start(timeout=5.0)
                if sub_ok:
                    sub.wait_for(lambda name, _: name == "active_turns_sync", timeout=4.0)

                stt_start_code, stt_start_body = http_json(
                    base_url,
                    "POST",
                    "/api/stt/start",
                    {"owner_key": "stress-stt-restart"},
                    timeout=15.0,
                )
                if stt_start_code == 200:
                    code, body = http_json(
                        base_url, "POST", "/api/system/restart", {"mode": "when_idle"}
                    )
                    time.sleep(0.45)
                    alive_while_mic = proc.poll() is None
                    cancel_code, _ = http_json(
                        base_url, "POST", "/api/stt/cancel", {}, timeout=10.0
                    )
                    sse_unlocked = (
                        sub.wait_for(
                            lambda name, payload: name == "system_update_changed"
                            and isinstance(payload, dict)
                            and isinstance(payload.get("status"), dict)
                            and payload["status"].get("stt_recording") is False
                            and payload["status"].get("restarting") is True,
                            timeout=3.0,
                        )
                        if sub_ok
                        else None
                    )
                    exit_code = wait_exit_code(proc, timeout=6.0)
                    logger.check(
                        "graceful_restart_stt_recording_blocks_idle_then_unlocks_on_cancel: stt_recording blocks with active=0 & restarting=false, then unlocks and exits 42",
                        healthy
                        and sub_ok
                        and code == 200
                        and isinstance(body, dict)
                        and body.get("restart_pending") is True
                        and body.get("restarting") is False
                        and body.get("active_generating_chats") == 0
                        and body.get("stt_recording") is True
                        and alive_while_mic
                        and cancel_code == 200
                        and sse_unlocked is not None
                        and exit_code == 42,
                        f"code={code} body={body} alive={alive_while_mic} cancel={cancel_code} sse_unlocked={sse_unlocked} exit_code={exit_code}",
                    )
                else:
                    upd_code, upd_body = http_json(base_url, "GET", "/api/system/update-status")
                    logger.check(
                        "graceful_restart_stt_recording_blocks_idle_then_unlocks_on_cancel: no capture device present; update-status contract still exposes stt_recording & restarting",
                        healthy
                        and upd_code == 200
                        and isinstance(upd_body, dict)
                        and isinstance(upd_body.get("stt_recording"), bool)
                        and isinstance(upd_body.get("restarting"), bool),
                        f"stt_start={stt_start_code}:{stt_start_body} upd={upd_code}:{upd_body}",
                    )
            finally:
                cleanup_backend(proc, out_file, sub)

            # 6. Fresh SSE connect immediately delivers initial system_update_changed snapshot
            _, base_url, proc, out_file = spawn_isolated_backend(tmpdir, "sse_initial_status")
            sub = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                sub = GlobalEventsSubscriber(base_url, path="/api/events?selective=1")
                sub_ok = healthy and sub.start(timeout=5.0)
                initial_upd = (
                    sub.wait_for(
                        lambda name, payload: (
                            name == "system_update_changed"
                            and isinstance(payload, dict)
                            and isinstance(payload.get("status"), dict)
                            and payload["status"].get("restarting") is False
                            and payload["status"].get("restart_pending") is False
                        ),
                        timeout=2.5,
                    )
                    if sub_ok
                    else None
                )
                logger.check(
                    "graceful_restart_sse_initial_system_update_status: fresh SSE connect immediately emits system_update_changed(restarting=false)",
                    healthy and sub_ok and initial_upd is not None,
                    f"healthy={healthy} sub_ok={sub_ok} initial_upd={initial_upd}",
                )
            finally:
                cleanup_backend(proc, out_file, sub)

            # 7. Restarted backend retries TcpListener::bind when port is briefly still occupied
            held_port = pick_free_port()
            holder_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            holder_sock.bind(("127.0.0.1", held_port))
            holder_sock.listen(1)

            def release_holder() -> None:
                time.sleep(0.6)
                try:
                    holder_sock.close()
                except OSError:
                    pass

            sub_dir = os.path.join(tmpdir, "bind_retry")
            os.makedirs(sub_dir, exist_ok=True)
            env = os.environ.copy()
            env["HARNESS_HOST"] = "127.0.0.1"
            env["HARNESS_PORT"] = str(held_port)
            env["HARNESS_DB_PATH"] = os.path.join(sub_dir, "restart_test.db")
            env["HARNESS_ATTACHMENTS_DIR"] = os.path.join(sub_dir, "attachments")
            env["HARNESS_LOG_PATH"] = os.path.join(sub_dir, "AppLogs.txt")
            env["HARNESS_CONFIG_DIR"] = os.path.join(sub_dir, "config")
            env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
            env["HARNESS_DISABLE_USAGE_GUARD"] = "1"
            env["HARNESS_STT_PRELOAD"] = "0"
            env["HARNESS_TUNNEL_ENABLED"] = "false"
            env["NO_PROXY"] = "127.0.0.1,localhost,127.0.0.2,::1"
            env["no_proxy"] = "127.0.0.1,localhost,127.0.0.2,::1"
            out_file = open(os.path.join(sub_dir, "stdout.log"), "w", encoding="utf-8")
            proc = None
            rel_thread = threading.Thread(target=release_holder, daemon=True)
            try:
                rel_thread.start()
                proc = subprocess.Popen(
                    resolve_backend_command(exe_path, logger),
                    cwd=BACKEND_DIR,
                    env=env,
                    stdout=out_file,
                    stderr=subprocess.STDOUT,
                    text=True,
                )
                healthy = wait_for_health(f"http://127.0.0.1:{held_port}", proc, timeout=10.0)
                logger.check(
                    "graceful_restart_binds_port_when_temporarily_occupied: backend retries bind on AddrInUse and comes up healthy",
                    healthy and proc.poll() is None,
                    f"healthy={healthy} poll={proc.poll()}",
                )
            finally:
                try:
                    holder_sock.close()
                except OSError:
                    pass
                rel_thread.join(timeout=2.0)
                if proc is not None:
                    cleanup_backend(proc, out_file, None)
                else:
                    out_file.close()

            # 8. Graceful restart still exits with code 42 promptly even when SQLite WAL is locked
            _, base_url, proc, out_file = spawn_isolated_backend(tmpdir, "sqlite_lock_exit")
            lock_conn = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                db_path = os.path.join(tmpdir, "sqlite_lock_exit", "restart_test.db")
                lock_conn = sqlite3.connect(db_path, timeout=5.0, isolation_level=None)
                lock_conn.execute("BEGIN EXCLUSIVE")
                t0 = time.perf_counter()
                code, body = http_json(base_url, "POST", "/api/system/restart", {"mode": "now"})
                exit_code = wait_exit_code(proc, timeout=7.5)
                elapsed = time.perf_counter() - t0
                logger.check(
                    "graceful_restart_exits_promptly_under_active_sqlite_lock: bounded WAL/DB teardown exits code 42 in <7.5s",
                    healthy and code == 200 and exit_code == 42 and elapsed < 7.5,
                    f"healthy={healthy} code={code} body={body} exit_code={exit_code} elapsed={elapsed:.2f}s",
                )
            finally:
                if lock_conn is not None:
                    try:
                        lock_conn.execute("ROLLBACK")
                    except sqlite3.Error:
                        pass
                    try:
                        lock_conn.close()
                    except sqlite3.Error:
                        pass
                cleanup_backend(proc, out_file, None)

            # 9. Real backend_supervisor.ps1 end-to-end hot-swap restart (exit 42 -> swap staged -> relaunch)
            sup_dir = os.path.join(tmpdir, "supervisor_e2e")
            os.makedirs(sup_dir, exist_ok=True)
            sup_live_exe = os.path.join(sup_dir, "harness2000.exe")
            sup_staged_exe = os.path.join(sup_dir, "harness2000_staged.exe")
            sup_backup_exe = os.path.join(sup_dir, "harness2000.exe.bak")
            sup_pid_file = os.path.join(sup_dir, ".supervisor.pid")
            sup_log_file = os.path.join(sup_dir, ".supervisor.log")
            shutil.copy2(exe_path, sup_live_exe)
            shutil.copy2(exe_path, sup_staged_exe)

            sup_port = pick_free_port()
            sup_base_url = f"http://127.0.0.1:{sup_port}"
            sup_env = os.environ.copy()
            sup_env["HARNESS_HOST"] = "127.0.0.1"
            sup_env["HARNESS_PORT"] = str(sup_port)
            sup_env["HARNESS_DB_PATH"] = os.path.join(sup_dir, "restart_test.db")
            sup_env["HARNESS_ATTACHMENTS_DIR"] = os.path.join(sup_dir, "attachments")
            sup_env["HARNESS_LOG_PATH"] = os.path.join(sup_dir, "AppLogs.txt")
            sup_env["HARNESS_CONFIG_DIR"] = os.path.join(sup_dir, "config")
            sup_env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
            sup_env["HARNESS_DISABLE_USAGE_GUARD"] = "1"
            sup_env["HARNESS_STAGED_EXE"] = sup_staged_exe
            sup_env["HARNESS_STT_PRELOAD"] = "0"
            sup_env["HARNESS_TUNNEL_ENABLED"] = "false"
            sup_env["HARNESS_SUPERVISOR_LIVE_EXE"] = sup_live_exe
            sup_env["HARNESS_SUPERVISOR_STAGED_EXE"] = sup_staged_exe
            sup_env["HARNESS_SUPERVISOR_BACKUP_EXE"] = sup_backup_exe
            sup_env["HARNESS_SUPERVISOR_PID_FILE"] = sup_pid_file
            sup_env["HARNESS_SUPERVISOR_LOG_FILE"] = sup_log_file
            sup_env["NO_PROXY"] = "127.0.0.1,localhost,127.0.0.2,::1"
            sup_env["no_proxy"] = "127.0.0.1,localhost,127.0.0.2,::1"

            sup_script_path = os.path.join(ROOT, "backend_supervisor.ps1")
            with open(sup_script_path, "r", encoding="utf-8") as sf:
                sup_supports_isolation = "HARNESS_SUPERVISOR_PID_FILE" in sf.read()
            sup_out_file = open(os.path.join(sup_dir, "supervisor_stdout.log"), "w", encoding="utf-8")
            sup_proc = None
            sup_sub = None
            try:
                if not sup_supports_isolation:
                    logger.check(
                        "graceful_restart_supervisor_end_to_end_hotswap: supervisor handles exit 42, swaps staged binary, and relaunches healthy backend",
                        False,
                        "backend_supervisor.ps1 does not yet support HARNESS_SUPERVISOR_* isolated test overrides",
                    )
                else:
                    # Start with no staged exe first, then drop staged exe after boot so supervisor actually performs a hot-swap.
                    os.remove(sup_staged_exe)
                    sup_proc = subprocess.Popen(
                        [
                            "powershell.exe",
                            "-NoProfile",
                            "-ExecutionPolicy",
                            "Bypass",
                            "-File",
                            sup_script_path,
                        ],
                        cwd=ROOT,
                        env=sup_env,
                        stdout=sup_out_file,
                        stderr=subprocess.STDOUT,
                        text=True,
                    )
                    boot_ok = wait_for_health(sup_base_url, sup_proc, timeout=15.0)
                    shutil.copy2(exe_path, sup_staged_exe)

                    pre_code, pre_status = http_json(sup_base_url, "GET", "/api/system/update-status")
                    req_code, req_body = http_json(
                        sup_base_url, "POST", "/api/system/restart", {"mode": "when_idle"}
                    )

                    # Wait for old backend to exit, supervisor to swap staged -> live, and new backend to respond.
                    restarted_ok = False
                    post_status = None
                    deadline = time.perf_counter() + 15.0
                    while time.perf_counter() < deadline:
                        if sup_proc.poll() is not None:
                            break
                        if not os.path.exists(sup_staged_exe):
                            sc, sb = http_json(sup_base_url, "GET", "/api/system/update-status")
                            if (
                                sc == 200
                                and isinstance(sb, dict)
                                and sb.get("restarting") is False
                                and sb.get("restart_pending") is False
                                and sb.get("staged_available") is False
                            ):
                                restarted_ok = True
                                post_status = sb
                                break
                        time.sleep(0.15)

                    sse_post = None
                    if restarted_ok:
                        sup_sub = GlobalEventsSubscriber(sup_base_url, path="/api/events?selective=1")
                        if sup_sub.start(timeout=5.0):
                            sse_post = sup_sub.wait_for(
                                lambda name, payload: (
                                    name == "system_update_changed"
                                    and isinstance(payload, dict)
                                    and isinstance(payload.get("status"), dict)
                                    and payload["status"].get("restarting") is False
                                ),
                                timeout=2.5,
                            )

                    logger.check(
                        "graceful_restart_supervisor_end_to_end_hotswap: supervisor handles exit 42, swaps staged binary, and relaunches healthy backend",
                        boot_ok
                        and pre_code == 200
                        and isinstance(pre_status, dict)
                        and pre_status.get("staged_available") is True
                        and req_code == 200
                        and isinstance(req_body, dict)
                        and req_body.get("restarting") is True
                        and restarted_ok
                        and os.path.exists(sup_backup_exe)
                        and not os.path.exists(sup_staged_exe)
                        and sse_post is not None,
                        f"boot={boot_ok} pre={pre_code}:{pre_status} req={req_code}:{req_body} restarted={restarted_ok} post={post_status} bak={os.path.exists(sup_backup_exe)} staged={os.path.exists(sup_staged_exe)} sup_poll={sup_proc.poll() if sup_proc else None}",
                    )
            finally:
                if sup_sub is not None:
                    sup_sub.stop()
                if sup_proc is not None and sup_proc.poll() is None:
                    subprocess.run(
                        ["taskkill", "/F", "/T", "/PID", str(sup_proc.pid)],
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                        check=False,
                    )
                    try:
                        sup_proc.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        sup_proc.kill()
                try:
                    sup_out_file.close()
                except OSError:
                    pass
    finally:
        mock_server.shutdown()
        mock_server.server_close()


def run_access_mode_suite(exe_path: str, logger: SuiteLogger) -> None:
    logger.info("\n=== Access Mode (All / Read Only) & Terminal Approval Suite ===")
    mock_state = MockProviderState(SECRET_API_KEY)
    mock_port = pick_free_port()
    mock_server = ThreadingMockHTTPServer(("127.0.0.1", mock_port), MockOpenAIHandler, mock_state)
    mock_thread = threading.Thread(target=mock_server.serve_forever, daemon=True)
    mock_thread.start()
    mock_base_url = f"http://127.0.0.1:{mock_port}"

    try:
        with temp_dir_force(prefix="harness2000_access_mode_") as tmpdir:
            backend_port = pick_free_port()
            base_url = f"http://127.0.0.1:{backend_port}"
            proj_dir = os.path.join(tmpdir, "project")
            os.makedirs(proj_dir, exist_ok=True)
            keep_file = os.path.join(proj_dir, "existing_keep.txt")
            with open(keep_file, "w", encoding="utf-8") as kf:
                kf.write("ORIGINAL_KEEP_CONTENT_42")

            cmd = resolve_backend_command(exe_path, logger)
            env = os.environ.copy()
            env["HARNESS_HOST"] = "127.0.0.1"
            env["HARNESS_PORT"] = str(backend_port)
            env["HARNESS_DB_PATH"] = os.path.join(tmpdir, "access_mode_test.db")
            env["HARNESS_ATTACHMENTS_DIR"] = os.path.join(tmpdir, "attachments")
            env["HARNESS_LOG_PATH"] = os.path.join(tmpdir, "AppLogs.txt")
            env["HARNESS_CONFIG_DIR"] = os.path.join(tmpdir, "config")
            env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
            env["HARNESS_DISABLE_USAGE_GUARD"] = "1"
            env["HARNESS_STT_PRELOAD"] = "0"
            env["HARNESS_TUNNEL_ENABLED"] = "false"
            env["NO_PROXY"] = "127.0.0.1,localhost,127.0.0.2,::1"
            env["no_proxy"] = "127.0.0.1,localhost,127.0.0.2,::1"

            out_path = os.path.join(tmpdir, "stdout.log")
            out_file = open(out_path, "w", encoding="utf-8")
            proc = subprocess.Popen(
                cmd,
                cwd=BACKEND_DIR,
                env=env,
                stdout=out_file,
                stderr=subprocess.STDOUT,
                text=True,
            )
            events_sub: GlobalEventsSubscriber | None = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                logger.check("access_mode test backend healthy", healthy, f"url={base_url}")
                if not healthy:
                    return

                events_sub = GlobalEventsSubscriber(base_url)
                sub_ok = events_sub.start(timeout=5.0)
                logger.check("access_mode global SSE subscriber connected", sub_ok)
                if not sub_ok:
                    return

                p_code, p_body = http_json(
                    base_url,
                    "POST",
                    "/api/providers",
                    {"name": "MockOpenAI", "base_url": f"{mock_base_url}/", "api_key": SECRET_API_KEY},
                )
                provider_id = p_body.get("id", "") if isinstance(p_body, dict) else ""
                proj_code, proj_body = http_json(
                    base_url,
                    "POST",
                    "/api/projects",
                    {"name": "AccessModeProj", "path": proj_dir},
                )
                project_id = proj_body.get("id", "") if isinstance(proj_body, dict) else ""
                setup_ok = p_code in (200, 201) and bool(provider_id) and proj_code in (200, 201) and bool(project_id)
                logger.check(
                    "access_mode setup provider & project",
                    setup_ok,
                    f"p_code={p_code} proj_code={proj_code}",
                )
                if not setup_ok:
                    return

                # -----------------------------------------------------------------
                # 1. access_mode_crud_and_side_chat_inherit
                # -----------------------------------------------------------------
                c_def_code, c_def = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {
                        "provider_id": provider_id,
                        "model": "mock-fast-v1",
                        "reasoning": "off",
                        "project_id": project_id,
                    },
                )
                c_ro_code, c_ro = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {
                        "provider_id": provider_id,
                        "model": "mock-fast-v1",
                        "reasoning": "off",
                        "project_id": project_id,
                        "access_mode": "read_only",
                    },
                )
                ro_chat_id = c_ro.get("id", "") if isinstance(c_ro, dict) else ""
                g_ro_code, g_ro = http_json(base_url, "GET", f"/api/chats/{ro_chat_id}")
                g_ro_chat = g_ro.get("chat", {}) if isinstance(g_ro, dict) else {}

                sc_code, sc_body = http_json(
                    base_url, "POST", f"/api/chats/{ro_chat_id}/side-chats", {}
                )
                sc_mode = sc_body.get("access_mode") if isinstance(sc_body, dict) else None

                orig_updated_at = g_ro_chat.get("updated_at")
                time.sleep(0.05)
                p1_code, p1_body = http_json(
                    base_url,
                    "PATCH",
                    f"/api/chats/{ro_chat_id}",
                    {"access_mode": "all"},
                )
                time.sleep(0.05)
                p2_code, p2_body = http_json(
                    base_url,
                    "PATCH",
                    f"/api/chats/{ro_chat_id}",
                    {"access_mode": "read_only"},
                )
                logger.check(
                    "access_mode_crud_and_side_chat_inherit",
                    c_def_code in (200, 201)
                    and isinstance(c_def, dict)
                    and c_def.get("access_mode") == "all"
                    and c_ro_code in (200, 201)
                    and isinstance(c_ro, dict)
                    and c_ro.get("access_mode") == "read_only"
                    and g_ro_code == 200
                    and g_ro_chat.get("access_mode") == "read_only"
                    and sc_code in (200, 201)
                    and sc_mode == "read_only"
                    and p1_code == 200
                    and isinstance(p1_body, dict)
                    and p1_body.get("access_mode") == "all"
                    and p1_body.get("updated_at") == orig_updated_at
                    and p2_code == 200
                    and isinstance(p2_body, dict)
                    and p2_body.get("access_mode") == "read_only"
                    and p2_body.get("updated_at") == orig_updated_at,
                    f"def={c_def.get('access_mode') if isinstance(c_def, dict) else c_def} "
                    f"ro={g_ro_chat.get('access_mode')} sc={sc_mode} "
                    f"p1={p1_body.get('access_mode') if isinstance(p1_body, dict) else p1_code} "
                    f"p2={p2_body.get('access_mode') if isinstance(p2_body, dict) else p2_code} "
                    f"upd_same={p1_body.get('updated_at') == orig_updated_at and p2_body.get('updated_at') == orig_updated_at if isinstance(p1_body, dict) and isinstance(p2_body, dict) else False}",
                )

                # -----------------------------------------------------------------
                # 2. access_mode_read_only_tool_filtering_and_prompt
                # -----------------------------------------------------------------
                req_idx_filter = len(mock_state.snapshot_chats())
                filter_script = {"steps": [], "reply": "RO_TOOL_FILTER_CHECK_OK"}
                st_f, evs_f, err_f = http_sse(
                    base_url,
                    f"/api/chats/{ro_chat_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(filter_script)}"},
                    timeout=15.0,
                )
                stream_reqs = [
                    r
                    for r in mock_state.snapshot_chats()[req_idx_filter:]
                    if r.get("body", {}).get("stream") is True
                ]
                first_req_body = stream_reqs[0]["body"] if stream_reqs else {}
                tool_names = {
                    t["function"]["name"]
                    for t in (first_req_body.get("tools") or [])
                    if isinstance(t, dict) and isinstance(t.get("function"), dict)
                }
                expected_present = {
                    "Read_File",
                    "View_Media",
                    "Grep",
                    "Find_Files",
                    "List_Agents",
                    "Read_Agent_Chat",
                    "Ask_Choice",
                    "Compact",
                    "Powershell",
                    "Background_Terminal",
                    "Manage_Terminal",
                }
                expected_absent = {
                    "Write_File",
                    "Edit_File",
                    "Move_File",
                    "Delete_File",
                    "Delete_Terminal",
                    "Send_Agent_Message",
                    "Spawn_Subagent",
                    "Stop_Subagent",
                    "Delete_Subagent",
                    "Create_Chat",
                    "Schedule_Wakeup",
                    "Manage_Tasks",
                    "Manage_Mcp",
                }
                missing_allowed = sorted(expected_present - tool_names)
                leaked_forbidden = sorted(expected_absent & tool_names)
                sys_msgs = [
                    str(m.get("content", ""))
                    for m in (first_req_body.get("messages") or [])
                    if isinstance(m, dict) and m.get("role") == "system"
                ]
                sys_combined = "\n".join(sys_msgs)
                has_access_mode_block = "<access_mode>" in sys_combined and "READ ONLY" in sys_combined
                logger.check(
                    "access_mode_read_only_tool_filtering_and_prompt",
                    st_f == 200
                    and err_f is None
                    and len(stream_reqs) >= 1
                    and not missing_allowed
                    and not leaked_forbidden
                    and has_access_mode_block,
                    f"st={st_f} reqs={len(stream_reqs)} missing={missing_allowed} leaked={leaked_forbidden} has_prompt={has_access_mode_block}",
                )

                # -----------------------------------------------------------------
                # 3. access_mode_read_only_blocks_rogue_write_delete_comm_calls
                # -----------------------------------------------------------------
                rogue_new_file = os.path.join(proj_dir, "rogue_created.txt")
                rogue_script = {
                    "steps": [
                        [
                            {
                                "name": "Write_File",
                                "args": {"path": "rogue_created.txt", "content": "HACKED"},
                            },
                            {
                                "name": "Delete_File",
                                "args": {"path": "existing_keep.txt"},
                            },
                            {
                                "name": "Send_Agent_Message",
                                "args": {"to": "main", "message": "rogue ping"},
                            },
                            {
                                "name": "Spawn_Subagent",
                                "args": {"task": "rogue worker"},
                            },
                            {
                                "name": "Delete_Terminal",
                                "args": {"terminal_id": "term-deadbeef"},
                            },
                        ]
                    ],
                    "reply": "ROGUE_ATTEMPTS_DONE",
                }
                st_r, evs_r, err_r = http_sse(
                    base_url,
                    f"/api/chats/{ro_chat_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(rogue_script)}"},
                    timeout=15.0,
                )
                rogue_results = [
                    p for n, p in evs_r if n == "tool_call_result" and isinstance(p, dict)
                ]
                all_rogue_blocked = len(rogue_results) == 5 and all(
                    res.get("is_error") is True and "Read Only" in str(res.get("result", ""))
                    for res in rogue_results
                )
                keep_intact = (
                    os.path.isfile(keep_file)
                    and open(keep_file, "r", encoding="utf-8").read() == "ORIGINAL_KEEP_CONTENT_42"
                )
                new_not_created = not os.path.exists(rogue_new_file)
                logger.check(
                    "access_mode_read_only_blocks_rogue_write_delete_comm_calls",
                    st_r == 200
                    and err_r is None
                    and all_rogue_blocked
                    and keep_intact
                    and new_not_created,
                    f"st={st_r} count={len(rogue_results)} blocked={all_rogue_blocked} keep={keep_intact} new_absent={new_not_created} results={[(r.get('name'), r.get('is_error'), str(r.get('result', ''))[:60]) for r in rogue_results]}",
                )

                # -----------------------------------------------------------------
                # 4. access_mode_read_only_powershell_deny_and_approve_with_live_turn_recovery
                # -----------------------------------------------------------------
                _, chat_ps = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {
                        "provider_id": provider_id,
                        "model": "mock-fast-v1",
                        "reasoning": "off",
                        "project_id": project_id,
                        "access_mode": "read_only",
                    },
                )
                chat_ps_id = chat_ps["id"]
                denied_marker = os.path.join(proj_dir, "denied_marker.txt")
                ps_script = {
                    "steps": [
                        [
                            {
                                "name": "Powershell",
                                "args": {"command": "Set-Content -Path 'denied_marker.txt' -Value 'BAD'"},
                            }
                        ],
                        [
                            {
                                "name": "Powershell",
                                "args": {"command": "Write-Output 'APPROVED_OK_777'"},
                            }
                        ],
                    ],
                    "reply": "PS_DENY_AND_APPROVE_DONE",
                }
                ps_holder: dict = {}

                def run_ps_turn() -> None:
                    ps_holder["sse"] = http_sse(
                        base_url,
                        f"/api/chats/{chat_ps_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(ps_script)}"},
                        timeout=25.0,
                    )

                t_ps = threading.Thread(target=run_ps_turn, daemon=True)
                t_ps.start()

                req1_ev = events_sub.wait_for(
                    lambda n, p: n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_ps_id,
                    timeout=10.0,
                )
                req1_payload = req1_ev[1] if req1_ev and isinstance(req1_ev[1], dict) else {}
                call_id_1 = str(req1_payload.get("tool_call_id", ""))

                # Simulate F5 reload while pending approval is active
                lt_code, lt_detail = http_json(base_url, "GET", f"/api/chats/{chat_ps_id}")
                live_turn_obj = lt_detail.get("live_turn") if isinstance(lt_detail, dict) else None
                pending_list = (
                    live_turn_obj.get("pending_approvals", [])
                    if isinstance(live_turn_obj, dict)
                    else []
                )
                live_turn_has_pending = any(
                    isinstance(item, dict) and item.get("tool_call_id") == call_id_1
                    for item in pending_list
                )

                deny_code, deny_body = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_ps_id}/tool-approval",
                    {"tool_call_id": call_id_1, "decision": "deny"},
                )
                res1_ev = events_sub.wait_for(
                    lambda n, p: n == "tool_approval_resolved"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_ps_id
                    and p.get("tool_call_id") == call_id_1,
                    timeout=8.0,
                )
                res1_payload = res1_ev[1] if res1_ev and isinstance(res1_ev[1], dict) else {}

                req2_ev = events_sub.wait_for(
                    lambda n, p: n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_ps_id
                    and p.get("tool_call_id") != call_id_1,
                    timeout=10.0,
                )
                req2_payload = req2_ev[1] if req2_ev and isinstance(req2_ev[1], dict) else {}
                call_id_2 = str(req2_payload.get("tool_call_id", ""))

                app_code, app_body = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_ps_id}/tool-approval",
                    {"tool_call_id": call_id_2, "decision": "approve"},
                )
                res2_ev = events_sub.wait_for(
                    lambda n, p: n == "tool_approval_resolved"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_ps_id
                    and p.get("tool_call_id") == call_id_2,
                    timeout=8.0,
                )
                res2_payload = res2_ev[1] if res2_ev and isinstance(res2_ev[1], dict) else {}

                t_ps.join(timeout=20.0)
                st_ps, evs_ps, err_ps = ps_holder.get("sse", (0, [], "missing"))
                ps_tool_results = {
                    p.get("id"): p
                    for n, p in evs_ps
                    if n == "tool_call_result" and isinstance(p, dict)
                }
                tr1 = ps_tool_results.get(call_id_1, {})
                tr2 = ps_tool_results.get(call_id_2, {})
                logger.check(
                    "access_mode_read_only_powershell_deny_and_approve_with_live_turn_recovery",
                    bool(call_id_1)
                    and req1_payload.get("action") == "powershell"
                    and lt_code == 200
                    and live_turn_has_pending
                    and deny_code == 200
                    and isinstance(deny_body, dict)
                    and deny_body.get("decision") == "deny"
                    and res1_payload.get("decision") == "deny"
                    and bool(call_id_2)
                    and req2_payload.get("action") == "powershell"
                    and app_code == 200
                    and isinstance(app_body, dict)
                    and app_body.get("decision") == "approve"
                    and res2_payload.get("decision") == "approve"
                    and st_ps == 200
                    and err_ps is None
                    and tr1.get("is_error") is True
                    and "Command denied by user" in str(tr1.get("result", ""))
                    and not os.path.exists(denied_marker)
                    and tr2.get("is_error") is False
                    and "APPROVED_OK_777" in str(tr2.get("result", "")),
                    f"id1={call_id_1} lt={live_turn_has_pending} deny={deny_code}:{res1_payload} "
                    f"id2={call_id_2} app={app_code}:{res2_payload} st={st_ps} "
                    f"tr1={tr1.get('is_error')}:{str(tr1.get('result', ''))[:50]} "
                    f"marker_exists={os.path.exists(denied_marker)} "
                    f"tr2={tr2.get('is_error')}:{str(tr2.get('result', ''))[:50]}",
                )

                # -----------------------------------------------------------------
                # 5. access_mode_read_only_background_terminal_read_list_stdin_kill
                # -----------------------------------------------------------------
                _, chat_bg = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {
                        "provider_id": provider_id,
                        "model": "mock-fast-v1",
                        "reasoning": "off",
                        "project_id": project_id,
                        "access_mode": "read_only",
                    },
                )
                chat_bg_id = chat_bg["id"]

                def wait_ev_since(start_idx: int, predicate, timeout: float = 10.0):
                    deadline = time.perf_counter() + timeout
                    while time.perf_counter() < deadline:
                        snap = events_sub.snapshot()
                        for ev_name, ev_payload in snap[start_idx:]:
                            if predicate(ev_name, ev_payload):
                                return (ev_name, ev_payload)
                        time.sleep(0.03)
                    return None

                # Turn A: Background_Terminal (requires Approve)
                bg_cmd = (
                    "while ($true) { "
                    "$line = [Console]::In.ReadLine(); "
                    "if ($line -eq 'EXIT_NOW') { Write-Output 'GOT_EXIT_NOW'; break }; "
                    "if ($line) { Write-Output ('ECHO:' + $line) } "
                    "}"
                )
                bg_turn_a_script = {
                    "steps": [
                        [
                            {
                                "name": "Background_Terminal",
                                "args": {"command": bg_cmd, "wake_on_exit": False},
                            }
                        ]
                    ],
                    "reply": "BG_STARTED",
                }
                bg_a_holder: dict = {}

                def run_bg_a() -> None:
                    bg_a_holder["sse"] = http_sse(
                        base_url,
                        f"/api/chats/{chat_bg_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(bg_turn_a_script)}"},
                        timeout=25.0,
                    )

                ev_idx_a = len(events_sub.snapshot())
                t_bg_a = threading.Thread(target=run_bg_a, daemon=True)
                t_bg_a.start()
                bg_req_a = wait_ev_since(
                    ev_idx_a,
                    lambda n, p: n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id,
                    timeout=10.0,
                )
                bg_req_a_p = bg_req_a[1] if bg_req_a and isinstance(bg_req_a[1], dict) else {}
                bg_call_a = str(bg_req_a_p.get("tool_call_id", ""))
                bg_app_a_code, _ = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_bg_id}/tool-approval",
                    {"tool_call_id": bg_call_a, "decision": "approve"},
                )
                bg_res_a = wait_ev_since(
                    ev_idx_a,
                    lambda n, p: n == "tool_approval_resolved"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id
                    and p.get("tool_call_id") == bg_call_a,
                    timeout=8.0,
                )
                t_bg_a.join(timeout=20.0)
                st_bga, evs_bga, err_bga = bg_a_holder.get("sse", (0, [], "missing"))
                _, terms_a = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_bg_id}")
                term_id = (
                    terms_a[0].get("id", "")
                    if isinstance(terms_a, list) and len(terms_a) > 0 and isinstance(terms_a[0], dict)
                    else ""
                )

                # Turn B: Manage_Terminal list + read (NO approval required)
                ev_idx_b = len(events_sub.snapshot())
                bg_turn_b_script = {
                    "steps": [
                        [
                            {"name": "Manage_Terminal", "args": {"action": "list"}},
                            {
                                "name": "Manage_Terminal",
                                "args": {"action": "read", "terminal_id": term_id},
                            },
                        ]
                    ],
                    "reply": "BG_LIST_READ_DONE",
                }
                st_bgb, evs_bgb, err_bgb = http_sse(
                    base_url,
                    f"/api/chats/{chat_bg_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(bg_turn_b_script)}"},
                    timeout=15.0,
                )
                bgb_approvals = [
                    p
                    for n, p in events_sub.snapshot()[ev_idx_b:]
                    if n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id
                ]
                bgb_results = [
                    p for n, p in evs_bgb if n == "tool_call_result" and isinstance(p, dict)
                ]
                bgb_ok = (
                    st_bgb == 200
                    and err_bgb is None
                    and len(bgb_approvals) == 0
                    and len(bgb_results) == 2
                    and all(r.get("is_error") is False for r in bgb_results)
                )

                # Turn C: Manage_Terminal stdin (requires Approve, action == terminal_stdin)
                bg_turn_c_script = {
                    "steps": [
                        [
                            {
                                "name": "Manage_Terminal",
                                "args": {
                                    "action": "stdin",
                                    "terminal_id": term_id,
                                    "input": "PING_123",
                                },
                            }
                        ]
                    ],
                    "reply": "BG_STDIN_DONE",
                }
                bg_c_holder: dict = {}

                def run_bg_c() -> None:
                    bg_c_holder["sse"] = http_sse(
                        base_url,
                        f"/api/chats/{chat_bg_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(bg_turn_c_script)}"},
                        timeout=20.0,
                    )

                ev_idx_c = len(events_sub.snapshot())
                t_bg_c = threading.Thread(target=run_bg_c, daemon=True)
                t_bg_c.start()
                bg_req_c = wait_ev_since(
                    ev_idx_c,
                    lambda n, p: n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id,
                    timeout=10.0,
                )
                bg_req_c_p = bg_req_c[1] if bg_req_c and isinstance(bg_req_c[1], dict) else {}
                bg_call_c = str(bg_req_c_p.get("tool_call_id", ""))
                bg_app_c_code, _ = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_bg_id}/tool-approval",
                    {"tool_call_id": bg_call_c, "decision": "approve"},
                )
                wait_ev_since(
                    ev_idx_c,
                    lambda n, p: n == "tool_approval_resolved"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id
                    and p.get("tool_call_id") == bg_call_c,
                    timeout=8.0,
                )
                t_bg_c.join(timeout=15.0)
                st_bgc, evs_bgc, err_bgc = bg_c_holder.get("sse", (0, [], "missing"))
                bgc_res = next(
                    (p for n, p in evs_bgc if n == "tool_call_result" and isinstance(p, dict)),
                    {},
                )
                bgc_ok = (
                    st_bgc == 200
                    and err_bgc is None
                    and bg_app_c_code == 200
                    and bg_req_c_p.get("action") == "terminal_stdin"
                    and bg_req_c_p.get("input") == "PING_123"
                    and bgc_res.get("is_error") is False
                )

                # Turn D1: Manage_Terminal kill -> Deny (terminal remains running)
                bg_kill_script = {
                    "steps": [
                        [
                            {
                                "name": "Manage_Terminal",
                                "args": {"action": "kill", "terminal_id": term_id},
                            }
                        ]
                    ],
                    "reply": "BG_KILL_ATTEMPT",
                }
                bg_d1_holder: dict = {}

                def run_bg_d1() -> None:
                    bg_d1_holder["sse"] = http_sse(
                        base_url,
                        f"/api/chats/{chat_bg_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(bg_kill_script)}"},
                        timeout=20.0,
                    )

                ev_idx_d1 = len(events_sub.snapshot())
                t_bg_d1 = threading.Thread(target=run_bg_d1, daemon=True)
                t_bg_d1.start()
                bg_req_d1 = wait_ev_since(
                    ev_idx_d1,
                    lambda n, p: n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id,
                    timeout=10.0,
                )
                bg_req_d1_p = bg_req_d1[1] if bg_req_d1 and isinstance(bg_req_d1[1], dict) else {}
                bg_call_d1 = str(bg_req_d1_p.get("tool_call_id", ""))
                bg_deny_d1_code, _ = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_bg_id}/tool-approval",
                    {"tool_call_id": bg_call_d1, "decision": "deny"},
                )
                wait_ev_since(
                    ev_idx_d1,
                    lambda n, p: n == "tool_approval_resolved"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id
                    and p.get("tool_call_id") == bg_call_d1,
                    timeout=8.0,
                )
                t_bg_d1.join(timeout=15.0)
                st_bgd1, evs_bgd1, err_bgd1 = bg_d1_holder.get("sse", (0, [], "missing"))
                bgd1_res = next(
                    (p for n, p in evs_bgd1 if n == "tool_call_result" and isinstance(p, dict)),
                    {},
                )
                _, terms_after_deny = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_bg_id}")
                term_after_deny = (
                    next((t for t in terms_after_deny if isinstance(t, dict) and t.get("id") == term_id), {})
                    if isinstance(terms_after_deny, list)
                    else {}
                )
                still_running_after_deny = term_after_deny.get("status") == "running"

                # Turn D2: Manage_Terminal kill -> Approve (terminal stops)
                bg_d2_holder: dict = {}

                def run_bg_d2() -> None:
                    bg_d2_holder["sse"] = http_sse(
                        base_url,
                        f"/api/chats/{chat_bg_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(bg_kill_script)}"},
                        timeout=20.0,
                    )

                ev_idx_d2 = len(events_sub.snapshot())
                t_bg_d2 = threading.Thread(target=run_bg_d2, daemon=True)
                t_bg_d2.start()
                bg_req_d2 = wait_ev_since(
                    ev_idx_d2,
                    lambda n, p: n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id,
                    timeout=10.0,
                )
                bg_req_d2_p = bg_req_d2[1] if bg_req_d2 and isinstance(bg_req_d2[1], dict) else {}
                bg_call_d2 = str(bg_req_d2_p.get("tool_call_id", ""))
                bg_app_d2_code, _ = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_bg_id}/tool-approval",
                    {"tool_call_id": bg_call_d2, "decision": "approve"},
                )
                wait_ev_since(
                    ev_idx_d2,
                    lambda n, p: n == "tool_approval_resolved"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_bg_id
                    and p.get("tool_call_id") == bg_call_d2,
                    timeout=8.0,
                )
                t_bg_d2.join(timeout=15.0)
                st_bgd2, evs_bgd2, err_bgd2 = bg_d2_holder.get("sse", (0, [], "missing"))
                bgd2_res = next(
                    (p for n, p in evs_bgd2 if n == "tool_call_result" and isinstance(p, dict)),
                    {},
                )
                _, terms_after_kill = http_json(base_url, "GET", f"/api/terminals?chat_id={chat_bg_id}")
                term_after_kill = (
                    next((t for t in terms_after_kill if isinstance(t, dict) and t.get("id") == term_id), {})
                    if isinstance(terms_after_kill, list)
                    else {}
                )
                stopped_after_approve = term_after_kill.get("status") != "running"
                if term_id:
                    http_json(base_url, "DELETE", f"/api/terminals/{term_id}")

                logger.check(
                    "access_mode_read_only_background_terminal_read_list_stdin_kill",
                    st_bga == 200
                    and err_bga is None
                    and bg_req_a_p.get("action") == "background_terminal"
                    and bg_app_a_code == 200
                    and bg_res_a is not None
                    and bool(term_id)
                    and bgb_ok
                    and bgc_ok
                    and st_bgd1 == 200
                    and err_bgd1 is None
                    and bg_req_d1_p.get("action") == "terminal_kill"
                    and bg_deny_d1_code == 200
                    and bgd1_res.get("is_error") is True
                    and "Command denied by user" in str(bgd1_res.get("result", ""))
                    and still_running_after_deny
                    and st_bgd2 == 200
                    and err_bgd2 is None
                    and bg_req_d2_p.get("action") == "terminal_kill"
                    and bg_app_d2_code == 200
                    and bgd2_res.get("is_error") is False
                    and stopped_after_approve,
                    f"term={term_id} a_act={bg_req_a_p.get('action')} bgb={bgb_ok} bgc={bgc_ok} "
                    f"d1_running={still_running_after_deny} d2_status={term_after_kill.get('status')}",
                )

                # -----------------------------------------------------------------
                # 6. access_mode_read_only_stop_cancels_pending_approval
                # -----------------------------------------------------------------
                _, chat_stop = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {
                        "provider_id": provider_id,
                        "model": "mock-fast-v1",
                        "reasoning": "off",
                        "project_id": project_id,
                        "access_mode": "read_only",
                    },
                )
                chat_stop_id = chat_stop["id"]
                stopped_marker = os.path.join(proj_dir, "stopped_marker.txt")
                stop_script = {
                    "steps": [
                        [
                            {
                                "name": "Powershell",
                                "args": {"command": "Set-Content -Path 'stopped_marker.txt' -Value 'BAD'"},
                            }
                        ]
                    ],
                    "reply": "SHOULD_NOT_COMPLETE",
                }
                stop_holder: dict = {}

                def run_stop_turn() -> None:
                    stop_holder["sse"] = http_sse(
                        base_url,
                        f"/api/chats/{chat_stop_id}/send",
                        {"content": f"[CASE:RW_SCRIPT]{json.dumps(stop_script)}"},
                        timeout=15.0,
                    )

                t_stop = threading.Thread(target=run_stop_turn, daemon=True)
                t_stop.start()
                stop_req = events_sub.wait_for(
                    lambda n, p: n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_stop_id,
                    timeout=10.0,
                )
                stop_call_id = (
                    str(stop_req[1].get("tool_call_id", ""))
                    if stop_req and isinstance(stop_req[1], dict)
                    else ""
                )
                t_stop0 = time.monotonic()
                stop_code, stop_body = http_json(
                    base_url, "POST", f"/api/chats/{chat_stop_id}/stop"
                )
                stop_res = events_sub.wait_for(
                    lambda n, p: n == "tool_approval_resolved"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_stop_id
                    and p.get("tool_call_id") == stop_call_id,
                    timeout=5.0,
                )
                stop_res_p = stop_res[1] if stop_res and isinstance(stop_res[1], dict) else {}
                t_stop.join(timeout=5.0)
                stop_elapsed = time.monotonic() - t_stop0
                late_code, _ = http_json(
                    base_url,
                    "POST",
                    f"/api/chats/{chat_stop_id}/tool-approval",
                    {"tool_call_id": stop_call_id, "decision": "approve"},
                )
                logger.check(
                    "access_mode_read_only_stop_cancels_pending_approval",
                    bool(stop_call_id)
                    and stop_code == 200
                    and isinstance(stop_body, dict)
                    and stop_body.get("stopped") is True
                    and stop_res_p.get("decision") == "cancelled"
                    and not t_stop.is_alive()
                    and stop_elapsed < 3.0
                    and not os.path.exists(stopped_marker)
                    and late_code == 409,
                    f"call_id={stop_call_id} stop={stop_code} resolved={stop_res_p} "
                    f"elapsed={stop_elapsed:.2f}s marker={os.path.exists(stopped_marker)} late={late_code}",
                )

                # -----------------------------------------------------------------
                # 7. access_mode_all_runs_powershell_without_approval
                # -----------------------------------------------------------------
                _, chat_all = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {
                        "provider_id": provider_id,
                        "model": "mock-fast-v1",
                        "reasoning": "off",
                        "project_id": project_id,
                        "access_mode": "all",
                    },
                )
                chat_all_id = chat_all["id"]
                ev_idx_all = len(events_sub.snapshot())
                all_script = {
                    "steps": [
                        [
                            {
                                "name": "Powershell",
                                "args": {"command": "Write-Output 'ALL_MODE_NO_PROMPT_999'"},
                            }
                        ]
                    ],
                    "reply": "ALL_MODE_DONE",
                }
                st_all, evs_all, err_all = http_sse(
                    base_url,
                    f"/api/chats/{chat_all_id}/send",
                    {"content": f"[CASE:RW_SCRIPT]{json.dumps(all_script)}"},
                    timeout=20.0,
                )
                all_approvals = [
                    p
                    for n, p in events_sub.snapshot()[ev_idx_all:]
                    if n == "tool_approval_required"
                    and isinstance(p, dict)
                    and p.get("chat_id") == chat_all_id
                ]
                all_res = next(
                    (p for n, p in evs_all if n == "tool_call_result" and isinstance(p, dict)),
                    {},
                )
                logger.check(
                    "access_mode_all_runs_powershell_without_approval",
                    st_all == 200
                    and err_all is None
                    and len(all_approvals) == 0
                    and all_res.get("is_error") is False
                    and "ALL_MODE_NO_PROMPT_999" in str(all_res.get("result", "")),
                    f"st={st_all} approvals={len(all_approvals)} res={all_res}",
                )
            finally:
                if events_sub is not None:
                    events_sub.stop()
                try:
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=5)
                        except subprocess.TimeoutExpired:
                            proc.kill()
                            proc.wait(timeout=5)
                finally:
                    try:
                        out_file.close()
                    except OSError:
                        pass
    finally:
        mock_server.shutdown()
        mock_server.server_close()


def run_usage_guard_suite(exe_path: str, logger: SuiteLogger) -> None:
    logger.info("\n=== Usage Guard (1h/23h Limit, Night Curfew & Urgent Alert) Suite ===")
    mock_state = MockProviderState(SECRET_API_KEY)
    mock_port = pick_free_port()
    mock_server = ThreadingMockHTTPServer(("127.0.0.1", mock_port), MockOpenAIHandler, mock_state)
    mock_thread = threading.Thread(target=mock_server.serve_forever, daemon=True)
    mock_thread.start()
    mock_base_url = f"http://127.0.0.1:{mock_port}"

    def spawn_usage_backend(tmpdir: str, db_path: str, label: str, extra_env: dict[str, str]):
        port = pick_free_port()
        base_url = f"http://127.0.0.1:{port}"
        cmd = resolve_backend_command(exe_path, logger)
        env = os.environ.copy()
        env.pop("HARNESS_DISABLE_USAGE_GUARD", None)
        env.pop("HARNESS_ENABLE_USAGE_GUARD", None)
        env["HARNESS_HOST"] = "127.0.0.1"
        env["HARNESS_PORT"] = str(port)
        env["HARNESS_DB_PATH"] = db_path
        env["HARNESS_ATTACHMENTS_DIR"] = os.path.join(tmpdir, "attachments")
        env["HARNESS_LOG_PATH"] = os.path.join(tmpdir, f"AppLogs_{label}.txt")
        env["HARNESS_CONFIG_DIR"] = os.path.join(tmpdir, f"config_{label}")
        env["HARNESS_DISABLE_NOTIFICATIONS"] = "1"
        env["HARNESS_STT_PRELOAD"] = "0"
        env["HARNESS_TUNNEL_ENABLED"] = "false"
        env["NO_PROXY"] = "127.0.0.1,localhost,127.0.0.2,::1"
        env["no_proxy"] = "127.0.0.1,localhost,127.0.0.2,::1"
        env.update(extra_env)

        out_path = os.path.join(tmpdir, f"stdout_{label}.log")
        out_file = open(out_path, "w", encoding="utf-8")
        proc = subprocess.Popen(
            cmd,
            cwd=BACKEND_DIR,
            env=env,
            stdout=out_file,
            stderr=subprocess.STDOUT,
            text=True,
        )
        return base_url, proc, out_file

    def stop_usage_backend(proc: subprocess.Popen | None, out_file, sub: GlobalEventsSubscriber | None) -> None:
        if sub is not None:
            sub.stop()
        try:
            if proc is not None and proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
        finally:
            if out_file is not None:
                try:
                    out_file.close()
                except OSError:
                    pass

    try:
        with temp_dir_force(prefix="harness2000_usage_guard_") as tmpdir:
            # -----------------------------------------------------------------
            # Phase 0: Default disabled on fresh install + live toggle via Settings API
            # -----------------------------------------------------------------
            phase0_db = os.path.join(tmpdir, "phase0_default_off.db")
            p0_env = {
                "HARNESS_USAGE_MOCK_LOCAL_HOUR": "23",
                "HARNESS_USAGE_MOCK_WEEKEND": "0",
            }
            base_url, proc, out_file = spawn_usage_backend(tmpdir, phase0_db, "p0_off", p0_env)
            sub0: GlobalEventsSubscriber | None = None
            try:
                healthy0 = wait_for_health(base_url, proc, timeout=15.0)
                sub0 = GlobalEventsSubscriber(base_url)
                sub0_ok = sub0.start(timeout=5.0) if healthy0 else False
                set0_code, set0_body = http_json(base_url, "GET", "/api/system/settings")
                st0_code, st0_body = http_json(base_url, "GET", "/api/usage/status")
                browser_hdrs0 = {
                    "Origin": "http://127.0.0.1:5173",
                    "Sec-Fetch-Mode": "cors",
                }
                chats0_off_code, _ = http_json(
                    base_url, "GET", "/api/chats", extra_headers=browser_hdrs0
                )
                put_on_code, put_on_body = http_json(
                    base_url,
                    "PUT",
                    "/api/system/settings",
                    {"usage_guard_enabled": True},
                    extra_headers=browser_hdrs0,
                )
                sse_on = (
                    sub0.wait_for(
                        lambda name, payload: (
                            name == "usage_guard_updated"
                            and isinstance(payload, dict)
                            and isinstance(payload.get("status"), dict)
                            and payload["status"].get("enabled") is True
                            and payload["status"].get("mode") == "locked"
                        ),
                        timeout=3.0,
                    )
                    if sub0_ok
                    else None
                )
                chats0_locked_code, _ = http_json(
                    base_url, "GET", "/api/chats", extra_headers=browser_hdrs0
                )
                # While locked via browser, PUT /api/system/settings must also be blocked (423)
                put_locked_code, _ = http_json(
                    base_url,
                    "PUT",
                    "/api/system/settings",
                    {"usage_guard_enabled": False},
                    extra_headers=browser_hdrs0,
                )
                logger.check(
                    "usage_guard defaults to disabled on fresh install, enables live via Settings API, and blocks browser Settings edits while locked",
                    healthy0
                    and set0_code == 200
                    and isinstance(set0_body, dict)
                    and set0_body.get("usage_guard_enabled") is False
                    and st0_code == 200
                    and isinstance(st0_body, dict)
                    and st0_body.get("enabled") is False
                    and st0_body.get("mode") == "normal"
                    and chats0_off_code == 200
                    and put_on_code == 200
                    and isinstance(put_on_body, dict)
                    and put_on_body.get("usage_guard_enabled") is True
                    and sse_on is not None
                    and chats0_locked_code == 423
                    and put_locked_code == 423,
                    f"h0={healthy0} set0={set0_code}:{set0_body} st0={st0_code}:{st0_body} off_chats={chats0_off_code} put_on={put_on_code}:{put_on_body} sse_on={sse_on is not None} locked_chats={chats0_locked_code} put_locked={put_locked_code}",
                )
            finally:
                stop_usage_backend(proc, out_file, sub0)

            # -----------------------------------------------------------------
            # Phase 1: Daily active budget (single-rate across 2 tabs),
            # restart persistence, 423 enforcement, and rolling window reset
            # -----------------------------------------------------------------
            phase1_db = os.path.join(tmpdir, "phase1_usage.db")
            p1_env = {
                "HARNESS_ENABLE_USAGE_GUARD": "1",
                "HARNESS_USAGE_MOCK_LOCAL_HOUR": "14",
                "HARNESS_USAGE_LIMIT_SECS": "6",
                "HARNESS_USAGE_WINDOW_SECS": "24",
            }
            base_url, proc, out_file = spawn_usage_backend(tmpdir, phase1_db, "p1a", p1_env)
            sub: GlobalEventsSubscriber | None = None
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                logger.check("usage_guard phase1 backend healthy", healthy, f"url={base_url}")
                if not healthy:
                    return

                sub = GlobalEventsSubscriber(base_url)
                sub_ok = sub.start(timeout=5.0)
                init_usage_ev = sub.wait_for(
                    lambda name, payload: name == "usage_guard_updated" and isinstance(payload, dict),
                    timeout=3.0,
                ) if sub_ok else None
                st_code, st_init = http_json(base_url, "GET", "/api/usage/status")
                logger.check(
                    "usage_guard initial status is normal and emitted over SSE",
                    sub_ok
                    and init_usage_ev is not None
                    and st_code == 200
                    and isinstance(st_init, dict)
                    and st_init.get("enabled") is True
                    and st_init.get("mode") == "normal"
                    and st_init.get("daily_limit_secs") == 6
                    and st_init.get("remaining_secs") == 6,
                    f"sub={sub_ok} ev={init_usage_ev is not None} st={st_code}:{st_init}",
                )

                # Two tabs sending heartbeats concurrently must accrue 1x time, not 2x
                for _ in range(3):
                    http_json(base_url, "POST", "/api/usage/heartbeat", {"client_id": "pc-tab", "visible": True})
                    http_json(base_url, "POST", "/api/usage/heartbeat", {"client_id": "phone-tab", "visible": True})
                    time.sleep(1.0)
                _, st_mid = http_json(base_url, "GET", "/api/usage/status")
                used_mid = int(st_mid.get("used_secs", 0)) if isinstance(st_mid, dict) else 0
                logger.check(
                    "usage_guard accrues 1x active time across 2 simultaneous visible tabs",
                    isinstance(st_mid, dict) and 2 <= used_mid <= 4 and st_mid.get("mode") == "normal",
                    f"st_mid={st_mid}",
                )

                # Hide both tabs and restart -> used_secs must persist in SQLite
                http_json(base_url, "POST", "/api/usage/heartbeat", {"client_id": "pc-tab", "visible": False})
                http_json(base_url, "POST", "/api/usage/heartbeat", {"client_id": "phone-tab", "visible": False})
                stop_usage_backend(proc, out_file, sub)
                proc, out_file, sub = None, None, None

                base_url, proc, out_file = spawn_usage_backend(tmpdir, phase1_db, "p1b", p1_env)
                healthy2 = wait_for_health(base_url, proc, timeout=15.0)
                _, st_after_restart = http_json(base_url, "GET", "/api/usage/status")
                used_after = int(st_after_restart.get("used_secs", 0)) if isinstance(st_after_restart, dict) else 0
                logger.check(
                    "usage_guard persists active budget across backend restart",
                    healthy2 and used_after >= used_mid and st_after_restart.get("window_started_at") is not None,
                    f"healthy2={healthy2} used_mid={used_mid} used_after={used_after} st={st_after_restart}",
                )

                # Burn remaining budget until daily_limit lock triggers
                sub = GlobalEventsSubscriber(base_url)
                sub.start(timeout=5.0)
                lock_deadline = time.monotonic() + 8.0
                locked_status = None
                while time.monotonic() < lock_deadline:
                    _, hb = http_json(base_url, "POST", "/api/usage/heartbeat", {"client_id": "pc-tab", "visible": True})
                    if isinstance(hb, dict) and hb.get("mode") == "locked":
                        locked_status = hb
                        break
                    time.sleep(0.5)

                browser_hdrs = {
                    "Origin": "http://127.0.0.1:5173",
                    "Sec-Fetch-Mode": "cors",
                }
                locked_chats_code, locked_chats_body = http_json(
                    base_url, "GET", "/api/chats", extra_headers=browser_hdrs
                )
                locked_create_code, _ = http_json(
                    base_url, "POST", "/api/chats", {}, extra_headers=browser_hdrs
                )
                locked_sse = sub.wait_for(
                    lambda name, payload: (
                        name == "usage_guard_updated"
                        and isinstance(payload, dict)
                        and isinstance(payload.get("status"), dict)
                        and payload["status"].get("mode") == "locked"
                    ),
                    timeout=3.0,
                )
                logger.check(
                    "usage_guard locks API with 423 and broadcasts SSE on daily limit reached",
                    locked_status is not None
                    and locked_status.get("lock_reason") == "daily_limit"
                    and locked_chats_code == 423
                    and isinstance(locked_chats_body, dict)
                    and locked_chats_body.get("error") == "usage_locked"
                    and locked_create_code == 423
                    and locked_sse is not None,
                    f"locked={locked_status} chats={locked_chats_code}:{locked_chats_body} create={locked_create_code} sse={locked_sse is not None}",
                )

                # Wait for rolling 24h window (overridden to 24s) to auto-reset back to normal
                reset_deadline = time.monotonic() + 26.0
                reset_ok = False
                reset_status = None
                while time.monotonic() < reset_deadline:
                    rc, rb = http_json(base_url, "GET", "/api/usage/status")
                    if rc == 200 and isinstance(rb, dict) and rb.get("mode") == "normal" and rb.get("used_secs") == 0:
                        reset_ok = True
                        reset_status = rb
                        break
                    time.sleep(0.5)
                chats_after_reset, _ = http_json(
                    base_url, "GET", "/api/chats", extra_headers=browser_hdrs
                )
                logger.check(
                    "usage_guard auto-resets rolling window back to normal and unlocks API",
                    reset_ok and chats_after_reset == 200,
                    f"reset_ok={reset_ok} chats_code={chats_after_reset} status={reset_status}",
                )
            finally:
                stop_usage_backend(proc, out_file, sub)

            # -----------------------------------------------------------------
            # Phase 2: Background 24/7 agent wakeup during lock -> Notify_Owner_Urgent
            # -> SSE urgent_owner_alert -> one-time claim -> strict single-chat
            # isolation -> non-extending re-claim -> expiry re-lock -> 410 Gone
            # -> dismiss early + Night Curfew (23:00-06:00)
            # -----------------------------------------------------------------
            phase2_db = os.path.join(tmpdir, "phase2_usage.db")
            p2_env = {
                "HARNESS_ENABLE_USAGE_GUARD": "1",
                "HARNESS_USAGE_MOCK_LOCAL_HOUR": "14",
                "HARNESS_USAGE_LIMIT_SECS": "5",
                "HARNESS_USAGE_WINDOW_SECS": "3600",
                "HARNESS_USAGE_ALLOW_SHORT_URGENT": "1",
                "HARNESS_USAGE_DISABLE_COOLDOWN": "1",
            }
            base_url, proc, out_file = spawn_usage_backend(tmpdir, phase2_db, "p2_day", p2_env)
            sub = None
            chat_a = ""
            chat_b = ""
            try:
                healthy = wait_for_health(base_url, proc, timeout=15.0)
                if not healthy:
                    logger.check("usage_guard phase2 backend healthy", False, f"url={base_url}")
                    return

                # Setup provider + 2 chats before hitting the 5s limit
                _, p_body = http_json(
                    base_url,
                    "POST",
                    "/api/providers",
                    {"name": "UsageMock", "base_url": f"{mock_base_url}/", "api_key": SECRET_API_KEY},
                )
                provider_id = p_body.get("id", "") if isinstance(p_body, dict) else ""
                _, ca_body = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "off"},
                )
                _, cb_body = http_json(
                    base_url,
                    "POST",
                    "/api/chats",
                    {"provider_id": provider_id, "model": "mock-fast-v1", "reasoning": "off"},
                )
                chat_a = ca_body.get("id", "") if isinstance(ca_body, dict) else ""
                chat_b = cb_body.get("id", "") if isinstance(cb_body, dict) else ""
                logger.check(
                    "usage_guard phase2 setup provider and 2 chats",
                    bool(provider_id and chat_a and chat_b),
                    f"provider={provider_id} chat_a={chat_a} chat_b={chat_b}",
                )
                if not (provider_id and chat_a and chat_b):
                    return

                sub = GlobalEventsSubscriber(base_url)
                sub.start(timeout=5.0)

                # Schedule a background wakeup (4s) in chat_a, then burn daily budget into locked state
                http_sse(
                    base_url,
                    f"/api/chats/{chat_a}/send",
                    {"content": "[CASE:USAGE_SCHEDULE_URGENT_1] schedule urgent wakeup"},
                    timeout=10.0,
                )

                lock_t0 = time.monotonic()
                is_locked = False
                while time.monotonic() - lock_t0 < 8.0:
                    _, hb = http_json(base_url, "POST", "/api/usage/heartbeat", {"client_id": "burn-tab", "visible": True})
                    if isinstance(hb, dict) and hb.get("mode") == "locked":
                        is_locked = True
                        break
                    time.sleep(0.4)
                logger.check("usage_guard phase2 reached locked before background wakeup fires", is_locked)
                if not is_locked:
                    return

                # Background agent wakes up DURING lock and calls Notify_Owner_Urgent -> SSE arrives despite lock
                urgent_ev = sub.wait_for(
                    lambda name, payload: (
                        name == "urgent_owner_alert"
                        and isinstance(payload, dict)
                        and payload.get("chat_id") == chat_a
                    ),
                    timeout=10.0,
                )
                alert_id_1 = urgent_ev[1].get("alert_id", "") if urgent_ev else ""
                logger.check(
                    "background agent runs during lock, invokes Notify_Owner_Urgent and emits SSE alert",
                    urgent_ev is not None
                    and bool(alert_id_1)
                    and urgent_ev[1].get("reason") == "Urgent manual refund approval",
                    f"urgent_ev={urgent_ev}",
                )
                if not alert_id_1:
                    return

                # Verify urgent wav sound endpoint works even while locked
                snd_code, snd_headers, snd_bytes = http_bytes(
                    base_url, "/api/system/notifications/sound?kind=urgent"
                )
                logger.check(
                    "GET /api/system/notifications/sound?kind=urgent serves valid WAV while locked",
                    snd_code == 200
                    and snd_bytes[:4] == b"RIFF"
                    and snd_bytes[8:12] == b"WAVE"
                    and len(snd_bytes) > 1000,
                    f"code={snd_code} ctype={snd_headers.get('content-type')} bytes={len(snd_bytes)}",
                )

                # Claim urgent alert -> opens strictly chat_a in urgent mode
                claim_code, claim_body = http_json(base_url, "POST", f"/api/usage/urgent/{alert_id_1}/claim")
                claim_status = claim_body.get("status", {}) if isinstance(claim_body, dict) else {}
                urgent_sess_1 = claim_status.get("urgent_session") if isinstance(claim_status, dict) else None
                expires_1 = urgent_sess_1.get("expires_at") if isinstance(urgent_sess_1, dict) else None
                logger.check(
                    "claim urgent alert transitions server to urgent mode bound to chat_a",
                    claim_code == 200
                    and claim_status.get("mode") == "urgent"
                    and isinstance(urgent_sess_1, dict)
                    and urgent_sess_1.get("chat_id") == chat_a
                    and bool(expires_1),
                    f"claim={claim_code}:{claim_body}",
                )

                # Strict single-chat isolation (browser UI requests): chat_a allowed (GET + send), chat_b & lists blocked with 423
                browser_hdrs = {
                    "Origin": "http://127.0.0.1:5173",
                    "Sec-Fetch-Mode": "cors",
                }
                get_a_code, _ = http_json(
                    base_url, "GET", f"/api/chats/{chat_a}", extra_headers=browser_hdrs
                )
                get_b_code, get_b_body = http_json(
                    base_url, "GET", f"/api/chats/{chat_b}", extra_headers=browser_hdrs
                )
                list_chats_code, _ = http_json(
                    base_url, "GET", "/api/chats", extra_headers=browser_hdrs
                )
                create_chat_code, _ = http_json(
                    base_url, "POST", "/api/chats", {}, extra_headers=browser_hdrs
                )
                list_proj_code, _ = http_json(
                    base_url, "GET", "/api/projects", extra_headers=browser_hdrs
                )

                # Re-claiming same active alert must NOT extend expires_at
                time.sleep(1.1)
                reclaim_code, reclaim_body = http_json(base_url, "POST", f"/api/usage/urgent/{alert_id_1}/claim")
                reclaim_exp = (
                    reclaim_body.get("status", {}).get("urgent_session", {}).get("expires_at")
                    if isinstance(reclaim_body, dict)
                    else None
                )

                # Owner can send reply inside chat_a and even schedule a second urgent alert
                reply_code, reply_events, _ = http_sse(
                    base_url,
                    f"/api/chats/{chat_a}/send",
                    {"content": "[CASE:USAGE_URGENT_REPLY] approved refund"},
                    timeout=10.0,
                )
                reply_has_ack = reply_code == 200 and any(
                    ev_name == "content" and "OWNER_URGENT_REPLY_ACK" in str(ev_data)
                    for ev_name, ev_data in reply_events
                )
                logger.check(
                    "urgent mode allows chat_a GET+send, blocks chat_b/chats/projects (423), and never extends timer on re-claim",
                    get_a_code == 200
                    and reply_has_ack
                    and get_b_code == 423
                    and isinstance(get_b_body, dict)
                    and get_b_body.get("allowed_chat_id") == chat_a
                    and list_chats_code == 423
                    and create_chat_code == 423
                    and list_proj_code == 423
                    and reclaim_code == 200
                    and reclaim_exp == expires_1,
                    f"a={get_a_code} reply={reply_has_ack} b={get_b_code}:{get_b_body} list={list_chats_code} create={create_chat_code} proj={list_proj_code} reclaim={reclaim_code} exp1={expires_1} exp2={reclaim_exp}",
                )

                # Schedule second urgent wakeup right before first timer expires so we can test manual dismiss
                http_sse(
                    base_url,
                    f"/api/chats/{chat_a}/send",
                    {"content": "[CASE:USAGE_SCHEDULE_URGENT_2] schedule second urgent"},
                    timeout=10.0,
                )

                # Wait for first urgent session (~4s) to expire automatically -> back to locked + 410 Gone on old alert
                exp_deadline = time.monotonic() + 8.0
                relocked_ok = False
                while time.monotonic() < exp_deadline:
                    _, st_exp = http_json(base_url, "GET", "/api/usage/status")
                    if isinstance(st_exp, dict) and st_exp.get("mode") == "locked":
                        relocked_ok = True
                        break
                    time.sleep(0.35)
                chat_a_after_exp, _ = http_json(
                    base_url, "GET", f"/api/chats/{chat_a}", extra_headers=browser_hdrs
                )
                reuse_code, _ = http_json(base_url, "POST", f"/api/usage/urgent/{alert_id_1}/claim")
                logger.check(
                    "urgent session auto-locks on expiry and rejects reuse of old alert with 410 Gone",
                    relocked_ok and chat_a_after_exp == 423 and reuse_code == 410,
                    f"relocked={relocked_ok} chat_a_after={chat_a_after_exp} reuse={reuse_code}",
                )

                # Second urgent alert arrives during lock -> claim -> manual dismiss -> immediate re-lock + 410 Gone
                urgent_ev_2 = sub.wait_for(
                    lambda name, payload: (
                        name == "urgent_owner_alert"
                        and isinstance(payload, dict)
                        and payload.get("alert_id") != alert_id_1
                        and payload.get("chat_id") == chat_a
                    ),
                    timeout=8.0,
                )
                alert_id_2 = urgent_ev_2[1].get("alert_id", "") if urgent_ev_2 else ""
                c2_code, _ = http_json(base_url, "POST", f"/api/usage/urgent/{alert_id_2}/claim") if alert_id_2 else (0, {})
                dis_code, dis_body = http_json(base_url, "POST", "/api/usage/urgent/dismiss")
                reuse2_code, _ = http_json(base_url, "POST", f"/api/usage/urgent/{alert_id_2}/claim") if alert_id_2 else (0, {})
                logger.check(
                    "POST /api/usage/urgent/dismiss immediately re-locks and expires the alert (410 Gone)",
                    bool(alert_id_2)
                    and c2_code == 200
                    and dis_code == 200
                    and isinstance(dis_body, dict)
                    and dis_body.get("mode") == "locked"
                    and reuse2_code == 410,
                    f"alert2={alert_id_2} claim2={c2_code} dismiss={dis_code}:{dis_body} reuse2={reuse2_code}",
                )
            finally:
                stop_usage_backend(proc, out_file, sub)

            # -----------------------------------------------------------------
            # Phase 3: Night Curfew (23:00-06:00 local) + Weekday 1h / Weekend 2h
            # -----------------------------------------------------------------
            phase3_db = os.path.join(tmpdir, "phase3_night.db")
            p3_env = {
                "HARNESS_ENABLE_USAGE_GUARD": "1",
                "HARNESS_USAGE_MOCK_LOCAL_HOUR": "23",
                "HARNESS_USAGE_MOCK_WEEKEND": "0",
            }
            base_url, proc, out_file = spawn_usage_backend(tmpdir, phase3_db, "p3_night", p3_env)
            try:
                healthy_n = wait_for_health(base_url, proc, timeout=15.0)
                nst_code, nst_body = http_json(base_url, "GET", "/api/usage/status")
                nchats_code, nchats_body = http_json(
                    base_url,
                    "GET",
                    "/api/chats",
                    extra_headers={"Origin": "http://127.0.0.1:5173", "Sec-Fetch-Mode": "cors"},
                )
                logger.check(
                    "night curfew (23:00-06:00) immediately locks API with 423 even at 0 used_secs (weekday 1h / 23h window)",
                    healthy_n
                    and nst_code == 200
                    and isinstance(nst_body, dict)
                    and nst_body.get("mode") == "locked"
                    and nst_body.get("lock_reason") == "night_curfew"
                    and nst_body.get("night_lock_active") is True
                    and nst_body.get("daily_limit_secs") == 3600
                    and nst_body.get("window_duration_secs") == 82800
                    and nst_body.get("used_secs") == 0
                    and nst_body.get("remaining_secs") == 3600
                    and nst_body.get("unlocks_at") is not None
                    and nchats_code == 423
                    and isinstance(nchats_body, dict)
                    and nchats_body.get("error") == "usage_locked",
                    f"healthy={healthy_n} st={nst_code}:{nst_body} chats={nchats_code}:{nchats_body}",
                )
            finally:
                stop_usage_backend(proc, out_file, None)

            p3_we_env = {
                "HARNESS_ENABLE_USAGE_GUARD": "1",
                "HARNESS_USAGE_MOCK_LOCAL_HOUR": "14",
                "HARNESS_USAGE_MOCK_WEEKEND": "1",
            }
            base_url, proc, out_file = spawn_usage_backend(tmpdir, phase3_db, "p3_weekend", p3_we_env)
            try:
                healthy_we = wait_for_health(base_url, proc, timeout=15.0)
                wst_code, wst_body = http_json(base_url, "GET", "/api/usage/status")
                logger.check(
                    "weekend grants 2h (7200s) active budget in normal mode with 23h rolling window",
                    healthy_we
                    and wst_code == 200
                    and isinstance(wst_body, dict)
                    and wst_body.get("mode") == "normal"
                    and wst_body.get("daily_limit_secs") == 7200
                    and wst_body.get("window_duration_secs") == 82800
                    and wst_body.get("remaining_secs") == 7200,
                    f"healthy={healthy_we} st={wst_code}:{wst_body}",
                )
            finally:
                stop_usage_backend(proc, out_file, None)
    finally:
        mock_server.shutdown()
        mock_server.server_close()


def main() -> None:
    parser = argparse.ArgumentParser(description="Harness2000 HTTP/SSE stress test suite")
    parser.add_argument(
        "--live",
        action="store_true",
        help="Run a non-destructive smoke test against an already running backend",
    )
    parser.add_argument(
        "--restart-only",
        action="store_true",
        help="Run only the graceful restart & idle gating suite against an isolated backend",
    )
    parser.add_argument(
        "--access-only",
        action="store_true",
        help="Run only the access_mode (all / read_only) & terminal approval suite against an isolated backend",
    )
    parser.add_argument(
        "--usage-only",
        action="store_true",
        help="Run only the Usage Guard (1h/23h limit, night curfew & urgent owner alert) suite",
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
        elif args.restart_only:
            run_graceful_restart_suite(args.exe, logger)
        elif args.access_only:
            run_access_mode_suite(args.exe, logger)
        elif args.usage_only:
            run_usage_guard_suite(args.exe, logger)
        else:
            run_offline_suite(args.exe, args.port, logger)
            run_access_mode_suite(args.exe, logger)
            run_usage_guard_suite(args.exe, logger)
            run_remote_tunnel_suite(args.exe, logger)
            run_graceful_restart_suite(args.exe, logger)
    except Exception as exc:
        import traceback
        logger.info(traceback.format_exc())
        logger.check("unhandled suite exception", False, str(exc))

    _, failed = logger.flush_to_file()
    sys.exit(0 if failed == 0 else 1)


if __name__ == "__main__":
    main()
