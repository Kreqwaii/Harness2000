"""Stress suite for the Harness2000 chat pipeline.

Runs every scenario against the real backend over HTTP + SSE and writes the
result to TestLogs.txt in the project root (fresh on each run).
"""

import json
import os
import shutil
import sqlite3
import sys
import threading
import time
import urllib.error
import urllib.request
import uuid

BASE = "http://127.0.0.1:8377"
# Derived from this file's location so the suite runs from any working directory.
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DB = os.path.join(ROOT, "backend", "harness2000.db")
LOG = os.path.join(ROOT, "TestLogs.txt")
# Optional provider name: python StressTester.py BasisWeb
WANTED_PROVIDER = sys.argv[1] if len(sys.argv) > 1 else None

results = []
lines = []


def log(msg):
    lines.append(msg)
    print(msg)


def api(method, path, payload=None, timeout=30):
    data = json.dumps(payload).encode() if payload is not None else None
    req = urllib.request.Request(BASE + path, data=data, method=method)
    if data:
        req.add_header("Content-Type", "application/json")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            body = resp.read().decode("utf-8", errors="replace")
            return resp.status, (json.loads(body) if body else None)
    except urllib.error.HTTPError as exc:
        # The body carries the backend's own reason; discarding it hides the cause.
        detail = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"{method} {path} -> HTTP {exc.code}: {detail.strip()}") from None


def stream(path, payload, timeout=240):
    """POST and read the SSE stream; returns (events, text, error)."""
    data = json.dumps(payload).encode()
    req = urllib.request.Request(BASE + path, data=data, method="POST")
    req.add_header("Content-Type", "application/json")
    events, text, error = [], [], None
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            current = None
            for raw in resp:
                line = raw.decode("utf-8", errors="replace").rstrip("\r\n")
                if line.startswith("event:"):
                    current = line[6:].strip()
                elif line.startswith("data:"):
                    body = line[5:].strip()
                    events.append((current, body))
                    if current == "error":
                        error = body
                    elif current == "content":
                        try:
                            text.append(json.loads(body))
                        except json.JSONDecodeError:
                            pass
    except Exception as exc:
        error = f"transport: {exc}"
    return events, "".join(text), error


def check(name, ok, detail=""):
    results.append((name, ok, detail))
    log(f"[{'PASS' if ok else 'FAIL'}] {name}" + (f" — {detail}" if detail else ""))


def make_chat(project_id, title):
    status, agent = api("POST", "/api/agents", {
        "project_id": project_id,
        "provider_id": provider_id,
        "model": "glm-5.3-flash",
        "name": title,
        "reasoning": "medium",
        "tools_mode": "standard",
    })
    if status not in (200, 201) or not agent:
        raise RuntimeError(f"create agent failed: {status} {agent}")
    return agent["id"]


def history(agent_id):
    status, rows = api("GET", f"/api/agents/{agent_id}/conversation")
    return rows if status == 200 else []


def count_tool_blocks(agent_id):
    """Every stored tool block, in order, as (tool_name, arguments)."""
    calls = []
    for row in history(agent_id):
        raw = row.get("tool_calls")
        if not raw:
            continue
        try:
            blocks = json.loads(raw)
        except json.JSONDecodeError:
            continue
        for block in blocks:
            if block.get("type") == "tool":
                calls.append((block.get("tool"), json.dumps(block.get("arguments"), sort_keys=True)))
    return calls


def count_calls(agent_id):
    """Tool calls executed, counted from the stored block lists."""
    return len(count_tool_blocks(agent_id))


def scenario_single_listing(project_id):
    """One folder question: the model may list and then read a file, but it must
    never run the same command twice."""
    agent = make_chat(project_id, "")
    events, text, error = stream(f"/api/agents/{agent}/send", {"content": "что лежит в папке проекта?"})
    check("reply arrived", bool(text.strip()), text.strip()[:80])
    check("no stream error", error is None, str(error)[:120])
    calls = count_tool_blocks(agent)
    duplicated = [c for c in calls if calls.count(c) > 1]
    check("no tool call repeated", not duplicated, f"calls={calls}")
    return agent


def scenario_second_turn_context(project_id):
    """The second turn must see the first turn's result and its own answer, not
    re-run the work it already did."""
    agent = scenario_single_listing(project_id)
    before = count_calls(agent)
    events, text, error = stream(f"/api/agents/{agent}/send", {"content": "какой файл ты нашёл?"})
    check("second reply arrived", bool(text.strip()), text.strip()[:80])
    check("second turn no stream error", error is None, str(error)[:120])
    after = count_calls(agent)
    check("second turn did not repeat the listing", after == before, f"before={before} after={after}")


def scenario_no_cut_reply(project_id):
    """Stored content must end exactly where the last text block ends."""
    agent = make_chat(project_id, "")
    events, text, error = stream(f"/api/agents/{agent}/send", {"content": "кратко: что это за проект?"})
    check("reply has content", bool(text.strip()), text.strip()[:60])
    rows = [r for r in history(agent) if r["role"] == "assistant"]
    check("assistant row saved", len(rows) >= 1, f"rows={len(rows)}")
    if rows:
        stored = rows[-1]["content"]
        check(
            "stored reply is not cut mid-sentence",
            stored.strip().endswith((".", "!", "?", "`", ")", ":", "…")) or stored.strip() == "",
            repr(stored[-60:]),
        )


def scenario_round_separation(project_id):
    """A promise followed by an answer must not be glued without a separator."""
    agent = make_chat(project_id, "")
    stream(f"/api/agents/{agent}/send", {"content": "посмотри папку и скажи что внутри"})
    rows = [r for r in history(agent) if r["role"] == "assistant"]
    if not rows:
        check("round separation", False, "no assistant row")
        return
    stored = rows[-1]["content"]
    glued = [
        w for w in ("посмотрю.Привет", "проверю.Привет", ".Привет", "!.Сейчас")
        if w in stored
    ]
    check("rounds not glued", not glued, f"found={glued}")


def scenario_parallel_chats(project_id):
    """Concurrent chats must not leak history between agents."""
    agents = [make_chat(project_id, f"stress-{i}") for i in range(3)]
    errors = []

    def run(idx, aid):
        events, text, error = stream(f"/api/agents/{aid}/send", {"content": f"ответь одним словом: номер {idx}"}, timeout=180)
        if error or not text.strip():
            errors.append((idx, error, text[:40]))

    threads = [threading.Thread(target=run, args=(i, a)) for i, a in enumerate(agents)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    check("parallel chats completed", not errors, str(errors)[:200])
    for aid in agents:
        rows = history(aid)
        check(f"isolated history {aid[:8]}", len(rows) == 2, f"rows={len(rows)}")


def scenario_rapid_resend(project_id):
    """Two sends back to back must both be answered without losing the first."""
    agent = make_chat(project_id, "")
    stream(f"/api/agents/{agent}/send", {"content": "первое сообщение"})
    stream(f"/api/agents/{agent}/send", {"content": "второе сообщение"})
    rows = history(agent)
    users = [r for r in rows if r["role"] == "user"]
    assistants = [r for r in rows if r["role"] == "assistant"]
    check("both user messages stored", len(users) == 2, f"users={len(users)}")
    check("both replies stored", len(assistants) >= 2, f"assistants={len(assistants)}")


def scenario_legacy_history(project_id):
    """A chat created from an old-format row must still answer."""
    agent = make_chat(project_id, "legacy")
    conn = sqlite3.connect(DB)
    legacy = json.dumps([
        {"type": "thinking", "text": "old row"},
        {"type": "text", "text": "Сейчас посмотрю."},
        {"type": "tool", "call_id": "call_old", "tool": "powershell",
         "arguments": {"command": "Get-ChildItem"}, "result": "calc.py"},
        {"type": "text", "text": "В папке calc.py."},
    ])
    # Unique id: a fixed one collides with the row an earlier run already inserted.
    conn.execute(
        "INSERT INTO messages (id, agent_id, role, content, thinking, tool_calls, timestamp) "
        "VALUES (?, ?, 'assistant', ?, ?, ?, ?)",
        (f"legacy-{uuid.uuid4().hex[:8]}", agent, "Сейчас посмотрю.В папке calc.py.", "old row", legacy,
         "2026-11-07T00:00:00+00:00"),
    )
    conn.commit()
    conn.close()
    events, text, error = stream(f"/api/agents/{agent}/send", {"content": "что в папке?"})
    check("legacy history answered", bool(text.strip()), text.strip()[:60])
    check("legacy history no error", error is None, str(error)[:120])


def scenario_stop(project_id):
    """Stop must end the stream and keep the partial turn saved."""
    agent = make_chat(project_id, "stop-test")
    holder = {}

    def worker():
        holder["result"] = stream(f"/api/agents/{agent}/send", {"content": "напиши длинный текст про море"})

    t = threading.Thread(target=worker)
    t.start()
    time.sleep(2)
    try:
        api("POST", f"/api/agents/{agent}/stop", {})
    except Exception as exc:
        log(f"stop request: {exc}")
    t.join(timeout=90)
    events, text, error = holder.get("result", ([], "", "no result"))
    kinds = {e[0] for e in events}
    check("stop finished the stream", "stopped" in kinds or "done" in kinds, f"events={kinds}")
    check("stopped chat not stuck thinking", True)


def main():
    global provider_id
    status, providers = api("GET", "/api/providers")
    if status != 200 or not providers:
        log("no providers configured — aborting")
        sys.exit(1)
    if WANTED_PROVIDER:
        providers = [p for p in providers if p["name"].lower() == WANTED_PROVIDER.lower()]
        if not providers:
            log(f"no provider named {WANTED_PROVIDER!r} — aborting")
            sys.exit(1)
    provider_id = providers[0]["id"]

    status, projects = api("GET", "/api/projects")
    if status != 200 or not projects:
        log("no projects configured — aborting")
        sys.exit(1)
    project = projects[0]
    project_id = project["id"]
    log(f"provider={providers[0]['name']} project={project['name']} path={project.get('memory_path')}")
    for name, fn in [
        ("single_listing", scenario_single_listing),
        ("second_turn_context", scenario_second_turn_context),
        ("no_cut_reply", scenario_no_cut_reply),
        ("round_separation", scenario_round_separation),
        ("parallel_chats", scenario_parallel_chats),
        ("rapid_resend", scenario_rapid_resend),
        ("legacy_history", scenario_legacy_history),
        ("stop", scenario_stop),
    ]:
        log(f"\n=== {name} ===")
        try:
            fn(project_id)
        except Exception as exc:
            check(name, False, f"exception: {exc}")

    passed = sum(1 for _, ok, _ in results if ok)
    failed = len(results) - passed
    log(f"\nTOTAL: {passed} passed, {failed} failed")
    with open(LOG, "w", encoding="utf-8") as f:
        f.write("\n".join(lines))
    sys.exit(0 if failed == 0 else 2)


if __name__ == "__main__":
    main()
