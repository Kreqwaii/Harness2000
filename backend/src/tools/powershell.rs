use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::tools::job_object::{
    build_powershell_command_expr, resolve_tool_path, spawn_detached_powershell,
    strip_verbatim_prefix, WindowsJobObject, CREATE_NO_WINDOW,
};

/// Conservatively returns `true` ONLY when a single-line PowerShell command is guaranteed read-only
/// (no redirection, no chaining, no script execution, no mutating cmdlets/subcommands).
/// Any unknown or compound command returns `false` so shadow-git snapshots are always captured safely.
pub fn is_definitely_readonly_shell_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return false;
    }

    // Disallow redirection, command chaining, subexpressions, backticks, or assignment.
    for forbidden in [">", ">>", "2>", "&>", ";", "&&", "||", "$(", "`", "="] {
        if trimmed.contains(forbidden) {
            return false;
        }
    }
    if trimmed.starts_with('&') || trimmed.contains(" & ") {
        return false;
    }

    let segments: Vec<&str> = trimmed.split('|').map(str::trim).collect();
    if segments.iter().any(|s| s.is_empty()) {
        return false;
    }

    if !is_readonly_primary_segment(segments[0]) {
        return false;
    }

    const READONLY_PIPE_FILTERS: &[&str] = &[
        "select-object",
        "select",
        "select-string",
        "sls",
        "where-object",
        "where",
        "sort-object",
        "sort",
        "format-table",
        "ft",
        "format-list",
        "fl",
        "measure-object",
        "measure",
        "out-string",
        "findstr",
        "head",
        "tail",
        "wc",
        "more",
    ];

    for seg in &segments[1..] {
        let Some(cmd) = seg.split_whitespace().next() else {
            return false;
        };
        if !READONLY_PIPE_FILTERS.contains(&cmd.to_ascii_lowercase().as_str()) {
            return false;
        }
    }

    true
}

fn is_readonly_primary_segment(seg: &str) -> bool {
    let tokens: Vec<&str> = seg.split_whitespace().collect();
    let Some(&first) = tokens.first() else {
        return false;
    };
    let cmd = first.to_ascii_lowercase();

    if cmd == "git" || cmd == "git.exe" {
        let mut idx = 1;
        while idx < tokens.len() {
            let tok = tokens[idx];
            if tok == "-C" || tok == "-c" || tok == "--git-dir" || tok == "--work-tree" {
                idx += 2;
                continue;
            }
            if tok.starts_with('-') {
                idx += 1;
                continue;
            }
            let sub = tok.to_ascii_lowercase();
            return matches!(
                sub.as_str(),
                "status"
                    | "diff"
                    | "log"
                    | "show"
                    | "rev-parse"
                    | "ls-files"
                    | "describe"
                    | "shortlog"
                    | "blame"
                    | "cat-file"
                    | "rev-list"
            ) || (sub == "branch"
                && tokens[idx + 1..].iter().all(|a| {
                    matches!(
                        *a,
                        "-a" | "--all" | "-r" | "--remotes" | "-v" | "-vv" | "--list" | "--show-current"
                    )
                }));
        }
        return false;
    }

    matches!(
        cmd.as_str(),
        "get-content"
            | "gc"
            | "cat"
            | "type"
            | "get-childitem"
            | "gci"
            | "ls"
            | "dir"
            | "get-item"
            | "gi"
            | "get-itemproperty"
            | "get-filehash"
            | "get-location"
            | "pwd"
            | "get-date"
            | "get-process"
            | "ps"
            | "get-service"
            | "select-string"
            | "sls"
            | "test-path"
            | "resolve-path"
            | "whoami"
            | "hostname"
            | "where"
            | "where.exe"
            | "which"
            | "rg"
            | "fd"
            | "echo"
            | "write-output"
    )
}

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 300_000;
const HEAD_CAP: usize = 128 * 1024;
const TAIL_CAP: usize = 128 * 1024;
const PIPE_READ_CHUNK_SIZE: usize = 8_192;
const READER_DRAIN_TIMEOUT_MS: u64 = 500;
const DETACHED_POLL_TOTAL_MS: u64 = 1_500;
const DETACHED_POLL_STEP_MS: u64 = 25;
const WARM_POOL_TARGET_SIZE: usize = 6;
const WARM_READY_MARKER: &str = "__H2K_READY__";
const WARM_BOOT_TIMEOUT_MS: u64 = 10_000;

const WARM_BOOTSTRAP_SCRIPT: &str = "$ProgressPreference = 'SilentlyContinue'; \
$utf8 = [System.Text.UTF8Encoding]::new($false); \
[Console]::InputEncoding = $utf8; \
[Console]::OutputEncoding = $utf8; \
$OutputEncoding = $utf8; \
$env:PYTHONIOENCODING = 'utf-8'; \
$env:PYTHONUTF8 = '1'; \
$null = [System.Convert]::FromBase64String('MQ=='); \
& ([ScriptBlock]::Create('Set-Location -LiteralPath $PWD.Path')); \
[Console]::Out.WriteLine('__H2K_READY__'); \
[Console]::Out.Flush(); \
$__h2k = [Console]::In.ReadLine(); \
if ([string]::IsNullOrEmpty($__h2k)) { exit 0 }; \
$__sep = $__h2k.IndexOf('|'); \
$__cwd = $utf8.GetString([System.Convert]::FromBase64String($__h2k.Substring(0, $__sep))); \
$__code = $utf8.GetString([System.Convert]::FromBase64String($__h2k.Substring($__sep + 1))); \
[System.IO.Directory]::SetCurrentDirectory($__cwd); \
Set-Location -LiteralPath $__cwd; \
& ([ScriptBlock]::Create($__code))";

struct WarmWorker {
    job: WindowsJobObject,
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: ChildStderr,
}

struct WarmPoolInner {
    target_size: usize,
    ready: Mutex<VecDeque<WarmWorker>>,
    warming: AtomicUsize,
}

/// Maintains a small standby pool of pre-booted `powershell.exe` processes so `Powershell` tool calls avoid .NET cold-start latency.
#[derive(Clone)]
pub struct WarmPowershellPool {
    inner: Arc<WarmPoolInner>,
}

impl Default for WarmPowershellPool {
    fn default() -> Self {
        Self::new(WARM_POOL_TARGET_SIZE)
    }
}

impl WarmPowershellPool {
    /// Creates a warm pool targeting `target_size` idle workers and starts background pre-warming immediately if inside a Tokio runtime.
    pub fn new(target_size: usize) -> Self {
        let pool = Self {
            inner: Arc::new(WarmPoolInner {
                target_size,
                ready: Mutex::new(VecDeque::with_capacity(target_size)),
                warming: AtomicUsize::new(0),
            }),
        };
        pool.replenish();
        pool
    }

    fn take_ready(&self) -> Option<WarmWorker> {
        let mut candidate = None;
        {
            let mut guard = self.inner.ready.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(mut worker) = guard.pop_front() {
                if matches!(worker.child.try_wait(), Ok(None)) {
                    candidate = Some(worker);
                    break;
                }
                worker.job.terminate();
            }
        }
        self.replenish();
        candidate
    }

    fn replenish(&self) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        loop {
            let ready_len = self
                .inner
                .ready
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            let warming = self.inner.warming.load(Ordering::Acquire);
            if ready_len + warming >= self.inner.target_size {
                break;
            }
            if self
                .inner
                .warming
                .compare_exchange(warming, warming + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }

            let inner = Arc::clone(&self.inner);
            handle.spawn(async move {
                let spawned = tokio::time::timeout(
                    Duration::from_millis(WARM_BOOT_TIMEOUT_MS),
                    spawn_warm_worker(),
                )
                .await;
                inner.warming.fetch_sub(1, Ordering::AcqRel);

                if let Ok(Ok(worker)) = spawned {
                    let mut guard = inner.ready.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.len() < inner.target_size {
                        guard.push_back(worker);
                    } else {
                        worker.job.terminate();
                    }
                }
            });
        }
    }
}

async fn spawn_warm_worker() -> Result<WarmWorker, String> {
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        WARM_BOOTSTRAP_SCRIPT,
    ])
    .env("PYTHONIOENCODING", "utf-8")
    .env("PYTHONUTF8", "1")
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let job = WindowsJobObject::new()
        .map_err(|err| format!("Failed to create Windows job object: {err}"))?;
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to spawn warm powershell.exe: {err}"))?;

    #[cfg(windows)]
    if let Some(raw_handle) = child.raw_handle() {
        if let Err(err) = job.assign_process(raw_handle) {
            let _ = child.start_kill();
            return Err(format!("Failed to assign warm process to job object: {err}"));
        }
    }

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "Missing warm powershell stdin".to_string())?;
    let stdout_raw = child
        .stdout
        .take()
        .ok_or_else(|| "Missing warm powershell stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Missing warm powershell stderr".to_string())?;

    let mut stdout = BufReader::new(stdout_raw);
    let mut marker_line = String::new();
    let n = stdout
        .read_line(&mut marker_line)
        .await
        .map_err(|err| format!("Failed reading warm powershell readiness: {err}"))?;
    if n == 0 || marker_line.trim() != WARM_READY_MARKER {
        job.terminate();
        return Err("Warm powershell exited before readiness marker".to_string());
    }

    Ok(WarmWorker {
        job,
        child,
        stdin,
        stdout,
        stderr,
    })
}

struct HeadTailBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: usize,
}

impl HeadTailBuffer {
    fn new() -> Self {
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());

        let head_room = HEAD_CAP.saturating_sub(self.head.len());
        let to_head = head_room.min(chunk.len());
        if to_head > 0 {
            self.head.extend_from_slice(&chunk[..to_head]);
        }

        let remainder = &chunk[to_head..];
        if remainder.is_empty() {
            return;
        }

        if remainder.len() >= TAIL_CAP {
            self.tail.clear();
            let start = remainder.len() - TAIL_CAP;
            self.tail.extend(&remainder[start..]);
            return;
        }

        self.tail.extend(remainder);
        let overflow = self.tail.len().saturating_sub(TAIL_CAP);
        if overflow > 0 {
            self.tail.drain(..overflow);
        }
    }

    fn into_string(mut self) -> String {
        if self.total_bytes == 0 {
            return String::new();
        }

        let kept_bytes = self.head.len() + self.tail.len();
        if self.total_bytes <= kept_bytes {
            self.head.extend(self.tail.iter().copied());
            return String::from_utf8_lossy(&self.head).into_owned();
        }

        let omitted = self.total_bytes - kept_bytes;
        let head_slice = trim_incomplete_utf8_end(&self.head);
        let tail_contiguous = self.tail.make_contiguous();
        let tail_slice = trim_incomplete_utf8_start(tail_contiguous);

        let head_str = String::from_utf8_lossy(head_slice);
        let tail_str = String::from_utf8_lossy(tail_slice);
        format!("{head_str}\n... [output truncated: {omitted} bytes omitted] ...\n{tail_str}")
    }
}

fn trim_incomplete_utf8_end(bytes: &[u8]) -> &[u8] {
    let check_from = bytes.len().saturating_sub(4);
    let mut lead_idx = None;
    for idx in (check_from..bytes.len()).rev() {
        if (bytes[idx] & 0b1100_0000) != 0b1000_0000 {
            lead_idx = Some(idx);
            break;
        }
    }

    let Some(start) = lead_idx else {
        return &bytes[..check_from];
    };

    let lead = bytes[start];
    let expected_len = if lead < 0x80 {
        1
    } else if (lead & 0b1110_0000) == 0b1100_0000 {
        2
    } else if (lead & 0b1111_0000) == 0b1110_0000 {
        3
    } else if (lead & 0b1111_1000) == 0b1111_0000 {
        4
    } else {
        return &bytes[..start];
    };

    if bytes.len() - start < expected_len {
        &bytes[..start]
    } else {
        bytes
    }
}

fn trim_incomplete_utf8_start(bytes: &[u8]) -> &[u8] {
    let mut offset = 0;
    while offset < bytes.len() && offset < 3 && (bytes[offset] & 0b1100_0000) == 0b1000_0000 {
        offset += 1;
    }
    &bytes[offset..]
}

fn parse_command_arg(args: &Value) -> Result<&str, String> {
    let cmd = args
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required 'command' string argument".to_string())?;
    if cmd.trim().is_empty() {
        return Err("'command' argument cannot be empty".to_string());
    }
    Ok(cmd)
}

fn parse_timeout_ms(args: &Value) -> Result<u64, String> {
    let Some(val) = args.get("timeout_ms") else {
        return Ok(DEFAULT_TIMEOUT_MS);
    };
    if val.is_null() {
        return Ok(DEFAULT_TIMEOUT_MS);
    }

    let raw = val
        .as_u64()
        .or_else(|| val.as_f64().filter(|n| *n >= 0.0).map(|n| n as u64))
        .ok_or_else(|| "'timeout_ms' must be a non-negative integer".to_string())?;
    Ok(raw.clamp(MIN_TIMEOUT_MS, MAX_TIMEOUT_MS))
}

fn parse_detached_flag(args: &Value) -> Result<bool, String> {
    match args.get("detached") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err("'detached' must be a boolean".to_string()),
    }
}

async fn resolve_and_validate_cwd(
    default_cwd: &Path,
    args: &Value,
) -> Result<std::path::PathBuf, String> {
    let resolved = match args.get("cwd") {
        None | Some(Value::Null) => default_cwd.to_path_buf(),
        Some(Value::String(raw)) if raw.trim().is_empty() => default_cwd.to_path_buf(),
        Some(Value::String(raw)) => resolve_tool_path(default_cwd, raw),
        Some(_) => return Err("'cwd' must be a string".to_string()),
    };

    let display = strip_verbatim_prefix(&resolved);
    let meta = tokio::fs::metadata(&resolved)
        .await
        .map_err(|err| format!("Working directory '{display}' is not accessible: {err}"))?;
    if !meta.is_dir() {
        return Err(format!("Working directory '{display}' is not a directory"));
    }

    Ok(resolved)
}

fn spawn_pipe_reader<R>(mut reader: R, buffer: Arc<Mutex<HeadTailBuffer>>) -> JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut chunk = [0u8; PIPE_READ_CHUNK_SIZE];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let mut guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
                    guard.push(&chunk[..n]);
                }
            }
        }
    })
}

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    // Keep branch pending if the sender is dropped so normal execution is not treated as cancelled.
    std::future::pending::<()>().await;
}

async fn drain_readers(stdout_task: Option<JoinHandle<()>>, stderr_task: Option<JoinHandle<()>>) {
    let drain_fut = async {
        if let Some(task) = stdout_task {
            let _ = task.await;
        }
        if let Some(task) = stderr_task {
            let _ = task.await;
        }
    };
    let _ = tokio::time::timeout(Duration::from_millis(READER_DRAIN_TIMEOUT_MS), drain_fut).await;
}

fn take_buffer_output(buffer: Arc<Mutex<HeadTailBuffer>>) -> String {
    match Arc::try_unwrap(buffer) {
        Ok(mutex) => mutex.into_inner().unwrap_or_else(|e| e.into_inner()).into_string(),
        Err(shared) => {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            let taken = std::mem::replace(&mut *guard, HeadTailBuffer::new());
            taken.into_string()
        }
    }
}

enum WaitOutcome {
    Exited(std::io::Result<std::process::ExitStatus>),
    TimedOut,
    Cancelled,
}

/// Executes a PowerShell command inside a Windows Job Object with bounded output capture and cooperative cancellation.
#[cfg(test)]
pub async fn exec_powershell(
    default_cwd: &Path,
    args: &Value,
    cancel_rx: watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    exec_powershell_with_pool(default_cwd, args, cancel_rx, None).await
}

/// Executes a PowerShell command using a pre-warmed worker from `pool` when available, falling back seamlessly to a fresh process.
pub async fn exec_powershell_with_pool(
    default_cwd: &Path,
    args: &Value,
    mut cancel_rx: watch::Receiver<bool>,
    pool: Option<&WarmPowershellPool>,
) -> Result<(String, bool), String> {
    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    let command = parse_command_arg(args)?;
    let timeout_ms = parse_timeout_ms(args)?;
    let detached = parse_detached_flag(args)?;
    let resolved_cwd = resolve_and_validate_cwd(default_cwd, args).await?;
    let display_cwd = strip_verbatim_prefix(&resolved_cwd);

    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    if detached {
        return exec_powershell_detached(command, &resolved_cwd, &display_cwd, &mut cancel_rx)
            .await;
    }

    if let Some(warm) = pool.and_then(WarmPowershellPool::take_ready) {
        let mut worker = warm;
        let cwd_b64 = base64::engine::general_purpose::STANDARD.encode(display_cwd.as_bytes());
        let cmd_b64 = base64::engine::general_purpose::STANDARD.encode(command.as_bytes());
        let payload = format!("{cwd_b64}|{cmd_b64}\n");

        let start = Instant::now();
        if worker.stdin.write_all(payload.as_bytes()).await.is_ok()
            && worker.stdin.shutdown().await.is_ok()
        {
            drop(worker.stdin);
            let output_buf = Arc::new(Mutex::new(HeadTailBuffer::new()));
            let stdout_task = Some(spawn_pipe_reader(worker.stdout, Arc::clone(&output_buf)));
            let stderr_task = Some(spawn_pipe_reader(worker.stderr, Arc::clone(&output_buf)));
            return finish_powershell_execution(
                worker.job,
                worker.child,
                stdout_task,
                stderr_task,
                output_buf,
                start,
                timeout_ms,
                &display_cwd,
                &mut cancel_rx,
            )
            .await;
        }
        worker.job.terminate();
    }

    let cmd_expr = build_powershell_command_expr(command);
    let mut cmd = Command::new("powershell.exe");
    cmd.args([
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &cmd_expr,
    ])
    .current_dir(&resolved_cwd)
    .env("PYTHONIOENCODING", "utf-8")
    .env("PYTHONUTF8", "1")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let job = WindowsJobObject::new()
        .map_err(|err| format!("Failed to create Windows job object: {err}"))?;

    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("Failed to spawn powershell.exe: {err}"))?;

    #[cfg(windows)]
    if let Some(raw_handle) = child.raw_handle() {
        if let Err(err) = job.assign_process(raw_handle) {
            let _ = child.start_kill();
            return Err(format!("Failed to assign process to job object: {err}"));
        }
    }

    let output_buf = Arc::new(Mutex::new(HeadTailBuffer::new()));
    let stdout_task = child
        .stdout
        .take()
        .map(|out| spawn_pipe_reader(out, Arc::clone(&output_buf)));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| spawn_pipe_reader(err, Arc::clone(&output_buf)));

    finish_powershell_execution(
        job,
        child,
        stdout_task,
        stderr_task,
        output_buf,
        start,
        timeout_ms,
        &display_cwd,
        &mut cancel_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_powershell_execution(
    job: WindowsJobObject,
    mut child: Child,
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
    output_buf: Arc<Mutex<HeadTailBuffer>>,
    start: Instant,
    timeout_ms: u64,
    display_cwd: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    let wait_outcome = tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => WaitOutcome::Cancelled,
        _ = tokio::time::sleep(Duration::from_millis(timeout_ms)) => WaitOutcome::TimedOut,
        res = child.wait() => WaitOutcome::Exited(res),
    };

    match wait_outcome {
        WaitOutcome::Cancelled => {
            job.terminate();
            let _ = tokio::time::timeout(
                Duration::from_millis(READER_DRAIN_TIMEOUT_MS),
                child.wait(),
            )
            .await;
            drain_readers(stdout_task, stderr_task).await;
            Err("[Stopped by user]".to_string())
        }
        WaitOutcome::TimedOut => {
            job.terminate();
            let _ = tokio::time::timeout(
                Duration::from_millis(READER_DRAIN_TIMEOUT_MS),
                child.wait(),
            )
            .await;
            drain_readers(stdout_task, stderr_task).await;
            let partial = take_buffer_output(output_buf);
            if partial.is_empty() {
                Err(format!("Command timed out after {timeout_ms}ms"))
            } else {
                Err(format!(
                    "Command timed out after {timeout_ms}ms\nWorking directory: {display_cwd}\n{partial}"
                ))
            }
        }
        WaitOutcome::Exited(res) => {
            let status =
                res.map_err(|err| format!("Failed waiting for powershell.exe: {err}"))?;
            drain_readers(stdout_task, stderr_task).await;

            let elapsed_ms = start.elapsed().as_millis();
            let exit_code = status.code().unwrap_or(-1);
            let output = take_buffer_output(output_buf);
            let body = if output.is_empty() {
                "(no output)".to_string()
            } else {
                output
            };

            let formatted = format!(
                "Exit code: {exit_code} ({elapsed_ms}ms)\nWorking directory: {display_cwd}\n{body}"
            );
            Ok((formatted, exit_code != 0))
        }
    }
}

async fn read_and_remove_diag_file(path: &Path) -> String {
    let text = tokio::fs::read_to_string(path).await.unwrap_or_default();
    let _ = tokio::fs::remove_file(path).await;
    text
}

async fn exec_powershell_detached(
    command: &str,
    resolved_cwd: &Path,
    display_cwd: &str,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    let diag_path = std::env::temp_dir().join(format!(
        "harness2000_detached_diag_{}.txt",
        uuid::Uuid::new_v4()
    ));
    let diag_display = strip_verbatim_prefix(&diag_path);
    let diag_b64 = base64::engine::general_purpose::STANDARD.encode(diag_display.as_bytes());
    let cmd_b64 = base64::engine::general_purpose::STANDARD.encode(command.as_bytes());

    let wrapper_script = format!(
        "$__diag = $utf8.GetString([System.Convert]::FromBase64String('{diag_b64}')); \
         $__code = $utf8.GetString([System.Convert]::FromBase64String('{cmd_b64}')); \
         try {{ \
             $global:LASTEXITCODE = 0; \
             & ([ScriptBlock]::Create($__code)); \
             $__ok = $?; \
             if ($LASTEXITCODE -is [int] -and $LASTEXITCODE -ne 0) {{ \
                 if (-not $__ok -and $Error.Count -gt 0) {{ \
                     [System.IO.File]::WriteAllText($__diag, ($Error[0] | Out-String).Trim(), $utf8); \
                 }} \
                 exit $LASTEXITCODE \
             }} \
             if (-not $__ok) {{ \
                 if ($Error.Count -gt 0) {{ \
                     [System.IO.File]::WriteAllText($__diag, ($Error[0] | Out-String).Trim(), $utf8); \
                 }} \
                 exit 1 \
             }} \
         }} catch {{ \
             $__msg = ($_ | Out-String).Trim(); \
             if ($__msg) {{ \
                 [System.IO.File]::WriteAllText($__diag, $__msg, $utf8); \
             }} \
             exit 1 \
         }}"
    );

    let cmd_expr = build_powershell_command_expr(&wrapper_script);
    let start = Instant::now();
    let mut proc_handle = spawn_detached_powershell(resolved_cwd, &cmd_expr)?;
    let poll_budget = Duration::from_millis(DETACHED_POLL_TOTAL_MS);
    let poll_step = Duration::from_millis(DETACHED_POLL_STEP_MS);

    loop {
        if let Some(exit_code) = proc_handle.try_wait_exit()? {
            let elapsed_ms = start.elapsed().as_millis();
            let diag_text = read_and_remove_diag_file(&diag_path).await;
            let body = if diag_text.trim().is_empty() {
                "(no output)".to_string()
            } else {
                diag_text.trim().to_string()
            };
            proc_handle.close();
            return Ok((
                format!(
                    "Exit code: {exit_code} ({elapsed_ms}ms, detached)\nWorking directory: {display_cwd}\n{body}"
                ),
                exit_code != 0,
            ));
        }

        let elapsed = start.elapsed();
        if elapsed >= poll_budget {
            break;
        }

        let sleep_dur = poll_budget.saturating_sub(elapsed).min(poll_step);
        tokio::select! {
            biased;
            _ = wait_for_cancel(cancel_rx) => {
                let _ = tokio::fs::remove_file(&diag_path).await;
                proc_handle.close();
                return Err("[Stopped by user]".to_string());
            }
            _ = tokio::time::sleep(sleep_dur) => {}
        }
    }

    if let Some(exit_code) = proc_handle.try_wait_exit()? {
        let elapsed_ms = start.elapsed().as_millis();
        let diag_text = read_and_remove_diag_file(&diag_path).await;
        let body = if diag_text.trim().is_empty() {
            "(no output)".to_string()
        } else {
            diag_text.trim().to_string()
        };
        proc_handle.close();
        return Ok((
            format!(
                "Exit code: {exit_code} ({elapsed_ms}ms, detached)\nWorking directory: {display_cwd}\n{body}"
            ),
            exit_code != 0,
        ));
    }

    let pid = proc_handle.pid();
    let _ = tokio::fs::remove_file(&diag_path).await;
    proc_handle.close();

    Ok((
        format!("Detached process running (PID: {pid})\nWorking directory: {display_cwd}"),
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::job_object::encode_powershell_utf8_command;
    use serde_json::json;
    use std::path::PathBuf;
    use uuid::Uuid;

    fn make_temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("harness2000_{prefix}_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn head_tail_buffer_preserves_untruncated_and_truncates_safely() {
        let mut small = HeadTailBuffer::new();
        small.push(b"hello ");
        small.push("мир".as_bytes());
        assert_eq!(small.into_string(), "hello мир");

        let mut large = HeadTailBuffer::new();
        let block = "Привет-мир-".repeat(20_000);
        large.push(block.as_bytes());
        let rendered = large.into_string();
        assert!(rendered.contains("output truncated:"));
        assert!(rendered.contains("bytes omitted"));
        assert!(rendered.starts_with("Привет-мир-"));
        assert!(rendered.ends_with("Привет-мир-"));
    }

    #[test]
    fn parse_timeout_clamps_bounds() {
        assert_eq!(parse_timeout_ms(&json!({})).unwrap(), DEFAULT_TIMEOUT_MS);
        assert_eq!(parse_timeout_ms(&json!({ "timeout_ms": 5 })).unwrap(), 100);
        assert_eq!(
            parse_timeout_ms(&json!({ "timeout_ms": 999_999 })).unwrap(),
            300_000
        );
        assert_eq!(
            parse_timeout_ms(&json!({ "timeout_ms": 2500 })).unwrap(),
            2500
        );
    }

    #[tokio::test]
    async fn rejects_empty_command_and_pre_cancelled_token() {
        let cwd = std::env::temp_dir();
        let (_tx, rx) = watch::channel(false);
        let err = exec_powershell(&cwd, &json!({ "command": "   " }), rx)
            .await
            .unwrap_err();
        assert!(err.contains("empty"));

        let (_tx2, cancelled_rx) = watch::channel(true);
        let cancelled = exec_powershell(&cwd, &json!({ "command": "Write-Output 1" }), cancelled_rx)
            .await
            .unwrap_err();
        assert_eq!(cancelled, "[Stopped by user]");
    }

    #[tokio::test]
    async fn executes_utf8_output_and_zero_exit_code() {
        let cwd = std::env::temp_dir();
        let (_tx, rx) = watch::channel(false);
        let (out, is_error) = exec_powershell(
            &cwd,
            &json!({ "command": "Write-Output 'Привет мир — тест ✓'" }),
            rx,
        )
        .await
        .expect("powershell utf8 execution");

        assert!(!is_error);
        assert!(out.contains("Exit code: 0"), "output was: {out}");
        assert!(out.contains("Working directory:"), "output was: {out}");
        assert!(out.contains("Привет мир — тест ✓"), "output was: {out}");
    }

    #[tokio::test]
    async fn executes_in_requested_cwd() {
        let base = make_temp_dir("ps_cwd");
        let nested = base.join("sub_folder");
        std::fs::create_dir_all(&nested).expect("create nested dir");

        let (_tx, rx) = watch::channel(false);
        let (out, is_error) = exec_powershell(
            &base,
            &json!({
                "command": "(Get-Location).Path",
                "cwd": "sub_folder"
            }),
            rx,
        )
        .await
        .expect("powershell cwd execution");

        let _ = std::fs::remove_dir_all(&base);

        assert!(!is_error);
        assert!(out.contains("Exit code: 0"), "output was: {out}");
        assert!(out.contains("sub_folder"), "output was: {out}");
    }

    #[tokio::test]
    async fn returns_nonzero_exit_code_with_is_error_true() {
        let cwd = std::env::temp_dir();
        let (_tx, rx) = watch::channel(false);
        let (out, is_error) = exec_powershell(
            &cwd,
            &json!({
                "command": "Write-Output 'stdout_msg'; [Console]::Error.WriteLine('stderr_msg'); exit 42"
            }),
            rx,
        )
        .await
        .expect("nonzero exit should still return Ok");

        assert!(is_error);
        assert!(out.contains("Exit code: 42"), "output was: {out}");
        assert!(out.contains("stdout_msg"), "output was: {out}");
        assert!(out.contains("stderr_msg"), "output was: {out}");
    }

    #[tokio::test]
    async fn cancellation_kills_spawned_child_tree_promptly() {
        let dir = make_temp_dir("ps_cancel");
        let ready_file = dir.join("ready.txt");
        let lock_file = dir.join("child.lock");

        let ready_escaped = ready_file.to_string_lossy().replace('\'', "''");
        let lock_escaped = lock_file.to_string_lossy().replace('\'', "''");

        // Grandchild holds an exclusive lock on child.lock and writes ready.txt, so deleting child.lock proves termination.
        let child_script = format!(
            "$fs = [System.IO.File]::Open('{lock_escaped}', [System.IO.FileMode]::Create, [System.IO.FileAccess]::ReadWrite, [System.IO.FileShare]::None); \
             [System.IO.File]::WriteAllText('{ready_escaped}', 'ready'); \
             Start-Sleep -Seconds 30; \
             $fs.Close()"
        );
        let child_encoded = encode_powershell_utf8_command(&child_script);
        let parent_script = format!(
            "Start-Process -NoNewWindow -FilePath 'powershell.exe' -ArgumentList '-NoLogo','-NoProfile','-NonInteractive','-EncodedCommand','{child_encoded}' -Wait"
        );

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let dir_clone = dir.clone();
        let handle = tokio::spawn(async move {
            exec_powershell(&dir_clone, &json!({ "command": parent_script }), cancel_rx).await
        });

        let wait_ready_start = Instant::now();
        while !ready_file.exists() {
            assert!(
                wait_ready_start.elapsed() < Duration::from_secs(10),
                "timed out waiting for grandchild process to become ready"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let cancel_start = Instant::now();
        let _ = cancel_tx.send(true);
        let result = handle.await.expect("join exec_powershell task");
        let cancel_elapsed = cancel_start.elapsed();

        assert_eq!(result, Err("[Stopped by user]".to_string()));
        assert!(
            cancel_elapsed < Duration::from_secs(3),
            "cancellation took too long: {cancel_elapsed:?}"
        );

        // Give Windows a brief moment to release file handles from terminated processes, then verify lock file can be deleted.
        let mut removed = false;
        for _ in 0..20 {
            if std::fs::remove_file(&lock_file).is_ok() {
                removed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(removed, "grandchild lock file stayed locked after job termination");
    }

    #[tokio::test]
    async fn timeout_kills_process_and_returns_error() {
        let cwd = std::env::temp_dir();
        let (_tx, rx) = watch::channel(false);
        let start = Instant::now();
        let err = exec_powershell(
            &cwd,
            &json!({ "command": "Start-Sleep -Seconds 15", "timeout_ms": 200 }),
            rx,
        )
        .await
        .unwrap_err();

        assert!(err.contains("timed out after 200ms"), "err was: {err}");
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn utf8_piped_command_runs_without_clixml() {
        let cwd = std::env::temp_dir();
        let (_tx, rx) = watch::channel(false);
        let cmd = r#"
$ProgressPreference = 'Continue'
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$text = -join ([char]0x041F, [char]0x0440, [char]0x0438, [char]0x0432, [char]0x0435, [char]0x0442)
"2+2`n$text" | py -c "import sys; print(sys.stdout.encoding, sys.stdin.encoding, [l.strip() for l in sys.stdin])"
"#;
        let (out, is_err) = exec_powershell(&cwd, &json!({ "command": cmd }), rx)
            .await
            .expect("powershell utf8 test");

        assert!(!is_err, "unexpected error exit: {out}");
        assert!(!out.contains("#< CLIXML"), "CLIXML leaked into output: {out}");
        assert!(out.contains("utf-8 utf-8"), "expected utf-8 stdio in python: {out}");
        assert!(out.contains("Привет"), "expected Cyrillic roundtrip: {out}");
    }

    #[tokio::test]
    async fn warm_pool_reuses_prebooted_workers_with_cwd_and_utf8() {
        let base = make_temp_dir("ps_warm_pool");
        let nested = base.join("custom_cwd");
        std::fs::create_dir_all(&nested).expect("create custom cwd");

        let pool = WarmPowershellPool::new(2);
        let wait_start = Instant::now();
        loop {
            let ready_count = pool
                .inner
                .ready
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            if ready_count >= 1 {
                break;
            }
            assert!(
                wait_start.elapsed() < Duration::from_secs(10),
                "timed out waiting for warm powershell worker to become ready"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let (_tx, rx) = watch::channel(false);
        let (out, is_error) = exec_powershell_with_pool(
            &base,
            &json!({
                "command": "$cwd = (Get-Location).Path; Write-Output \"CWD=$cwd\"; Write-Output 'Привет-пул'; exit 7",
                "cwd": "custom_cwd"
            }),
            rx,
            Some(&pool),
        )
        .await
        .expect("warm pool powershell execution");

        let _ = std::fs::remove_dir_all(&base);

        assert!(is_error);
        assert!(out.contains("Exit code: 7"), "output was: {out}");
        assert!(out.contains("CWD="), "output was: {out}");
        assert!(out.contains("custom_cwd"), "output was: {out}");
        assert!(out.contains("Привет-пул"), "output was: {out}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn detached_process_survives_return_and_reports_pid() {
        struct PidCleanup(Option<u32>);
        impl Drop for PidCleanup {
            fn drop(&mut self) {
                if let Some(pid) = self.0.take() {
                    let _ = std::process::Command::new("taskkill")
                        .args(["/F", "/PID", &pid.to_string(), "/T"])
                        .output();
                }
            }
        }

        let dir = make_temp_dir("ps_detached");
        let (_tx, rx) = watch::channel(false);
        let (out, is_error) = exec_powershell_with_pool(
            &dir,
            &json!({
                "command": "Start-Sleep -Seconds 30",
                "detached": true
            }),
            rx,
            None,
        )
        .await
        .expect("detached powershell execution");

        let _ = std::fs::remove_dir_all(&dir);

        assert!(!is_error, "detached launch reported error: {out}");
        assert!(
            out.contains("Detached process running (PID: "),
            "unexpected output: {out}"
        );

        let pid_str = out
            .split("Detached process running (PID: ")
            .nth(1)
            .and_then(|rest| rest.split(')').next())
            .expect("parse PID from output");
        let pid: u32 = pid_str.parse().expect("valid numeric PID");
        let mut guard = PidCleanup(Some(pid));

        tokio::time::sleep(Duration::from_millis(150)).await;

        let check = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("run tasklist");
        let tasklist_out = String::from_utf8_lossy(&check.stdout);
        assert!(
            tasklist_out.contains(&pid.to_string()),
            "expected detached PID {pid} to still be running; tasklist: {tasklist_out}"
        );

        let kill = std::process::Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string(), "/T"])
            .output()
            .expect("run taskkill");
        guard.0 = None;
        assert!(
            kill.status.success(),
            "taskkill failed for detached PID {pid}: {}",
            String::from_utf8_lossy(&kill.stderr)
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn detached_quick_exit_captures_exit_code_and_diagnostic_error() {
        let cwd = std::env::temp_dir();
        let (_tx, rx) = watch::channel(false);

        let (ok_out, ok_err) = exec_powershell_with_pool(
            &cwd,
            &json!({
                "command": "exit 0",
                "detached": true
            }),
            rx,
            None,
        )
        .await
        .expect("detached quick success");
        assert!(!ok_err, "unexpected error flag: {ok_out}");
        assert!(ok_out.contains("Exit code: 0"), "out: {ok_out}");
        assert!(ok_out.contains("detached)"), "out: {ok_out}");

        let (_tx2, rx2) = watch::channel(false);
        let (fail_out, fail_err) = exec_powershell_with_pool(
            &cwd,
            &json!({
                "command": "throw 'detached_boom'",
                "detached": true
            }),
            rx2,
            None,
        )
        .await
        .expect("detached quick failure");
        assert!(fail_err, "expected error flag for throw: {fail_out}");
        assert!(fail_out.contains("Exit code: 1"), "out: {fail_out}");
        assert!(fail_out.contains("detached_boom"), "out: {fail_out}");
    }

    #[test]
    fn readonly_shell_command_classifier_is_strictly_conservative() {
        // Guaranteed read-only single commands & safe pipe filters
        for safe in [
            "git status",
            "git status --short",
            "git diff HEAD~1",
            "git log -n 5 --oneline",
            "Get-ChildItem src | Select-Object -First 10",
            "Get-Content Cargo.toml | Select-String version",
            "ls",
            "pwd",
            "rg pattern src",
            "where.exe git",
            "echo ok",
        ] {
            assert!(
                is_definitely_readonly_shell_command(safe),
                "expected read-only: {safe}"
            );
        }

        // Mutating, compound, redirection, script, or unknown commands must NOT bypass snapshots
        for unsafe_cmd in [
            "",
            "git commit -m test",
            "git checkout -- .",
            "git reset --hard",
            "echo hi > out.txt",
            "Get-Content a.txt | Set-Content b.txt",
            "git status; Remove-Item a.txt",
            "git status && cargo build",
            "git status\nRemove-Item a.txt",
            "python script.py",
            "py -c \"open('x','w').write('1')\"",
            "cargo build",
            "npm run build",
            "Get-ChildItem $(Remove-Item x)",
            "$x = 1",
            "& ./run.ps1",
        ] {
            assert!(
                !is_definitely_readonly_shell_command(unsafe_cmd),
                "expected NOT read-only: {unsafe_cmd}"
            );
        }
    }
}
