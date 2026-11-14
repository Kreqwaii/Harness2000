use std::collections::VecDeque;
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::tools::job_object::{
    build_powershell_command_expr, resolve_tool_path, strip_verbatim_prefix, WindowsJobObject,
    CREATE_NO_WINDOW,
};

const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const MIN_TIMEOUT_MS: u64 = 100;
const MAX_TIMEOUT_MS: u64 = 300_000;
const HEAD_CAP: usize = 32_768;
const TAIL_CAP: usize = 32_768;
const PIPE_READ_CHUNK_SIZE: usize = 8_192;
const READER_DRAIN_TIMEOUT_MS: u64 = 500;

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
pub async fn exec_powershell(
    default_cwd: &Path,
    args: &Value,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    let command = parse_command_arg(args)?;
    let timeout_ms = parse_timeout_ms(args)?;
    let resolved_cwd = resolve_and_validate_cwd(default_cwd, args).await?;
    let display_cwd = strip_verbatim_prefix(&resolved_cwd);

    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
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

    let wait_outcome = tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => WaitOutcome::Cancelled,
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
        let block = "Привет-мир-".repeat(10_000);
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
}
