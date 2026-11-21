use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use base64::Engine as _;
use futures::StreamExt;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sqlx::SqlitePool;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot, watch, Mutex as AsyncMutex},
    task::JoinHandle,
};

use crate::{
    attachments::AttachmentStore,
    db::mcp::{
        get_mcp_server, list_mcp_servers, update_mcp_server, McpServerRecord, UpdateMcpServerInput,
    },
    error::AppError,
    models::MessageImageDto,
    tools::{
        images::ToolImageAttachment,
        job_object::{WindowsJobObject, CREATE_NO_WINDOW},
    },
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_TOOLS_LIST_PAGES: usize = 10;
const MAX_STDERR_BYTES: usize = 4096;
const MAX_OPENAI_TOOL_NAME_LEN: usize = 64;
const SUMMARY_MAX_CHARS: usize = 90;
const MAX_SCHEMA_DEPTH: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpToolDto {
    pub qualified_name: String,
    pub original_name: String,
    pub description: String,
    pub read_only_hint: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerDto {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub enabled: bool,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: String,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub status: String,
    pub error: Option<String>,
    pub tools: Vec<McpToolDto>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectionStatus {
    Connected,
    Connecting,
    Disabled,
    Error,
    Disconnected,
}

impl ConnectionStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Connecting => "connecting",
            Self::Disabled => "disabled",
            Self::Error => "error",
            Self::Disconnected => "disconnected",
        }
    }
}

#[derive(Debug, Clone)]
struct DiscoveredTool {
    original_name: String,
    description: String,
    input_schema: Value,
    read_only_hint: bool,
}

#[derive(Debug, Clone)]
struct CachedMcpTool {
    server_id: String,
    server_name: String,
    qualified_name: String,
    original_name: String,
    description: String,
    input_schema: Value,
    read_only_hint: bool,
}

struct ServerRuntime {
    status: ConnectionStatus,
    error: Option<String>,
    tools: Vec<CachedMcpTool>,
    session: Option<Arc<McpSession>>,
}

#[derive(Default)]
struct ManagerState {
    servers: HashMap<String, ServerRuntime>,
    tool_index: HashMap<String, CachedMcpTool>,
}

impl ManagerState {
    fn rebuild_tool_index(&mut self) {
        self.tool_index.clear();
        let mut server_ids: Vec<String> = self.servers.keys().cloned().collect();
        server_ids.sort();
        for server_id in server_ids {
            if let Some(runtime) = self.servers.get_mut(&server_id) {
                if runtime.status != ConnectionStatus::Connected {
                    continue;
                }
                for tool in &mut runtime.tools {
                    if self.tool_index.contains_key(&tool.qualified_name) {
                        tool.qualified_name = disambiguate_qualified_name(
                            &tool.qualified_name,
                            &tool.server_id,
                            &tool.original_name,
                        );
                    }
                    self.tool_index
                        .insert(tool.qualified_name.clone(), tool.clone());
                }
            }
        }
    }
}

struct McpManagerInner {
    db: SqlitePool,
    http: reqwest::Client,
    state: Mutex<ManagerState>,
    connect_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

#[derive(Clone)]
pub struct McpManager {
    inner: Arc<McpManagerInner>,
}

enum McpSession {
    Stdio(StdioSession),
    Http(HttpSession),
}

impl McpSession {
    fn is_alive(&self) -> bool {
        match self {
            Self::Stdio(s) => s.is_alive(),
            Self::Http(_) => true,
        }
    }

    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        match self {
            Self::Stdio(s) => s.request(method, params).await,
            Self::Http(s) => s.request(method, params).await,
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        match self {
            Self::Stdio(s) => s.notify(method, params).await,
            Self::Http(s) => s.notify(method, params).await,
        }
    }

    fn shutdown(&self) {
        if let Self::Stdio(s) = self {
            s.shutdown();
        }
    }
}

type PendingRpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Removes an in-flight JSON-RPC waiter from `pending` if the request future is cancelled or times out.
struct PendingRequestGuard {
    pending: PendingRpcMap,
    id: u64,
    armed: bool,
}

impl PendingRequestGuard {
    fn new(pending: PendingRpcMap, id: u64) -> Self {
        Self {
            pending,
            id,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRequestGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            guard.remove(&self.id);
        }
    }
}

#[cfg(windows)]
fn is_cmd_shell_name(cmd_str: &str) -> bool {
    let file_name = Path::new(cmd_str)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd_str);
    file_name.eq_ignore_ascii_case("cmd") || file_name.eq_ignore_ascii_case("cmd.exe")
}

#[cfg(windows)]
fn has_batch_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
}

#[cfg(windows)]
fn resolve_command_in_dir(dir: &Path, cmd_str: &str, pathext: &[String]) -> Option<PathBuf> {
    let base = dir.join(cmd_str);
    for ext in pathext {
        let candidate = PathBuf::from(format!("{}{}", base.display(), ext));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(windows)]
fn should_wrap_with_cmd(cmd_str: &str, cwd: &str) -> bool {
    let trimmed = cmd_str.trim();
    if trimmed.is_empty() || is_cmd_shell_name(trimmed) {
        return false;
    }

    let cmd_path = Path::new(trimmed);
    if has_batch_extension(cmd_path) {
        return true;
    }
    if cmd_path.extension().is_some() {
        return false;
    }

    let pathext_raw = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let pathext: Vec<String> = pathext_raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.starts_with('.') {
                s.to_string()
            } else {
                format!(".{s}")
            }
        })
        .collect();

    if trimmed.contains('\\') || trimmed.contains('/') {
        let base_dir = if cmd_path.is_absolute() || cwd.trim().is_empty() {
            PathBuf::new()
        } else {
            PathBuf::from(cwd.trim())
        };
        let target = base_dir.join(cmd_path);
        for ext in &pathext {
            let candidate = PathBuf::from(format!("{}{}", target.display(), ext));
            if candidate.is_file() {
                return has_batch_extension(&candidate);
            }
        }
        return false;
    }

    if !cwd.trim().is_empty() {
        if let Some(found) = resolve_command_in_dir(Path::new(cwd.trim()), trimmed, &pathext) {
            return has_batch_extension(&found);
        }
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if let Some(found) = resolve_command_in_dir(&dir, trimmed, &pathext) {
                return has_batch_extension(&found);
            }
        }
    }

    false
}

#[cfg(windows)]
fn quote_cmd_token(token: &str) -> String {
    let needs_quotes = token.is_empty()
        || token.chars().any(|c| {
            c.is_whitespace()
                || matches!(
                    c,
                    '"' | '&' | '|' | '<' | '>' | '^' | '(' | ')' | '%' | '!' | ';' | ',' | '='
                )
        });
    if !needs_quotes {
        return token.to_string();
    }
    let escaped = token.replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[cfg(windows)]
fn build_cmd_command_line(cmd_str: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_cmd_token(cmd_str));
    for arg in args {
        parts.push(quote_cmd_token(arg));
    }
    // `cmd.exe /s /c "<inner>"` always strips exactly one outer pair of quotes.
    format!("\"{}\"", parts.join(" "))
}

fn build_stdio_command(cmd_str: &str, args: &[String], cwd: &str) -> Command {
    #[cfg(windows)]
    {
        if should_wrap_with_cmd(cmd_str, cwd) {
            let mut cmd = Command::new("cmd.exe");
            cmd.arg("/d")
                .arg("/s")
                .arg("/c")
                .raw_arg(build_cmd_command_line(cmd_str, args));
            return cmd;
        }
    }
    let _ = cwd;
    let mut cmd = Command::new(cmd_str);
    cmd.args(args);
    cmd
}

struct StdioSession {
    next_id: AtomicU64,
    alive: Arc<AtomicBool>,
    writer_tx: mpsc::Sender<String>,
    pending: PendingRpcMap,
    stderr_tail: Arc<Mutex<String>>,
    job: Mutex<Option<WindowsJobObject>>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl StdioSession {
    fn spawn(record: &McpServerRecord) -> Result<Self, String> {
        let cmd_str = record.command.trim();
        if cmd_str.is_empty() {
            return Err("Missing command for stdio MCP server".to_string());
        }

        let mut cmd = build_stdio_command(cmd_str, &record.args, &record.cwd);
        cmd.envs(&record.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if !record.cwd.trim().is_empty() {
            cmd.current_dir(record.cwd.trim());
        }

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let job = WindowsJobObject::new()
            .map_err(|err| format!("Failed to create Windows job object: {err}"))?;

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("Failed to spawn MCP command '{cmd_str}': {err}"))?;

        #[cfg(windows)]
        if let Some(raw_handle) = child.raw_handle() {
            if let Err(err) = job.assign_process(raw_handle) {
                let _ = child.start_kill();
                return Err(format!("Failed to assign MCP process to job object: {err}"));
            }
        }

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to open stdin pipe for MCP process".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to open stdout pipe for MCP process".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Failed to open stderr pipe for MCP process".to_string())?;

        let alive = Arc::new(AtomicBool::new(true));
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail = Arc::new(Mutex::new(String::new()));
        let (writer_tx, mut writer_rx) = mpsc::channel::<String>(256);

        // Writer task owns stdin and child lifetime so dropping writer_tx closes stdin cleanly.
        let writer_alive = Arc::clone(&alive);
        let writer_handle = tokio::spawn(async move {
            let mut stdin = stdin;
            let mut _child = child;
            while let Some(msg) = writer_rx.recv().await {
                if stdin.write_all(msg.as_bytes()).await.is_err() {
                    writer_alive.store(false, Ordering::SeqCst);
                    break;
                }
                if stdin.flush().await.is_err() {
                    writer_alive.store(false, Ordering::SeqCst);
                    break;
                }
            }
            drop(stdin);
            let _ = _child.start_kill();
            let _ = _child.wait().await;
            writer_alive.store(false, Ordering::SeqCst);
        });

        // Stderr drain task retains the trailing 4 KB for error diagnostics.
        let stderr_buf = Arc::clone(&stderr_tail);
        let stderr_handle = tokio::spawn(async move {
            let mut stderr = stderr;
            let mut chunk = [0_u8; 2048];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&chunk[..n]);
                        let mut guard = stderr_buf.lock().unwrap_or_else(|p| p.into_inner());
                        guard.push_str(&text);
                        if guard.len() > MAX_STDERR_BYTES {
                            let mut cut = guard.len() - MAX_STDERR_BYTES;
                            while cut < guard.len() && !guard.is_char_boundary(cut) {
                                cut += 1;
                            }
                            guard.drain(..cut);
                        }
                    }
                }
            }
        });

        // Reader task dispatches responses, replies to pings, and fails pending calls on EOF.
        let reader_alive = Arc::clone(&alive);
        let reader_pending = Arc::clone(&pending);
        let reader_stderr = Arc::clone(&stderr_tail);
        let reader_writer_tx = writer_tx.clone();
        let reader_server_name = record.name.clone();
        let reader_handle = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            let exit_reason;

            loop {
                match read_stdio_json_message(&mut reader).await {
                    Ok(Some(raw)) => match serde_json::from_str::<Value>(&raw) {
                        Ok(Value::Array(items)) => {
                            for item in items {
                                handle_stdio_json_value(
                                    item,
                                    &reader_pending,
                                    &reader_writer_tx,
                                );
                            }
                        }
                        Ok(val) => {
                            handle_stdio_json_value(val, &reader_pending, &reader_writer_tx);
                        }
                        Err(err) => {
                            tracing::debug!(error = %err, line = %raw, "Ignoring non-JSON line from MCP stdio stdout");
                        }
                    },
                    Ok(None) => {
                        exit_reason = "MCP stdio process exited".to_string();
                        break;
                    }
                    Err(err) => {
                        exit_reason = format!("MCP stdio read failed: {err}");
                        break;
                    }
                }
            }

            let was_alive = reader_alive.swap(false, Ordering::SeqCst);
            let tail = reader_stderr
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .trim()
                .to_string();
            let full_err = if tail.is_empty() {
                exit_reason
            } else {
                format!("{exit_reason} (stderr: {tail})")
            };

            if was_alive {
                tracing::warn!(
                    server_name = %reader_server_name,
                    error = %full_err,
                    "MCP stdio session closed"
                );
            }

            let mut guard = reader_pending.lock().unwrap_or_else(|p| p.into_inner());
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(full_err.clone()));
            }
        });

        Ok(Self {
            next_id: AtomicU64::new(1),
            alive,
            writer_tx,
            pending,
            stderr_tail,
            job: Mutex::new(Some(job)),
            tasks: Mutex::new(vec![writer_handle, stderr_handle, reader_handle]),
        })
    }

    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn format_disconnect_error(&self, base: &str) -> String {
        let tail = self
            .stderr_tail
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .trim()
            .to_string();
        if tail.is_empty() {
            base.to_string()
        } else {
            format!("{base} (stderr: {tail})")
        }
    }

    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        if !self.is_alive() {
            return Err(self.format_disconnect_error("MCP stdio process is not running"));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }
        let mut line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        line.push('\n');

        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|p| p.into_inner());
            guard.insert(id, tx);
        }
        let mut pending_guard = PendingRequestGuard::new(Arc::clone(&self.pending), id);

        if self.writer_tx.send(line).await.is_err() {
            self.alive.store(false, Ordering::SeqCst);
            return Err(self.format_disconnect_error("Failed to write to MCP stdio stdin"));
        }

        match rx.await {
            Ok(res) => {
                pending_guard.disarm();
                res
            }
            Err(_) => {
                pending_guard.disarm();
                Err(self.format_disconnect_error("MCP stdio process closed before responding"))
            }
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        if !self.is_alive() {
            return Err(self.format_disconnect_error("MCP stdio process is not running"));
        }

        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }
        let mut line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        line.push('\n');

        self.writer_tx
            .send(line)
            .await
            .map_err(|_| self.format_disconnect_error("Failed to write notification to MCP stdio"))
    }

    fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Some(job) = self.job.lock().unwrap_or_else(|p| p.into_inner()).take() {
            job.terminate();
        }
        let mut tasks = self.tasks.lock().unwrap_or_else(|p| p.into_inner());
        for handle in tasks.drain(..) {
            handle.abort();
        }
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err("MCP session closed".to_string()));
        }
    }
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn read_stdio_json_message<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Support optional LSP-style Content-Length framing on stdout.
        if let Some((key, val)) = trimmed.split_once(':') {
            if key.trim().eq_ignore_ascii_case("content-length") {
                let len: usize = val.trim().parse().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("Invalid Content-Length header: {trimmed}"),
                    )
                })?;
                // Consume remaining headers up to blank line.
                loop {
                    line.clear();
                    let h = reader.read_line(&mut line).await?;
                    if h == 0 {
                        return Ok(None);
                    }
                    if line.trim().is_empty() {
                        break;
                    }
                }
                let mut buf = vec![0_u8; len];
                reader.read_exact(&mut buf).await?;
                return Ok(Some(String::from_utf8_lossy(&buf).into_owned()));
            }
        }

        return Ok(Some(trimmed.to_string()));
    }
}

fn handle_stdio_json_value(
    val: Value,
    pending: &PendingRpcMap,
    writer_tx: &mpsc::Sender<String>,
) {
    let Some(obj) = val.as_object() else {
        return;
    };

    // Server-initiated request (has both method and id).
    if let (Some(method), Some(req_id)) = (obj.get("method").and_then(Value::as_str), obj.get("id")) {
        let reply = if method == "ping" {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": {}
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32601,
                    "message": format!("Client does not support server request '{method}'")
                }
            })
        };
        if let Ok(mut s) = serde_json::to_string(&reply) {
            s.push('\n');
            let _ = writer_tx.try_send(s);
        }
        return;
    }

    // Response to one of our requests.
    if let Some(id) = obj.get("id").and_then(Value::as_u64) {
        let tx = {
            let mut guard = pending.lock().unwrap_or_else(|p| p.into_inner());
            guard.remove(&id)
        };
        if let Some(tx) = tx {
            let _ = tx.send(extract_jsonrpc_result(obj));
        }
    }
}

struct HttpSession {
    http: reqwest::Client,
    url: String,
    custom_headers: HeaderMap,
    session_id: Mutex<Option<String>>,
    next_id: AtomicU64,
}

impl HttpSession {
    fn new(http: reqwest::Client, record: &McpServerRecord) -> Result<Self, String> {
        let url = record.url.trim().to_string();
        if url.is_empty() {
            return Err("Missing URL for http MCP server".to_string());
        }
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(format!("Invalid MCP HTTP URL '{url}'"));
        }

        let mut custom_headers = HeaderMap::new();
        for (k, v) in &record.headers {
            let name = HeaderName::from_bytes(k.trim().as_bytes())
                .map_err(|e| format!("Invalid MCP header name '{k}': {e}"))?;
            let value = HeaderValue::from_str(v.trim())
                .map_err(|e| format!("Invalid MCP header value for '{k}': {e}"))?;
            custom_headers.insert(name, value);
        }

        Ok(Self {
            http,
            url,
            custom_headers,
            session_id: Mutex::new(None),
            next_id: AtomicU64::new(1),
        })
    }

    fn build_headers(&self) -> HeaderMap {
        let mut headers = self.custom_headers.clone();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if let Some(sid) = self
            .session_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_deref()
        {
            if let Ok(val) = HeaderValue::from_str(sid) {
                headers.insert(HeaderName::from_static("mcp-session-id"), val);
            }
        }
        headers
    }

    fn capture_session_id(&self, resp_headers: &HeaderMap) {
        if let Some(val) = resp_headers.get("mcp-session-id") {
            if let Ok(s) = val.to_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    let mut guard = self.session_id.lock().unwrap_or_else(|p| p.into_inner());
                    *guard = Some(trimmed.to_string());
                }
            }
        }
    }

    async fn request(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }

        let resp = self
            .http
            .post(&self.url)
            .headers(self.build_headers())
            .json(&payload)
            .send()
            .await
            .map_err(|err| format!("MCP HTTP request failed: {err}"))?;

        self.capture_session_id(resp.headers());

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let preview: String = body.chars().take(512).collect();
            return Err(format!("MCP HTTP {}: {}", status.as_u16(), preview));
        }

        if content_type.contains("text/event-stream") {
            return read_sse_jsonrpc_response(resp, id).await;
        }

        let body = resp
            .text()
            .await
            .map_err(|err| format!("Failed reading MCP HTTP response body: {err}"))?;
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err("MCP HTTP server returned an empty JSON-RPC response".to_string());
        }

        let parsed: Value = serde_json::from_str(trimmed)
            .map_err(|err| format!("Invalid JSON in MCP HTTP response: {err}"))?;
        match parsed {
            Value::Object(obj) => extract_jsonrpc_result(&obj),
            Value::Array(items) => {
                for item in items {
                    if let Some(obj) = item.as_object() {
                        if obj.get("id").and_then(Value::as_u64) == Some(id) {
                            return extract_jsonrpc_result(obj);
                        }
                    }
                }
                Err(format!(
                    "MCP HTTP batch response did not contain matching id {id}"
                ))
            }
            _ => Err("Unexpected JSON type in MCP HTTP response".to_string()),
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut payload = json!({
            "jsonrpc": "2.0",
            "method": method,
        });
        if let Some(p) = params {
            payload["params"] = p;
        }

        let resp = self
            .http
            .post(&self.url)
            .headers(self.build_headers())
            .json(&payload)
            .send()
            .await
            .map_err(|err| format!("MCP HTTP notification failed: {err}"))?;

        self.capture_session_id(resp.headers());

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            let preview: String = body.chars().take(512).collect();
            return Err(format!("MCP HTTP {}: {}", status.as_u16(), preview));
        }

        Ok(())
    }
}

async fn read_sse_jsonrpc_response(resp: reqwest::Response, expected_id: u64) -> Result<Value, String> {
    let mut stream = resp.bytes_stream();
    let mut raw_buf = String::new();
    let mut data_lines: Vec<String> = Vec::new();

    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|err| format!("MCP SSE stream error: {err}"))?;
        raw_buf.push_str(&String::from_utf8_lossy(chunk.as_ref()));

        while let Some(pos) = raw_buf.find('\n') {
            let mut line = raw_buf[..pos].to_string();
            raw_buf.drain(..=pos);
            if line.ends_with('\r') {
                line.pop();
            }

            if line.is_empty() {
                if let Some(res) = flush_sse_event(&mut data_lines, expected_id)? {
                    return Ok(res);
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                data_lines.push(rest.trim_start().to_string());
            }
        }
    }

    // Flush trailing line/event if stream closed without trailing blank line.
    let trailing = raw_buf.trim().to_string();
    if !trailing.is_empty() {
        if let Some(rest) = trailing.strip_prefix("data:") {
            data_lines.push(rest.trim_start().to_string());
        }
    }
    if let Some(res) = flush_sse_event(&mut data_lines, expected_id)? {
        return Ok(res);
    }

    Err(format!(
        "MCP SSE stream ended before response for request id {expected_id}"
    ))
}

fn flush_sse_event(
    data_lines: &mut Vec<String>,
    expected_id: u64,
) -> Result<Option<Value>, String> {
    if data_lines.is_empty() {
        return Ok(None);
    }
    let payload = data_lines.join("\n");
    data_lines.clear();
    let trimmed = payload.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }

    let val: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };

    match val {
        Value::Object(obj) => {
            if obj.get("id").and_then(Value::as_u64) == Some(expected_id)
                || (obj.get("method").is_none()
                    && (obj.contains_key("result") || obj.contains_key("error")))
            {
                return extract_jsonrpc_result(&obj).map(Some);
            }
        }
        Value::Array(items) => {
            for item in items {
                if let Some(obj) = item.as_object() {
                    if obj.get("id").and_then(Value::as_u64) == Some(expected_id) {
                        return extract_jsonrpc_result(obj).map(Some);
                    }
                }
            }
        }
        _ => {}
    }

    Ok(None)
}

fn extract_jsonrpc_result(obj: &Map<String, Value>) -> Result<Value, String> {
    if let Some(err) = obj.get("error").filter(|v| !v.is_null()) {
        let code = err.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown JSON-RPC error");
        return Err(format!("MCP JSON-RPC error ({code}): {msg}"));
    }
    Ok(obj.get("result").cloned().unwrap_or(Value::Null))
}

async fn connect_and_handshake(
    record: &McpServerRecord,
    http: &reqwest::Client,
) -> Result<(Arc<McpSession>, Vec<DiscoveredTool>), String> {
    let session = match record.transport.as_str() {
        "stdio" => Arc::new(McpSession::Stdio(StdioSession::spawn(record)?)),
        "http" | "https" | "sse" | "streamable-http" | "streamable_http" | "streamablehttp"
        | "http-stream" | "http_stream" => {
            Arc::new(McpSession::Http(HttpSession::new(http.clone(), record)?))
        }
        other => return Err(format!("Unsupported MCP transport '{other}'")),
    };

    let handshake = async {
        let _init = session
            .request(
                "initialize",
                Some(json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "Harness2000",
                        "version": "2.0.0"
                    }
                })),
            )
            .await?;

        session.notify("notifications/initialized", None).await?;

        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;

        for _ in 0..MAX_TOOLS_LIST_PAGES {
            let params = match cursor.as_deref() {
                Some(c) => Some(json!({ "cursor": c })),
                None => Some(json!({})),
            };
            let res = session.request("tools/list", params).await?;
            if let Some(arr) = res.get("tools").and_then(Value::as_array) {
                for item in arr {
                    let Some(name) = item.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let trimmed_name = name.trim();
                    if trimmed_name.is_empty() {
                        continue;
                    }
                    let description = item
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    let raw_schema = item.get("inputSchema").or_else(|| item.get("input_schema"));
                    let input_schema = normalize_input_schema(raw_schema);
                    let read_only_hint = item
                        .get("annotations")
                        .and_then(|a| a.get("readOnlyHint"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);

                    tools.push(DiscoveredTool {
                        original_name: trimmed_name.to_string(),
                        description,
                        input_schema,
                        read_only_hint,
                    });
                }
            }

            let next_cursor = res
                .get("nextCursor")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            match next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }

        Ok::<_, String>(tools)
    };

    match tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake).await {
        Ok(Ok(tools)) => Ok((session, tools)),
        Ok(Err(err)) => {
            session.shutdown();
            Err(err)
        }
        Err(_) => {
            session.shutdown();
            Err(format!(
                "MCP handshake timed out after {}s",
                HANDSHAKE_TIMEOUT.as_secs()
            ))
        }
    }
}

fn fnv1a_32(input: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for b in input.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

fn sanitize_name_segment(raw: &str, fallback: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn qualify_mcp_tool_name(server_name: &str, tool_name: &str) -> String {
    let srv = sanitize_name_segment(server_name, "server");
    let tool = sanitize_name_segment(tool_name, "tool");
    let candidate = format!("mcp__{srv}__{tool}");
    if candidate.len() <= MAX_OPENAI_TOOL_NAME_LEN {
        return candidate;
    }

    let hash = fnv1a_32(&format!("{server_name}\0{tool_name}"));
    // Keep 54 ASCII prefix bytes + "__" (2) + 8 hex chars = 64 bytes max.
    let prefix = &candidate[..54];
    format!("{prefix}__{hash:08x}")
}

fn disambiguate_qualified_name(base: &str, server_id: &str, original_name: &str) -> String {
    let hash = fnv1a_32(&format!("{server_id}\0{original_name}"));
    let max_prefix = MAX_OPENAI_TOOL_NAME_LEN - 10; // "__" + 8 hex chars
    let prefix_len = base.len().min(max_prefix);
    format!("{}__{hash:08x}", &base[..prefix_len])
}

fn collect_root_defs(root: &Map<String, Value>) -> HashMap<String, Value> {
    let mut defs = HashMap::new();
    for key in ["$defs", "definitions"] {
        if let Some(Value::Object(map)) = root.get(key) {
            for (name, val) in map {
                defs.insert(name.clone(), val.clone());
            }
        }
    }
    defs
}

fn extract_local_ref_key(ref_str: &str) -> Option<&str> {
    ref_str
        .trim()
        .strip_prefix("#/$defs/")
        .or_else(|| ref_str.trim().strip_prefix("#/definitions/"))
        .filter(|s| !s.is_empty())
}

fn normalize_schema_type(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) => {
            let lower = s.trim().to_ascii_lowercase();
            match lower.as_str() {
                "object" | "array" | "string" | "number" | "integer" | "boolean" => Some(lower),
                _ => None,
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    let lower = s.trim().to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "object" | "array" | "string" | "number" | "integer" | "boolean"
                    ) {
                        return Some(lower);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn is_null_only_branch(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    match obj.get("type") {
        Some(Value::String(s)) => s.trim().eq_ignore_ascii_case("null"),
        Some(Value::Array(arr)) => {
            !arr.is_empty()
                && arr
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| s.trim().eq_ignore_ascii_case("null")))
        }
        _ => false,
    }
}

fn sanitize_schema_node(
    node: &Value,
    defs: &HashMap<String, Value>,
    visited_refs: &mut HashSet<String>,
    depth: usize,
) -> Value {
    if depth >= MAX_SCHEMA_DEPTH {
        return json!({ "type": "object", "properties": {} });
    }

    let Some(obj) = node.as_object() else {
        return json!({ "type": "string" });
    };

    // Resolve local `#/$defs/...` or `#/definitions/...` references with cycle protection.
    if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
        if let Some(ref_key) = extract_local_ref_key(ref_str) {
            if let Some(target) = defs.get(ref_key) {
                if visited_refs.insert(ref_key.to_string()) {
                    let mut resolved =
                        sanitize_schema_node(target, defs, visited_refs, depth + 1);
                    visited_refs.remove(ref_key);
                    if let Some(Value::String(desc)) = obj.get("description") {
                        if let Some(rmap) = resolved.as_object_mut() {
                            if !desc.trim().is_empty() && !rmap.contains_key("description") {
                                rmap.insert(
                                    "description".to_string(),
                                    Value::String(desc.clone()),
                                );
                            }
                        }
                    }
                    return resolved;
                }
            }
        }
        // Fallback when ref is cyclic or unresolvable.
        let mut fallback = Map::new();
        fallback.insert("type".to_string(), Value::String("object".to_string()));
        fallback.insert("properties".to_string(), Value::Object(Map::new()));
        if let Some(Value::String(desc)) = obj.get("description") {
            if !desc.trim().is_empty() {
                fallback.insert("description".to_string(), Value::String(desc.clone()));
            }
        }
        return Value::Object(fallback);
    }

    // Flatten `allOf` by merging sanitized branches into one schema object.
    if let Some(Value::Array(branches)) = obj.get("allOf") {
        let mut merged = obj.clone();
        merged.remove("allOf");
        let mut merged_props = match merged.get("properties") {
            Some(Value::Object(p)) => p.clone(),
            _ => Map::new(),
        };
        let mut merged_req: Vec<String> = merged
            .get("required")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut req_seen: HashSet<String> = merged_req.iter().cloned().collect();

        for branch in branches {
            let clean_branch = sanitize_schema_node(branch, defs, visited_refs, depth + 1);
            if let Some(bmap) = clean_branch.as_object() {
                if !merged.contains_key("type") {
                    if let Some(t) = bmap.get("type") {
                        merged.insert("type".to_string(), t.clone());
                    }
                }
                if !merged.contains_key("description") {
                    if let Some(d) = bmap.get("description") {
                        merged.insert("description".to_string(), d.clone());
                    }
                }
                if let Some(Value::Object(bp)) = bmap.get("properties") {
                    for (k, v) in bp {
                        merged_props.insert(k.clone(), v.clone());
                    }
                }
                if let Some(Value::Array(br)) = bmap.get("required") {
                    for r in br.iter().filter_map(Value::as_str) {
                        if req_seen.insert(r.to_string()) {
                            merged_req.push(r.to_string());
                        }
                    }
                }
                for passthrough in [
                    "items",
                    "enum",
                    "minimum",
                    "maximum",
                    "minLength",
                    "maxLength",
                    "minItems",
                    "maxItems",
                    "pattern",
                ] {
                    if !merged.contains_key(passthrough) {
                        if let Some(v) = bmap.get(passthrough) {
                            merged.insert(passthrough.to_string(), v.clone());
                        }
                    }
                }
            }
        }
        if !merged_props.is_empty() {
            merged.insert("properties".to_string(), Value::Object(merged_props));
        }
        if !merged_req.is_empty() {
            merged.insert(
                "required".to_string(),
                Value::Array(merged_req.into_iter().map(Value::String).collect()),
            );
        }
        return sanitize_schema_node(&Value::Object(merged), defs, visited_refs, depth + 1);
    }

    // Resolve `anyOf` / `oneOf` by selecting the primary non-null branch.
    for composite_key in ["anyOf", "oneOf"] {
        if let Some(Value::Array(branches)) = obj.get(composite_key) {
            let chosen = branches
                .iter()
                .find(|b| !is_null_only_branch(b))
                .or_else(|| branches.first());
            if let Some(branch) = chosen {
                let mut resolved =
                    sanitize_schema_node(branch, defs, visited_refs, depth + 1);
                if let Some(Value::String(desc)) = obj.get("description") {
                    if let Some(rmap) = resolved.as_object_mut() {
                        if !desc.trim().is_empty() && !rmap.contains_key("description") {
                            rmap.insert("description".to_string(), Value::String(desc.clone()));
                        }
                    }
                }
                return resolved;
            }
        }
    }

    let mut out = Map::new();

    if let Some(Value::String(desc)) = obj.get("description") {
        if !desc.is_empty() {
            out.insert("description".to_string(), Value::String(desc.clone()));
        }
    }

    let mut resolved_type = normalize_schema_type(obj.get("type"));

    if let Some(Value::Array(enum_vals)) = obj.get("enum") {
        let filtered: Vec<Value> = enum_vals
            .iter()
            .filter(|v| !v.is_null())
            .cloned()
            .collect();
        if !filtered.is_empty() {
            if resolved_type.is_none() {
                resolved_type = match &filtered[0] {
                    Value::String(_) => Some("string".to_string()),
                    Value::Bool(_) => Some("boolean".to_string()),
                    Value::Number(n) if n.is_i64() || n.is_u64() => Some("integer".to_string()),
                    Value::Number(_) => Some("number".to_string()),
                    _ => None,
                };
            }
            out.insert("enum".to_string(), Value::Array(filtered));
        }
    } else if let Some(const_val) = obj.get("const") {
        if matches!(
            const_val,
            Value::String(_) | Value::Bool(_) | Value::Number(_)
        ) {
            if resolved_type.is_none() {
                resolved_type = match const_val {
                    Value::String(_) => Some("string".to_string()),
                    Value::Bool(_) => Some("boolean".to_string()),
                    Value::Number(n) if n.is_i64() || n.is_u64() => Some("integer".to_string()),
                    Value::Number(_) => Some("number".to_string()),
                    _ => None,
                };
            }
            out.insert("enum".to_string(), Value::Array(vec![const_val.clone()]));
        }
    }

    if let Some(Value::Object(props)) = obj.get("properties") {
        if resolved_type.is_none() {
            resolved_type = Some("object".to_string());
        }
        let mut clean_props = Map::new();
        for (prop_name, prop_schema) in props {
            clean_props.insert(
                prop_name.clone(),
                sanitize_schema_node(prop_schema, defs, visited_refs, depth + 1),
            );
        }
        out.insert("properties".to_string(), Value::Object(clean_props));
    }

    if let Some(items_val) = obj.get("items") {
        if resolved_type.is_none() {
            resolved_type = Some("array".to_string());
        }
        let clean_items = match items_val {
            Value::Object(_) => sanitize_schema_node(items_val, defs, visited_refs, depth + 1),
            Value::Array(arr) => arr
                .first()
                .map(|first| sanitize_schema_node(first, defs, visited_refs, depth + 1))
                .unwrap_or_else(|| json!({ "type": "string" })),
            _ => json!({ "type": "string" }),
        };
        out.insert("items".to_string(), clean_items);
    }

    for num_key in [
        "minimum",
        "maximum",
        "minLength",
        "maxLength",
        "minItems",
        "maxItems",
    ] {
        if let Some(Value::Number(n)) = obj.get(num_key) {
            out.insert(num_key.to_string(), Value::Number(n.clone()));
        }
    }
    if let Some(Value::String(pat)) = obj.get("pattern") {
        if !pat.is_empty() {
            out.insert("pattern".to_string(), Value::String(pat.clone()));
        }
    }

    let final_type = resolved_type.unwrap_or_else(|| "string".to_string());
    out.insert("type".to_string(), Value::String(final_type.clone()));

    if final_type == "object" {
        if !matches!(out.get("properties"), Some(Value::Object(_))) {
            out.insert("properties".to_string(), Value::Object(Map::new()));
        }
        if let Some(Value::Array(req_arr)) = obj.get("required") {
            let prop_keys: HashSet<String> = out
                .get("properties")
                .and_then(Value::as_object)
                .map(|p| p.keys().cloned().collect())
                .unwrap_or_default();
            let mut seen = HashSet::new();
            let filtered_req: Vec<Value> = req_arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|k| prop_keys.contains(*k) && seen.insert((*k).to_string()))
                .map(|k| Value::String(k.to_string()))
                .collect();
            if !filtered_req.is_empty() {
                out.insert("required".to_string(), Value::Array(filtered_req));
            }
        }
    } else if final_type == "array" && !matches!(out.get("items"), Some(Value::Object(_))) {
        out.insert("items".to_string(), json!({ "type": "string" }));
    }

    Value::Object(out)
}

pub fn normalize_input_schema(raw: Option<&Value>) -> Value {
    let Some(Value::Object(root)) = raw else {
        return json!({ "type": "object", "properties": {} });
    };

    let defs = collect_root_defs(root);
    let mut visited = HashSet::new();
    let mut sanitized = sanitize_schema_node(&Value::Object(root.clone()), &defs, &mut visited, 0);

    let Some(map) = sanitized.as_object_mut() else {
        return json!({ "type": "object", "properties": {} });
    };
    map.insert("type".to_string(), Value::String("object".to_string()));
    if !matches!(map.get("properties"), Some(Value::Object(_))) {
        map.insert("properties".to_string(), Value::Object(Map::new()));
    }
    if let Some(Value::Array(req)) = map.get("required") {
        let prop_keys: HashSet<String> = map
            .get("properties")
            .and_then(Value::as_object)
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default();
        let filtered: Vec<Value> = req
            .iter()
            .filter_map(Value::as_str)
            .filter(|k| prop_keys.contains(*k))
            .map(|k| Value::String(k.to_string()))
            .collect();
        if filtered.is_empty() {
            map.remove("required");
        } else {
            map.insert("required".to_string(), Value::Array(filtered));
        }
    }
    sanitized
}

pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with("mcp__")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            if max_chars >= 3 {
                let mut trimmed: String = text.chars().take(max_chars - 3).collect();
                trimmed.push_str("...");
                return trimmed;
            }
            return out;
        }
        out.push(ch);
    }
    out
}

fn format_tool_dto(t: &CachedMcpTool) -> McpToolDto {
    McpToolDto {
        qualified_name: t.qualified_name.clone(),
        original_name: t.original_name.clone(),
        description: t.description.clone(),
        read_only_hint: t.read_only_hint,
    }
}

fn build_server_dto(record: &McpServerRecord, runtime: Option<&ServerRuntime>) -> McpServerDto {
    let (status, error, tools) = if !record.enabled {
        (ConnectionStatus::Disabled.as_str(), None, Vec::new())
    } else if let Some(rt) = runtime {
        (
            rt.status.as_str(),
            rt.error.clone(),
            rt.tools.iter().map(format_tool_dto).collect(),
        )
    } else {
        (ConnectionStatus::Disconnected.as_str(), None, Vec::new())
    };

    McpServerDto {
        id: record.id.clone(),
        name: record.name.clone(),
        transport: record.transport.clone(),
        enabled: record.enabled,
        command: record.command.clone(),
        args: record.args.clone(),
        env: record.env.clone(),
        cwd: record.cwd.clone(),
        url: record.url.clone(),
        headers: record.headers.clone(),
        status: status.to_string(),
        error,
        tools,
        created_at: record.created_at.clone(),
        updated_at: record.updated_at.clone(),
    }
}

impl McpManager {
    pub fn new(db: SqlitePool, http: reqwest::Client) -> Self {
        Self {
            inner: Arc::new(McpManagerInner {
                db,
                http,
                state: Mutex::new(ManagerState::default()),
                connect_locks: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn server_lock(&self, server_id: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self
            .inner
            .connect_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard
            .entry(server_id.to_string())
            .or_insert_with(|| Arc::new(AsyncMutex::new(())))
            .clone()
    }

    pub fn spawn_startup_connect(&self) {
        let manager = self.clone();
        tokio::spawn(async move {
            match list_mcp_servers(&manager.inner.db).await {
                Ok(records) => {
                    for record in records {
                        if !record.enabled {
                            let _ = manager.refresh_server(&record).await;
                            continue;
                        }
                        let mgr = manager.clone();
                        tokio::spawn(async move {
                            if let Err(err) = mgr.refresh_server(&record).await {
                                tracing::warn!(
                                    server_id = %record.id,
                                    server_name = %record.name,
                                    error = %err,
                                    "Failed initial MCP server connection"
                                );
                            }
                        });
                    }
                }
                Err(err) => {
                    tracing::error!(error = %err, "Failed to load MCP servers on startup");
                }
            }
        });
    }

    pub async fn refresh_server(&self, record: &McpServerRecord) -> Result<(), String> {
        let lock = self.server_lock(&record.id);
        let _guard = lock.lock().await;

        let previous_session = {
            let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            let prev = state
                .servers
                .get_mut(&record.id)
                .and_then(|rt| rt.session.take());

            if !record.enabled {
                state.servers.insert(
                    record.id.clone(),
                    ServerRuntime {
                        status: ConnectionStatus::Disabled,
                        error: None,
                        tools: Vec::new(),
                        session: None,
                    },
                );
                state.rebuild_tool_index();
                drop(state);
                if let Some(s) = prev {
                    s.shutdown();
                }
                return Ok(());
            }

            state.servers.insert(
                record.id.clone(),
                ServerRuntime {
                    status: ConnectionStatus::Connecting,
                    error: None,
                    tools: Vec::new(),
                    session: None,
                },
            );
            state.rebuild_tool_index();
            prev
        };

        if let Some(prev) = previous_session {
            prev.shutdown();
        }

        match connect_and_handshake(record, &self.inner.http).await {
            Ok((session, discovered)) => {
                let mut seen_names: HashMap<String, usize> = HashMap::new();
                let mut cached_tools = Vec::with_capacity(discovered.len());
                for tool in discovered {
                    let mut qname = qualify_mcp_tool_name(&record.name, &tool.original_name);
                    if seen_names.contains_key(&qname) {
                        qname = disambiguate_qualified_name(
                            &qname,
                            &record.id,
                            &tool.original_name,
                        );
                    }
                    seen_names.insert(qname.clone(), 1);
                    cached_tools.push(CachedMcpTool {
                        server_id: record.id.clone(),
                        server_name: record.name.clone(),
                        qualified_name: qname,
                        original_name: tool.original_name,
                        description: tool.description,
                        input_schema: tool.input_schema,
                        read_only_hint: tool.read_only_hint,
                    });
                }

                let tool_count = cached_tools.len();
                let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
                state.servers.insert(
                    record.id.clone(),
                    ServerRuntime {
                        status: ConnectionStatus::Connected,
                        error: None,
                        tools: cached_tools,
                        session: Some(session),
                    },
                );
                state.rebuild_tool_index();
                drop(state);
                tracing::info!(
                    server_id = %record.id,
                    server_name = %record.name,
                    tool_count,
                    "MCP server connected"
                );
                Ok(())
            }
            Err(err) => {
                tracing::warn!(
                    server_id = %record.id,
                    server_name = %record.name,
                    error = %err,
                    "MCP server connection failed"
                );
                let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
                state.servers.insert(
                    record.id.clone(),
                    ServerRuntime {
                        status: ConnectionStatus::Error,
                        error: Some(err.clone()),
                        tools: Vec::new(),
                        session: None,
                    },
                );
                state.rebuild_tool_index();
                Err(err)
            }
        }
    }

    pub fn remove_server(&self, server_id: &str) {
        let removed_session = {
            let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            let prev = state.servers.remove(server_id).and_then(|rt| rt.session);
            state.rebuild_tool_index();
            prev
        };
        if let Some(session) = removed_session {
            session.shutdown();
        }
    }

    pub async fn list_server_dtos(&self) -> Result<Vec<McpServerDto>, AppError> {
        let records = list_mcp_servers(&self.inner.db).await?;
        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let dtos = records
            .iter()
            .map(|rec| build_server_dto(rec, state.servers.get(&rec.id)))
            .collect();
        Ok(dtos)
    }

    pub async fn get_server_dto(&self, server_id: &str) -> Result<McpServerDto, AppError> {
        let record = get_mcp_server(&self.inner.db, server_id).await?;
        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        Ok(build_server_dto(&record, state.servers.get(&record.id)))
    }

    pub async fn resolve_server_selectors(
        &self,
        selectors: &[String],
    ) -> Result<Vec<McpServerRecord>, String> {
        let all_records = list_mcp_servers(&self.inner.db)
            .await
            .map_err(|err| format!("Failed to load configured MCP servers: {err}"))?;

        if all_records.is_empty() {
            return Err("No MCP servers are configured in Settings".to_string());
        }

        let mut matched = Vec::new();
        let mut seen_ids = HashSet::new();

        for raw in selectors {
            let sel = raw.trim();
            if sel.is_empty() {
                continue;
            }
            if sel == "*" || sel.eq_ignore_ascii_case("all") {
                for rec in &all_records {
                    if rec.enabled && seen_ids.insert(rec.id.clone()) {
                        matched.push(rec.clone());
                    }
                }
                continue;
            }

            let found = all_records
                .iter()
                .find(|rec| server_matches_selector(&rec.id, &rec.name, sel));
            match found {
                Some(rec) => {
                    if seen_ids.insert(rec.id.clone()) {
                        matched.push(rec.clone());
                    }
                }
                None => {
                    let available: Vec<&str> =
                        all_records.iter().map(|r| r.name.as_str()).collect();
                    return Err(format!(
                        "Unknown MCP server '{sel}'. Configured servers: {}",
                        available.join(", ")
                    ));
                }
            }
        }

        Ok(matched)
    }

    pub async fn ensure_server_connected(&self, server_id: &str) -> Result<McpServerDto, String> {
        let mut record = get_mcp_server(&self.inner.db, server_id)
            .await
            .map_err(|err| err.to_string())?;

        if !record.enabled {
            record = update_mcp_server(
                &self.inner.db,
                &record.id,
                UpdateMcpServerInput {
                    enabled: Some(true),
                    ..Default::default()
                },
            )
            .await
            .map_err(|err| format!("Failed to enable MCP server '{}': {err}", record.name))?;
        }

        let needs_connect = {
            let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            match state.servers.get(&record.id) {
                Some(rt) => {
                    rt.status != ConnectionStatus::Connected
                        || rt.session.as_ref().is_none_or(|s| !s.is_alive())
                }
                None => true,
            }
        };

        if needs_connect {
            self.refresh_server(&record).await?;
        }

        self.get_server_dto(&record.id)
            .await
            .map_err(|err| err.to_string())
    }

    pub fn list_openai_tool_definitions(
        &self,
        read_only_chat: bool,
        allowed_tools: Option<&[String]>,
        denied_tools: Option<&[String]>,
        enabled_mcp_servers: &[String],
    ) -> Vec<Value> {
        if enabled_mcp_servers.is_empty() {
            return Vec::new();
        }

        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut tools: Vec<&CachedMcpTool> = state.tool_index.values().collect();
        tools.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));

        let mut defs = Vec::new();
        for tool in tools {
            if !server_enabled_for_chat(&tool.server_id, &tool.server_name, enabled_mcp_servers) {
                continue;
            }
            if denied_tools_blocks_mcp(tool, denied_tools) {
                continue;
            }
            if !allowed_tools_permits_mcp(tool, allowed_tools) {
                continue;
            }

            if read_only_chat && !tool.read_only_hint {
                let explicitly_whitelisted = allowed_tools.is_some_and(|list| {
                    list.iter()
                        .any(|entry| entry.trim().eq_ignore_ascii_case(&tool.qualified_name))
                });
                if !explicitly_whitelisted {
                    continue;
                }
            }

            let desc = if tool.description.is_empty() {
                format!("[MCP: {}] {}", tool.server_name, tool.original_name)
            } else {
                format!("[MCP: {}] {}", tool.server_name, tool.description)
            };

            defs.push(json!({
                "type": "function",
                "function": {
                    "name": tool.qualified_name,
                    "description": desc,
                    "parameters": tool.input_schema,
                }
            }));
        }

        defs
    }

    pub fn is_tool_permitted(
        &self,
        tool_name: &str,
        read_only_chat: bool,
        allowed_tools: Option<&[String]>,
        denied_tools: Option<&[String]>,
        enabled_mcp_servers: &[String],
    ) -> bool {
        if enabled_mcp_servers.is_empty() {
            return false;
        }

        let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(tool) = state.tool_index.get(tool_name) else {
            return false;
        };

        if !server_enabled_for_chat(&tool.server_id, &tool.server_name, enabled_mcp_servers) {
            return false;
        }

        if denied_tools_blocks_mcp(tool, denied_tools) {
            return false;
        }

        if !allowed_tools_permits_mcp(tool, allowed_tools) {
            return false;
        }

        if read_only_chat && !tool.read_only_hint {
            let explicitly_whitelisted = allowed_tools.is_some_and(|list| {
                list.iter()
                    .any(|entry| entry.trim().eq_ignore_ascii_case(&tool.qualified_name))
            });
            if !explicitly_whitelisted {
                return false;
            }
        }

        true
    }

    pub fn summarize_mcp_call(&self, tool_name: &str, args: &Value) -> String {
        let preview_arg = args.as_object().and_then(|map| {
            map.values().find_map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            })
        });

        let header = {
            let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(tool) = state.tool_index.get(tool_name) {
                format!("{}: {}", tool.server_name, tool.original_name)
            } else {
                tool_name.to_string()
            }
        };

        let full = match preview_arg {
            Some(arg) => format!("{header} ({arg})"),
            None => header,
        };
        truncate_chars(&full, SUMMARY_MAX_CHARS)
    }

    pub async fn execute_mcp_tool(
        &self,
        chat_id: &str,
        tool_name: &str,
        args: &Value,
        attachments: Option<&AttachmentStore>,
        mut cancel_rx: watch::Receiver<bool>,
    ) -> Result<(String, bool, Vec<ToolImageAttachment>), String> {
        if *cancel_rx.borrow() {
            return Err("[Stopped by user]".to_string());
        }

        let (server_id, original_name, maybe_session) = {
            let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
            let tool = state
                .tool_index
                .get(tool_name)
                .ok_or_else(|| format!("Unknown or disconnected MCP tool '{tool_name}'"))?;
            let session = state
                .servers
                .get(&tool.server_id)
                .and_then(|rt| rt.session.clone());
            (tool.server_id.clone(), tool.original_name.clone(), session)
        };

        let session = match maybe_session {
            Some(s) if s.is_alive() => s,
            _ => {
                let record = get_mcp_server(&self.inner.db, &server_id)
                    .await
                    .map_err(|err| err.to_string())?;
                if !record.enabled {
                    return Err(format!("MCP server '{}' is disabled", record.name));
                }
                if let Err(err) = self.refresh_server(&record).await {
                    tracing::warn!(
                        chat_id = %chat_id,
                        server_id = %server_id,
                        tool = %tool_name,
                        error = %err,
                        "MCP auto-reconnect failed before tool call"
                    );
                    return Err(err);
                }
                let state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
                state
                    .servers
                    .get(&server_id)
                    .and_then(|rt| rt.session.clone())
                    .ok_or_else(|| format!("MCP server '{}' is not connected", record.name))?
            }
        };

        let normalized_args = if args.is_null() {
            json!({})
        } else {
            args.clone()
        };

        let call_fut = session.request(
            "tools/call",
            Some(json!({
                "name": original_name,
                "arguments": normalized_args,
            })),
        );

        let cancel_fut = async {
            loop {
                if *cancel_rx.borrow() {
                    return;
                }
                if cancel_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };

        let result = tokio::select! {
            _ = cancel_fut => {
                tracing::info!(
                    chat_id = %chat_id,
                    server_id = %server_id,
                    tool = %tool_name,
                    "MCP tool call cancelled by user"
                );
                return Err("[Stopped by user]".to_string());
            }
            _ = tokio::time::sleep(TOOL_CALL_TIMEOUT) => {
                let msg = format!(
                    "MCP tool '{tool_name}' timed out after {}s",
                    TOOL_CALL_TIMEOUT.as_secs()
                );
                tracing::warn!(
                    chat_id = %chat_id,
                    server_id = %server_id,
                    tool = %tool_name,
                    timeout_secs = TOOL_CALL_TIMEOUT.as_secs(),
                    "MCP tool call timed out"
                );
                return Err(msg);
            }
            res = call_fut => match res {
                Ok(val) => val,
                Err(err) => {
                    tracing::warn!(
                        chat_id = %chat_id,
                        server_id = %server_id,
                        tool = %tool_name,
                        error = %err,
                        "MCP tool call failed"
                    );
                    return Err(err);
                }
            },
        };

        let parsed = parse_tool_call_result(chat_id, &original_name, result, attachments).await?;
        if parsed.1 {
            tracing::warn!(
                chat_id = %chat_id,
                server_id = %server_id,
                tool = %tool_name,
                "MCP tool call returned isError=true"
            );
        }
        Ok(parsed)
    }
}

fn server_matches_selector(server_id: &str, server_name: &str, selector: &str) -> bool {
    let sel = selector.trim();
    if sel.is_empty() {
        return false;
    }
    if sel.eq_ignore_ascii_case(server_id) || sel.eq_ignore_ascii_case(server_name) {
        return true;
    }
    if sel.len() >= 6
        && server_id.len() >= sel.len()
        && server_id[..sel.len()].eq_ignore_ascii_case(sel)
    {
        return true;
    }
    let sanitized_server = sanitize_name_segment(server_name, "server");
    let sanitized_sel = sanitize_name_segment(sel, "");
    !sanitized_sel.is_empty() && sanitized_server.eq_ignore_ascii_case(&sanitized_sel)
}

fn server_enabled_for_chat(server_id: &str, server_name: &str, enabled_servers: &[String]) -> bool {
    enabled_servers
        .iter()
        .any(|sel| sel == "*" || server_matches_selector(server_id, server_name, sel))
}

fn denied_tools_blocks_mcp(tool: &CachedMcpTool, denied_tools: Option<&[String]>) -> bool {
    let Some(list) = denied_tools else {
        return false;
    };
    let server_by_id = format!("mcp:{}", tool.server_id);
    let server_by_name = format!("mcp:{}", tool.server_name);
    list.iter().any(|entry| {
        let e = entry.trim();
        !e.is_empty()
            && (crate::tools::tool_pattern_matches(e, &tool.qualified_name)
                || e.eq_ignore_ascii_case(&server_by_id)
                || e.eq_ignore_ascii_case(&server_by_name))
    })
}

fn allowed_tools_permits_mcp(tool: &CachedMcpTool, allowed_tools: Option<&[String]>) -> bool {
    let Some(list) = allowed_tools else {
        return true;
    };
    let has_mcp_entry = list
        .iter()
        .any(|entry| crate::tools::is_mcp_filter_pattern(entry));
    if !has_mcp_entry {
        return true;
    }

    let server_by_id = format!("mcp:{}", tool.server_id);
    let server_by_name = format!("mcp:{}", tool.server_name);
    list.iter().any(|entry| {
        let e = entry.trim();
        !e.is_empty()
            && (crate::tools::tool_pattern_matches(e, &tool.qualified_name)
                || e.eq_ignore_ascii_case(&server_by_id)
                || e.eq_ignore_ascii_case(&server_by_name))
    })
}

async fn parse_tool_call_result(
    chat_id: &str,
    original_name: &str,
    result: Value,
    attachments: Option<&AttachmentStore>,
) -> Result<(String, bool, Vec<ToolImageAttachment>), String> {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut text_parts: Vec<String> = Vec::new();
    let mut image_attachments: Vec<ToolImageAttachment> = Vec::new();

    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for block in content {
            let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
            match block_type {
                "text" => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        text_parts.push(text.to_string());
                    }
                }
                "resource" => {
                    if let Some(resource) = block.get("resource") {
                        let uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
                        if let Some(text) = resource.get("text").and_then(Value::as_str) {
                            if uri.is_empty() {
                                text_parts.push(text.to_string());
                            } else {
                                text_parts.push(format!("[Resource: {uri}]\n{text}"));
                            }
                        } else if !uri.is_empty() {
                            text_parts.push(format!("[Resource: {uri}]"));
                        }
                    }
                }
                "image" => {
                    let raw_data = block
                        .get("data")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let mime_type = block
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png")
                        .trim()
                        .to_string();

                    if !raw_data.is_empty() {
                        let b64_slice = raw_data
                            .strip_prefix("data:")
                            .and_then(|s| s.split_once(";base64,"))
                            .map(|(_, data)| data)
                            .unwrap_or(raw_data);
                        let clean_b64: String =
                            b64_slice.chars().filter(|c| !c.is_whitespace()).collect();

                        match base64::engine::general_purpose::STANDARD.decode(&clean_b64) {
                            Ok(bytes) => {
                                let ext = mime_to_ext(&mime_type);
                                let img_idx = image_attachments.len();
                                let filename = if img_idx == 0 {
                                    format!("{original_name}.{ext}")
                                } else {
                                    format!("{original_name}_{}.{}", img_idx + 1, ext)
                                };
                                let prepared = AttachmentStore::create_disk_prepared_image(
                                    chat_id,
                                    &filename,
                                    &mime_type,
                                    ext,
                                    bytes,
                                )
                                .map_err(|err| err.to_string())?;

                                if let Some(store) = attachments {
                                    store
                                        .write_prepared_images(std::slice::from_ref(&prepared))
                                        .await
                                        .map_err(|err| err.to_string())?;
                                    store.register_pending_images(std::slice::from_ref(&prepared));
                                }

                                let dto = MessageImageDto {
                                    id: prepared.id.clone(),
                                    filename: prepared.filename.clone(),
                                    mime_type: prepared.mime_type.clone(),
                                    url: AttachmentStore::attachment_url(&prepared.id),
                                };
                                let source_path = attachments.and_then(|store| {
                                    store.resolve_disk_path(&prepared.storage_rel_path).ok()
                                });
                                let data_url = format!("data:{mime_type};base64,{clean_b64}");
                                image_attachments.push(ToolImageAttachment {
                                    prepared,
                                    dto,
                                    data_url,
                                    source_path,
                                });
                                text_parts.push(format!("[Image attached: {mime_type}]"));
                            }
                            Err(err) => {
                                text_parts.push(format!(
                                    "[Failed to decode MCP image ({mime_type}): {err}]"
                                ));
                            }
                        }
                    }
                }
                _ => {
                    if let Ok(serialized) = serde_json::to_string(block) {
                        text_parts.push(serialized);
                    }
                }
            }
        }
    }

    if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
        if let Ok(serialized) = serde_json::to_string(structured) {
            if !text_parts.iter().any(|part| part.trim() == serialized) {
                text_parts.push(serialized);
            }
        }
    }

    let output = if text_parts.is_empty() {
        if result.is_null() {
            "(no output)".to_string()
        } else {
            serde_json::to_string(&result).unwrap_or_else(|_| "(no output)".to_string())
        }
    } else {
        text_parts.join("\n")
    };

    Ok((output, is_error, image_attachments))
}

fn mime_to_ext(mime: &str) -> &'static str {
    match mime.to_ascii_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::{
            header::{CONTENT_TYPE as AXUM_CONTENT_TYPE, HeaderValue as AxumHeaderValue},
            HeaderMap as AxumHeaderMap, StatusCode,
        },
        response::{IntoResponse, Response},
        routing::post,
        Json, Router,
    };
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_db_pool() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS mcp_servers (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL UNIQUE,
                transport TEXT NOT NULL DEFAULT 'stdio',
                enabled INTEGER NOT NULL DEFAULT 1,
                command TEXT NOT NULL DEFAULT '',
                args_json TEXT NOT NULL DEFAULT '[]',
                env_json TEXT NOT NULL DEFAULT '{}',
                cwd TEXT NOT NULL DEFAULT '',
                url TEXT NOT NULL DEFAULT '',
                headers_json TEXT NOT NULL DEFAULT '{}',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )
        .execute(&pool)
        .await
        .expect("create table");

        pool
    }

    #[test]
    fn tool_name_sanitization_and_truncation_are_valid_and_unique() {
        let simple = qualify_mcp_tool_name("My Server!", "read/file:v2");
        assert_eq!(simple, "mcp__My_Server__read_file_v2");
        assert!(simple.len() <= 64);
        assert!(simple
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));

        let long_a = qualify_mcp_tool_name(
            "very_long_enterprise_mcp_server_name_alpha",
            "extremely_verbose_tool_endpoint_name_one",
        );
        let long_b = qualify_mcp_tool_name(
            "very_long_enterprise_mcp_server_name_alpha",
            "extremely_verbose_tool_endpoint_name_two",
        );
        assert_eq!(long_a.len(), 64);
        assert_eq!(long_b.len(), 64);
        assert_ne!(long_a, long_b);
        assert!(long_a
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
    }

    #[test]
    fn schema_normalization_sanitizes_strict_provider_incompatible_keywords() {
        let empty = normalize_input_schema(None);
        assert_eq!(empty, json!({ "type": "object", "properties": {} }));

        // Dangling required key without matching property is stripped so strict providers do not 400.
        let partial = json!({ "required": ["query"] });
        let normalized = normalize_input_schema(Some(&partial));
        assert_eq!(normalized, json!({ "type": "object", "properties": {} }));

        // Complex real-world schema with $schema, $defs/$ref, recursive cycle, anyOf nullables,
        // allOf merge, const -> enum, type array, additionalProperties, title/default, array without items.
        let complex = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$id": "https://example.com/tool.json",
            "title": "ComplexTool",
            "type": "object",
            "additionalProperties": false,
            "$defs": {
                "Point": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "x": { "type": "number", "default": 0 },
                        "y": { "type": ["number", "null"] }
                    },
                    "required": ["x", "ghost"]
                },
                "Node": {
                    "type": "object",
                    "properties": {
                        "child": { "$ref": "#/$defs/Node" }
                    }
                }
            },
            "properties": {
                "pos": { "$ref": "#/$defs/Point" },
                "mode": { "const": "fast" },
                "opt": {
                    "anyOf": [
                        { "type": "null" },
                        { "type": "string", "minLength": 1 }
                    ]
                },
                "merged": {
                    "allOf": [
                        { "type": "object", "properties": { "a": { "type": "string" } }, "required": ["a"] },
                        { "type": "object", "properties": { "b": { "type": "integer" } }, "required": ["b"] }
                    ]
                },
                "tags": { "type": "array" },
                "cycle": { "$ref": "#/$defs/Node" }
            },
            "required": ["pos", "missing_prop"]
        });

        let cleaned = normalize_input_schema(Some(&complex));
        let cleaned_str = serde_json::to_string(&cleaned).unwrap();
        for forbidden in ["$schema", "$id", "$defs", "$ref", "additionalProperties", "\"const\"", "\"anyOf\"", "\"allOf\"", "\"default\"", "\"title\""] {
            assert!(
                !cleaned_str.contains(forbidden),
                "sanitized schema still contains {forbidden}: {cleaned_str}"
            );
        }
        assert_eq!(cleaned["required"], json!(["pos"]));
        assert_eq!(cleaned["properties"]["pos"]["properties"]["x"]["type"], json!("number"));
        assert_eq!(cleaned["properties"]["pos"]["properties"]["y"]["type"], json!("number"));
        assert_eq!(cleaned["properties"]["pos"]["required"], json!(["x"]));
        assert_eq!(cleaned["properties"]["mode"], json!({ "type": "string", "enum": ["fast"] }));
        assert_eq!(cleaned["properties"]["opt"]["type"], json!("string"));
        assert_eq!(cleaned["properties"]["opt"]["minLength"], json!(1));
        assert_eq!(cleaned["properties"]["merged"]["properties"]["a"]["type"], json!("string"));
        assert_eq!(cleaned["properties"]["merged"]["properties"]["b"]["type"], json!("integer"));
        assert_eq!(cleaned["properties"]["merged"]["required"], json!(["a", "b"]));
        assert_eq!(cleaned["properties"]["tags"]["items"]["type"], json!("string"));
        // Cyclic $ref terminates gracefully without stack overflow.
        assert_eq!(cleaned["properties"]["cycle"]["type"], json!("object"));
    }

    #[tokio::test]
    async fn http_transport_handshake_sse_call_and_filtering() {
        #[derive(Clone, Default)]
        struct MockState {
            initialized_seen: Arc<AtomicBool>,
        }

        async fn mock_mcp(
            State(st): State<MockState>,
            headers: AxumHeaderMap,
            Json(body): Json<Value>,
        ) -> Response {
            let method = body.get("method").and_then(Value::as_str).unwrap_or("");
            let id = body.get("id").cloned();

            match method {
                "initialize" => {
                    let mut resp = Json(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2024-11-05",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-http", "version": "1.0" }
                        }
                    }))
                    .into_response();
                    resp.headers_mut().insert(
                        "mcp-session-id",
                        AxumHeaderValue::from_static("sess-123"),
                    );
                    resp
                }
                "notifications/initialized" => {
                    assert_eq!(
                        headers.get("mcp-session-id").and_then(|v| v.to_str().ok()),
                        Some("sess-123")
                    );
                    st.initialized_seen.store(true, Ordering::SeqCst);
                    StatusCode::ACCEPTED.into_response()
                }
                "tools/list" => {
                    let cursor = body
                        .get("params")
                        .and_then(|p| p.get("cursor"))
                        .and_then(Value::as_str);
                    if cursor.is_none() {
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "read_item",
                                    "description": "Reads an item",
                                    "annotations": { "readOnlyHint": true }
                                }],
                                "nextCursor": "page-2"
                            }
                        }))
                        .into_response()
                    } else {
                        Json(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "write_item",
                                    "description": "Mutates an item",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": { "text": { "type": "string" } }
                                    },
                                    "annotations": { "readOnlyHint": false }
                                }]
                            }
                        }))
                        .into_response()
                    }
                }
                "tools/call" => {
                    let tool_name = body
                        .pointer("/params/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let arg_val = body
                        .pointer("/params/arguments/text")
                        .and_then(Value::as_str)
                        .unwrap_or("none");
                    let sse_payload = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("called:{tool_name}:{arg_val}") }],
                            "isError": false
                        }
                    });
                    let body = format!("event: message\ndata: {sse_payload}\n\n");
                    (
                        StatusCode::OK,
                        [(AXUM_CONTENT_TYPE, "text/event-stream")],
                        body,
                    )
                        .into_response()
                }
                _ => StatusCode::BAD_REQUEST.into_response(),
            }
        }

        let mock_state = MockState::default();
        let app = Router::new()
            .route("/mcp", post(mock_mcp))
            .with_state(mock_state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let pool = test_db_pool().await;
        let record = crate::db::mcp::create_mcp_server(
            &pool,
            crate::db::mcp::CreateMcpServerInput {
                name: "docs".to_string(),
                transport: "http".to_string(),
                enabled: true,
                command: String::new(),
                args: Vec::new(),
                env: HashMap::new(),
                cwd: String::new(),
                url: format!("http://{addr}/mcp"),
                headers: HashMap::new(),
            },
        )
        .await
        .expect("create server");

        let manager = McpManager::new(pool.clone(), reqwest::Client::new());
        manager.refresh_server(&record).await.expect("refresh http");
        assert!(mock_state.initialized_seen.load(Ordering::SeqCst));

        // By default (empty enabled_mcp_servers) no tools are exposed.
        assert!(manager
            .list_openai_tool_definitions(false, None, None, &[])
            .is_empty());
        assert!(!manager.is_tool_permitted("mcp__docs__read_item", false, None, None, &[]));

        let enabled = vec![record.id.clone()];
        // Read-only chat filters out write_item unless explicitly whitelisted.
        let ro_defs = manager.list_openai_tool_definitions(true, None, None, &enabled);
        assert_eq!(ro_defs.len(), 1);
        assert_eq!(ro_defs[0]["function"]["name"], "mcp__docs__read_item");

        // Subagent with non-MCP allowed_tools + enabled server still receives its enabled MCP tools.
        let scoped_allowed = vec!["Read_File".to_string()];
        let scoped_defs =
            manager.list_openai_tool_definitions(false, Some(&scoped_allowed), None, &enabled);
        assert_eq!(scoped_defs.len(), 2);

        // Wildcard allow + explicit deny excludes only the denied MCP tool while keeping siblings.
        let wildcard_allowed = vec!["mcp__docs__*".to_string()];
        let explicit_denied = vec!["mcp__docs__write_item".to_string()];
        let filtered_defs = manager.list_openai_tool_definitions(
            false,
            Some(&wildcard_allowed),
            Some(&explicit_denied),
            &enabled,
        );
        assert_eq!(filtered_defs.len(), 1);
        assert_eq!(filtered_defs[0]["function"]["name"], "mcp__docs__read_item");
        assert!(manager.is_tool_permitted(
            "mcp__docs__read_item",
            false,
            Some(&wildcard_allowed),
            Some(&explicit_denied),
            &enabled,
        ));
        assert!(!manager.is_tool_permitted(
            "mcp__docs__write_item",
            false,
            Some(&wildcard_allowed),
            Some(&explicit_denied),
            &enabled,
        ));

        let all_defs = manager.list_openai_tool_definitions(false, None, None, &enabled);
        assert_eq!(all_defs.len(), 2);

        let (_tx, rx) = watch::channel(false);
        let (out, is_err, imgs) = manager
            .execute_mcp_tool(
                "chat-1",
                "mcp__docs__write_item",
                &json!({ "text": "hello" }),
                None,
                rx,
            )
            .await
            .expect("execute http tool");
        assert_eq!(out, "called:write_item:hello");
        assert!(!is_err);
        assert!(imgs.is_empty());

        // Transport alias 'streamable-http' and 'sse' normalize cleanly to 'http' and connect.
        let sse_record = crate::db::mcp::create_mcp_server(
            &pool,
            crate::db::mcp::CreateMcpServerInput {
                name: "docs_sse".to_string(),
                transport: "streamable-http".to_string(),
                enabled: true,
                command: String::new(),
                args: Vec::new(),
                env: HashMap::new(),
                cwd: String::new(),
                url: format!("http://{addr}/mcp"),
                headers: HashMap::new(),
            },
        )
        .await
        .expect("create alias server");
        assert_eq!(sse_record.transport, "http");
        manager
            .refresh_server(&sse_record)
            .await
            .expect("refresh streamable-http alias");

        server_task.abort();
    }

    #[tokio::test]
    async fn parse_tool_call_result_preserves_multiple_images_and_structured_content() {
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nimg1");
        let jpg_b64 = base64::engine::general_purpose::STANDARD.encode(b"\xff\xd8\xff\xe0img2");
        let raw = json!({
            "content": [
                { "type": "text", "text": "Captured 2 frames" },
                { "type": "image", "mimeType": "image/png", "data": png_b64 },
                { "type": "image", "mimeType": "image/jpeg", "data": jpg_b64 }
            ],
            "structuredContent": { "frameCount": 2, "ok": true },
            "isError": false
        });
        let (out, is_err, imgs) = parse_tool_call_result("chat-img", "capture", raw, None)
            .await
            .expect("parse multi-image result");
        assert!(!is_err);
        assert_eq!(imgs.len(), 2);
        assert_eq!(imgs[0].dto.filename, "capture.png");
        assert_eq!(imgs[1].dto.filename, "capture_2.jpg");
        assert!(out.contains("Captured 2 frames"));
        assert!(out.contains("\"frameCount\":2"));
    }

    #[test]
    fn pending_request_guard_removes_entry_on_drop_and_keeps_when_disarmed() {
        let map = Arc::new(Mutex::new(HashMap::new()));
        let (tx1, _rx1) = oneshot::channel();
        let (tx2, _rx2) = oneshot::channel();
        {
            let mut g = map.lock().unwrap();
            g.insert(1, tx1);
            g.insert(2, tx2);
        }
        {
            let _guard_drop = PendingRequestGuard::new(Arc::clone(&map), 1);
            let mut guard_disarm = PendingRequestGuard::new(Arc::clone(&map), 2);
            guard_disarm.disarm();
        }
        let g = map.lock().unwrap();
        assert!(!g.contains_key(&1));
        assert!(g.contains_key(&2));
    }

    #[cfg(windows)]
    #[test]
    fn windows_cmd_wrapper_detects_batch_scripts_and_quotes_spaces() {
        assert!(should_wrap_with_cmd(r"C:\My Tools\mcp.bat", ""));
        assert!(should_wrap_with_cmd(r"C:\My Tools\mcp.CMD", ""));
        assert!(!should_wrap_with_cmd("cmd.exe", ""));
        assert!(!should_wrap_with_cmd("powershell.exe", ""));

        let cmdline = build_cmd_command_line(
            r"C:\Program Files\Demo\run mcp.bat",
            &["--flag".to_string(), "hello world".to_string()],
        );
        assert!(cmdline.starts_with("\"\"C:\\Program Files\\Demo\\run mcp.bat\""));
        assert!(cmdline.contains("\"hello world\""));
        assert!(cmdline.ends_with('"'));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn stdio_transport_handshake_ping_and_tool_call() {
        let ps_script = r#"
$ErrorActionPreference = 'Stop'
while ($true) {
    $line = [Console]::In.ReadLine()
    if ($null -eq $line) { break }
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $req = $line | ConvertFrom-Json
    if ($req.method -eq 'initialize') {
        $resp = @{ jsonrpc = '2.0'; id = $req.id; result = @{ protocolVersion = '2024-11-05'; capabilities = @{}; serverInfo = @{ name = 'ps-mock'; version = '1.0' } } }
        [Console]::Out.WriteLine(($resp | ConvertTo-Json -Compress -Depth 8))
    } elseif ($req.method -eq 'tools/list') {
        $ping = @{ jsonrpc = '2.0'; id = 999; method = 'ping' }
        [Console]::Out.WriteLine(($ping | ConvertTo-Json -Compress))
        $resp = @{ jsonrpc = '2.0'; id = $req.id; result = @{ tools = @(@{ name = 'echo'; description = 'Echoes text'; inputSchema = @{ type = 'object'; properties = @{ msg = @{ type = 'string' } } }; annotations = @{ readOnlyHint = $true } }) } }
        [Console]::Out.WriteLine(($resp | ConvertTo-Json -Compress -Depth 8))
    } elseif ($req.method -eq 'tools/call') {
        $m = $req.params.arguments.msg
        $resp = @{ jsonrpc = '2.0'; id = $req.id; result = @{ content = @(@{ type = 'text'; text = "echo:$m" }); isError = $false } }
        [Console]::Out.WriteLine(($resp | ConvertTo-Json -Compress -Depth 8))
    }
}
"#;
        let pool = test_db_pool().await;
        let record = crate::db::mcp::create_mcp_server(
            &pool,
            crate::db::mcp::CreateMcpServerInput {
                name: "ps_echo".to_string(),
                transport: "stdio".to_string(),
                enabled: true,
                command: "powershell.exe".to_string(),
                args: vec![
                    "-NoProfile".to_string(),
                    "-NonInteractive".to_string(),
                    "-Command".to_string(),
                    ps_script.to_string(),
                ],
                env: HashMap::new(),
                cwd: String::new(),
                url: String::new(),
                headers: HashMap::new(),
            },
        )
        .await
        .expect("create stdio server");

        let manager = McpManager::new(pool.clone(), reqwest::Client::new());
        manager.refresh_server(&record).await.expect("refresh stdio");

        let (_tx, rx) = watch::channel(false);
        let (out, is_err, _) = manager
            .execute_mcp_tool(
                "chat-1",
                "mcp__ps_echo__echo",
                &json!({ "msg": "pingpong" }),
                None,
                rx,
            )
            .await
            .expect("execute stdio tool");
        assert_eq!(out, "echo:pingpong");
        assert!(!is_err);

        manager.remove_server(&record.id);
    }
}
