use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;

use super::{BgTerminalManager, Tool, ToolContext, ToolResult};

const POWERSHELL_TIMEOUT: Duration = Duration::from_secs(60);

/// Global registry of background processes; alive for the whole server run.
static BG_MANAGER: OnceLock<Arc<BgTerminalManager>> = OnceLock::new();

pub fn bg_manager() -> Arc<BgTerminalManager> {
    BG_MANAGER.get_or_init(|| Arc::new(BgTerminalManager::default())).clone()
}

/// Output truncation for context protection: head+tail lines, middle summarized.
const OUTPUT_HEAD_LINES: usize = 100;
const OUTPUT_TAIL_LINES: usize = 100;

/// Truncate long output: first 100 lines, marker with skipped count, last 100 lines.
pub fn truncate_output(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();
    if lines.len() <= OUTPUT_HEAD_LINES + OUTPUT_TAIL_LINES {
        return raw.to_string();
    }
    let skipped = lines.len() - OUTPUT_HEAD_LINES - OUTPUT_TAIL_LINES;
    let mut out: Vec<String> = lines[..OUTPUT_HEAD_LINES].iter().map(|l| l.to_string()).collect();
    out.push(format!("... [{} lines skipped] ...", skipped));
    out.extend(lines[lines.len() - OUTPUT_TAIL_LINES..].iter().map(|l| l.to_string()));
    out.join("\n")
}

/// Collect whatever the child has written to stdout+stderr so far (non-blocking).
/// `read_buf` on a Vec caps a single call at 64 bytes (Vec's reserve step), so
/// loop until both pipes go idle; the per-read deadline keeps this from ever
/// blocking on a live process that has nothing new to say.
async fn drain_output(child: &mut Child, stdout_buf: &mut Vec<u8>, stderr_buf: &mut Vec<u8>) {
    const IDLE_LIMIT: Duration = Duration::from_millis(50);
    loop {
        let mut got_any = false;
        if let Some(stdout) = child.stdout.as_mut() {
            if let Ok(Ok(n)) = timeout(IDLE_LIMIT, stdout.read_buf(stdout_buf)).await {
                got_any |= n > 0;
            }
        }
        if let Some(stderr) = child.stderr.as_mut() {
            if let Ok(Ok(n)) = timeout(IDLE_LIMIT, stderr.read_buf(stderr_buf)).await {
                got_any |= n > 0;
            }
        }
        if !got_any {
            break;
        }
    }
}

/// Reads a pipe to the end. Used to drain stdout/stderr while the child runs:
/// pipes hold ~64 KB, so a child writing more blocks on write and never exits —
/// waiting for it before reading is a deadlock, not a slow command.
async fn read_pipe_to_end<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>) -> Vec<u8> {
    let mut buf = Vec::new();
    if let Some(mut pipe) = pipe {
        let _ = pipe.read_to_end(&mut buf).await;
    }
    buf
}

fn buffers_to_string(stdout: &[u8], stderr: &[u8]) -> String {
    let mut combined = String::new();
    if !stdout.is_empty() {
        combined.push_str(&String::from_utf8_lossy(stdout));
    }
    if !stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(stderr));
    }
    combined
}

/// powershell: one-shot command with a 60s timeout.
pub struct PowerShellTool;

#[derive(Deserialize)]
struct PsArgs {
    command: String,
}

#[async_trait]
impl Tool for PowerShellTool {
    fn name(&self) -> &str {
        "powershell"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "powershell",
                "description": "Run a PowerShell command and wait for it to finish (60 second timeout). Use for INSTANT tasks only: listing files, reading process info, quick queries. For long-running tasks (builds, servers, downloads, installs, anything that may exceed 60 seconds) use background_terminal instead.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "PowerShell command to execute"}
                    },
                    "required": ["command"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        let parsed: PsArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolResult::err(format!("Invalid arguments: {}", e)),
        };

        if let Some(ref root) = ctx.workspace_root {
            if !root.exists() {
                return ToolResult::err(format!("Workspace root does not exist: {}", root.display()));
            }
        }

        let mut cmd = Command::new("powershell");
        cmd.arg("-NoProfile")
            .arg("-Command")
            .arg(&parsed.command)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        if let Some(ref root) = ctx.workspace_root {
            cmd.current_dir(root);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return ToolResult::err(format!("Failed to spawn powershell: {}", e)),
        };

        // Take the pipes first so both are drained by their own task while the
        // child runs; waiting on the child with full pipes would deadlock.
        let stdout_task = tokio::spawn(read_pipe_to_end(child.stdout.take()));
        let stderr_task = tokio::spawn(read_pipe_to_end(child.stderr.take()));

        let finished = timeout(POWERSHELL_TIMEOUT, child.wait()).await;
        match finished {
            Ok(Ok(status)) => {
                let stdout_buf = stdout_task.await.unwrap_or_default();
                let stderr_buf = stderr_task.await.unwrap_or_default();
                let output = buffers_to_string(&stdout_buf, &stderr_buf);
                let output = truncate_output(&output);
                if status.success() {
                    ToolResult::ok(if output.is_empty() { "(no output, exit 0)".to_string() } else { output })
                } else {
                    ToolResult::err(format!("exit code {}: {}", status.code().unwrap_or(-1), output))
                }
            }
            Ok(Err(e)) => ToolResult::err(format!("powershell wait failed: {}", e)),
            Err(_) => {
                let _ = child.kill().await;
                // Closing the pipes ends the readers.
                let _ = stdout_task.await;
                let _ = stderr_task.await;
                ToolResult::err(format!(
                    "powershell timed out after {}s: for longer tasks use background_terminal",
                    POWERSHELL_TIMEOUT.as_secs()
                ))
            }
        }
    }
}

/// background_terminal: start detached processes, poll output, stop by id.
pub struct BgTerminalTool;

/// A running background process tracked by the manager.
pub struct BgProcess {
    child: Child,
    stdout_buf: Vec<u8>,
    stderr_buf: Vec<u8>,
    pub command: String,
    read_pos_stdout: usize,
    read_pos_stderr: usize,
}

impl BgProcess {
    /// New bytes since the last read, as a string.
    fn take_new_output(&mut self) -> String {
        let stdout_new = String::from_utf8_lossy(&self.stdout_buf[self.read_pos_stdout..]).to_string();
        let stderr_new = String::from_utf8_lossy(&self.stderr_buf[self.read_pos_stderr..]).to_string();
        self.read_pos_stdout = self.stdout_buf.len();
        self.read_pos_stderr = self.stderr_buf.len();
        buffers_to_string(stdout_new.as_bytes(), stderr_new.as_bytes())
    }
}

impl BgTerminalTool {
    pub fn new() -> Self {
        Self
    }
}

impl Default for BgTerminalTool {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
struct BgArgs {
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    command: Option<String>,
}

#[async_trait]
impl Tool for BgTerminalTool {
    fn name(&self) -> &str {
        "background_terminal"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "background_terminal",
                "description": "Run long-lived terminal processes in the background. Actions: 'start' (command) — spawn a process, returns its id; 'read' (id) — get new output since last read; 'stop' (id) — kill the process; 'list' — show all running processes with status. Use this for builds, dev servers, downloads, installs and any task that is not instant.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": ["start", "read", "stop", "list"]},
                        "command": {"type": "string", "description": "PowerShell command (required for 'start')"},
                        "id": {"type": "string", "description": "Process id (required for 'read' and 'stop')"}
                    },
                    "required": ["action"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        let parsed: BgArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolResult::err(format!("Invalid arguments: {}", e)),
        };

        match parsed.action.as_str() {
            "start" => {
                let command = match &parsed.command {
                    Some(c) if !c.trim().is_empty() => c.clone(),
                    _ => return ToolResult::err("'command' is required for action 'start'".to_string()),
                };
                if let Some(ref root) = ctx.workspace_root {
                    if !root.exists() {
                        return ToolResult::err(format!("Workspace root does not exist: {}", root.display()));
                    }
                }
                let id = uuid::Uuid::new_v4().to_string()[..8].to_string();
                let mut cmd = Command::new("powershell");
                cmd.arg("-NoProfile")
                    .arg("-Command")
                    .arg(&command)
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                if let Some(ref root) = ctx.workspace_root {
                    cmd.current_dir(root);
                }
                let child = cmd.spawn();
                match child {
                    Ok(c) => {
                        let manager = bg_manager();
                let mut processes = manager.processes.lock().await;
                        processes.insert(id.clone(), BgProcess {
                            child: c,
                            stdout_buf: Vec::new(),
                            stderr_buf: Vec::new(),
                            command: command.clone(),
                            read_pos_stdout: 0,
                            read_pos_stderr: 0,
                        });
                        ToolResult::ok(json!({
                            "id": id,
                            "status": "started",
                            "command": command
                        }).to_string())
                    }
                    Err(e) => ToolResult::err(format!("Failed to spawn process: {}", e)),
                }
            }
            "read" => {
                let id = match &parsed.id {
                    Some(i) => i.clone(),
                    None => return ToolResult::err("'id' is required for action 'read'".to_string()),
                };
                let manager = bg_manager();
                let mut processes = manager.processes.lock().await;
                let Some(proc_state) = processes.get_mut(&id) else {
                    return ToolResult::err(format!("No background process with id '{}'", id));
                };
                drain_output(&mut proc_state.child, &mut proc_state.stdout_buf, &mut proc_state.stderr_buf).await;
                let new_output = proc_state.take_new_output();
                let exited = match proc_state.child.try_wait() {
                    Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
                    Ok(None) => None,
                    Err(e) => return ToolResult::err(format!("Status check failed: {}", e)),
                };
                let response = json!({
                    "id": id,
                    "running": exited.is_none(),
                    "exit_code": exited,
                    "new_output": truncate_output(&new_output)
                });
                // Drop finished processes after their final read; keep on error
                // codes so the model can re-read the tail.
                if exited.is_some() && exited != Some(0) {
                    // keep for inspection
                } else if exited.is_some() {
                    processes.remove(&id);
                }
                ToolResult::ok(response.to_string())
            }
            "stop" => {
                let id = match &parsed.id {
                    Some(i) => i.clone(),
                    None => return ToolResult::err("'id' is required for action 'stop'".to_string()),
                };
                let manager = bg_manager();
                let mut processes = manager.processes.lock().await;
                match processes.remove(&id) {
                    Some(mut proc_state) => {
                        let killed = proc_state.child.kill().await.is_ok();
                        if killed {
                            ToolResult::ok(format!("Process '{}' stopped", id))
                        } else {
                            ToolResult::err(format!("Failed to kill process '{}'", id))
                        }
                    }
                    None => ToolResult::err(format!("No background process with id '{}'", id)),
                }
            }
            "list" => {
                let manager = bg_manager();
                let mut processes = manager.processes.lock().await;
                let mut items = Vec::new();
                let ids: Vec<String> = processes.keys().cloned().collect();
                for id in ids {
                    let entry = processes.get_mut(&id).expect("id came from keys");
                    let running = entry.child.try_wait().map(|s| s.is_none()).unwrap_or(false);
                    items.push(json!({
                        "id": id,
                        "command": entry.command,
                        "running": running
                    }));
                }
                ToolResult::ok(json!({ "processes": items }).to_string())
            }
            other => ToolResult::err(format!("Unknown action '{}': use start, read, stop or list", other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::ToolMode;

    #[tokio::test]
    async fn test_powershell_workspace_root() {
        let dir = std::env::temp_dir().join(format!("harness_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = PowerShellTool;
        let ctx = ToolContext {
            mode: ToolMode::Standard,
            workspace_root: Some(dir.clone()),
        };
        let res = tool.execute(json!({ "command": "(Get-Location).Path" }), &ctx).await;
        assert!(!res.is_error, "Tool failed: {}", res.content);
        let expected = dir.canonicalize().unwrap().to_string_lossy().to_string();
        let actual = std::path::PathBuf::from(res.content.trim())
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(actual, expected, "PowerShell should execute in workspace_root");
    }

    #[tokio::test]
    async fn test_bg_terminal_workspace_root() {
        let dir = std::env::temp_dir().join(format!("harness_test_bg_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = BgTerminalTool::new();
        let ctx = ToolContext {
            mode: ToolMode::Standard,
            workspace_root: Some(dir.clone()),
        };
        let start_res = tool.execute(json!({ "action": "start", "command": "(Get-Location).Path" }), &ctx).await;
        assert!(!start_res.is_error, "Start failed: {}", start_res.content);
        let val: Value = serde_json::from_str(&start_res.content).unwrap();
        let id = val.get("id").unwrap().as_str().unwrap();

        tokio::time::sleep(Duration::from_millis(600)).await;

        let read_res = tool.execute(json!({ "action": "read", "id": id }), &ctx).await;
        assert!(!read_res.is_error, "Read failed: {}", read_res.content);
        let read_val: Value = serde_json::from_str(&read_res.content).unwrap();
        let new_output = read_val.get("new_output").unwrap().as_str().unwrap();

        let expected = dir.canonicalize().unwrap().to_string_lossy().to_string();
        let actual = std::path::PathBuf::from(new_output.trim())
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(actual, expected, "BgTerminal should execute in workspace_root");
    }

    #[tokio::test]
    async fn test_nonexistent_workspace_root() {
        let non_existent = std::env::temp_dir().join(format!("non_existent_{}", uuid::Uuid::new_v4()));
        let tool = PowerShellTool;
        let ctx = ToolContext {
            mode: ToolMode::Standard,
            workspace_root: Some(non_existent),
        };
        let res = tool.execute(json!({ "command": "echo 1" }), &ctx).await;
        assert!(res.is_error, "Expected error on non-existent workspace root");
        assert!(res.content.contains("Workspace root does not exist"));
    }

    /// A command whose output is far larger than the OS pipe buffer (~64 KB) used
    /// to deadlock: the child blocked writing while we waited for it to exit, so
    /// every real build or recursive listing ended in a bogus 60s timeout.
    #[tokio::test]
    async fn test_powershell_large_output_does_not_deadlock() {
        let tool = PowerShellTool;
        let ctx = ToolContext { mode: ToolMode::Omni, workspace_root: None };
        let started = std::time::Instant::now();
        // ~200 KB of output, well past the pipe buffer.
        let res = tool
            .execute(json!({ "command": "1..5000 | ForEach-Object { 'x' * 40 }" }), &ctx)
            .await;
        let elapsed = started.elapsed();

        assert!(!res.is_error, "Tool failed: {}", res.content);
        assert!(
            elapsed < Duration::from_secs(30),
            "expected a fast run, took {:?}: the pipe deadlock is back",
            elapsed
        );
        assert!(
            res.content.contains("lines skipped"),
            "large output must be truncated head+tail, got {} chars",
            res.content.len()
        );
    }
}


