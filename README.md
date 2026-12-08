# Harness2000

**Local-First AI Agent Orchestration & Systems Workbench**

Harness2000 is a local-first orchestration platform for running resilient, multi-agent AI workflows directly against local operating system runtimes, MCP servers, and project workspaces.

## Architecture Overview

Harness2000 is structured around three decoupled layers:

- **Backend (Rust / Axum / SQLite):** An asynchronous execution engine backed by SQLite in WAL mode, configured with a 32-connection read pool and a serialized async write guard to eliminate lock contention under concurrent agent workloads.
- **Frontend (React / TypeScript):** A single-page application driven by a custom `useSyncExternalStore` state layer, virtualized message rendering, and a Canvas-based force-directed graph for live subagent topology inspection.
- **Remote Tunnel (Cloudflare Workers):** A binary-framed, dual-priority WebSocket tunnel providing authenticated remote access and localhost reverse proxying without exposing local ports directly.

## Core Capabilities

| Capability | Technical Implementation |
| --- | --- |
| **Resilient Multi-Agent Loop & Swarm** | Concurrent `JoinSet` tool execution, `ToolLoopGuard` cycle protection, deadlock-free round-robin `SubagentSlotPermit` scheduling, `/btw` isolated side chats, and smart user steering. |
| **Dual-Layer Turn & Tool-Call Rewind** | Deterministic state rollback combining isolated per-project shadow-git tree captures with refcounted per-file binary backups. |
| **OS & MCP Runtime** | 25 built-in tools, warm PowerShell execution pool, Windows Job Objects (`KILL_ON_JOB_CLOSE`) for deterministic process cleanup, stdio/HTTP MCP client support, and multimodal media auto-compression. |
| **Remote Tunnel & Local UX** | Dual-priority WebSocket tunnel to Cloudflare Workers with PIN and HttpOnly HMAC authentication, localhost reverse proxy, native WASAPI + Whisper GPU speech-to-text, custom `useSyncExternalStore`, virtualized message list, and Canvas force-directed subagent graph. |
| **Verification & Stress Testing** | Rust unit and integration test suites covering WAL concurrency, rewind refcounting, SSE UTF-8 framing, and tunnel authentication, complemented by automated load verification via `StressTester.py`. |

## Tech Stack

- **Backend:** Rust, Axum, SQLite (WAL mode), WASAPI, Whisper GPU STT
- **Frontend:** React, TypeScript, HTML5 Canvas
- **Edge & Tunneling:** Cloudflare Workers, binary-framed WebSockets
- **Testing & Automation:** Cargo test suite, Python (`StressTester.py`)

## Project Layout

```text
Harness2000/
├── backend/    # Rust/Axum server, SQLite WAL persistence, agent loop, OS & MCP runtime, unit/integration tests
├── frontend/   # React/TypeScript SPA, state store, virtualized chat UI, Canvas subagent graph
├── cloud/      # Cloudflare Workers binary-framed WebSocket tunnel and auth edge layer
├── logging/    # Structured runtime logging utilities and diagnostics
└── testing/    # Automated load and concurrency harness (StressTester.py)
```

## Local Development

### Backend

Build the Rust backend and run the verification suite:

```bash
cd backend
cargo build
cargo test
```

### Frontend

Install dependencies and start the local development server:

```bash
cd frontend
npm install
npm run dev
```

### Stress Testing

Run the automated stress harness against a running local instance:

```bash
cd testing
python StressTester.py
```
