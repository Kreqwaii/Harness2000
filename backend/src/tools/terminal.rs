use std::{
    collections::{HashMap, HashSet},
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{mpsc, watch},
};
use uuid::Uuid;

use crate::models::{TerminalStatus, TerminalSummaryDto};
use crate::tools::job_object::{
    build_powershell_command_expr, resolve_tool_path, strip_verbatim_prefix, WindowsJobObject,
};
#[cfg(windows)]
use crate::tools::job_object::CREATE_NO_WINDOW;

const MAX_STORED_BYTES: usize = 128 * 1024;
const SUMMARY_TAIL_BYTES: usize = 8192;
const WAKEUP_TAIL_BYTES: usize = 16 * 1024;
const READER_DRAIN_TIMEOUT_MS: u64 = 300;
const EVENT_THROTTLE_MS: u64 = 100;
const READ_CHUNK_BYTES: usize = 4096;

/// Payload emitted when a background terminal exits naturally with `wake_on_exit` enabled.
#[derive(Debug, Clone)]
pub struct TerminalExitNotice {
    pub id: String,
    pub chat_id: String,
    pub turn_seq: i64,
    pub tool_call_id: Option<String>,
    pub command: String,
    pub cwd: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub output: String,
}

/// Callback invoked whenever a terminal starts, streams output, or transitions status.
pub type EventCallback = Arc<dyn Fn(TerminalSummaryDto) + Send + Sync>;

/// Callback invoked when a terminal finishes naturally and requests an autonomous wakeup.
pub type WakeupCallback = Arc<dyn Fn(TerminalExitNotice) + Send + Sync>;

/// Callback invoked when a non-wakeup terminal finishes naturally so snapshots can capture its disk changes.
pub type ExitCallback = Arc<dyn Fn(String, i64, Option<String>) + Send + Sync>;

#[derive(Debug, Default)]
struct OutputBuffer {
    text: String,
    read_offset: usize,
}

impl OutputBuffer {
    fn append_str(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        self.text.push_str(chunk);
        if self.text.len() <= MAX_STORED_BYTES {
            return;
        }

        let excess = self.text.len() - MAX_STORED_BYTES;
        let mut cut = excess;
        while cut < self.text.len() && !self.text.is_char_boundary(cut) {
            cut += 1;
        }
        self.text.drain(..cut);
        self.read_offset = self.read_offset.saturating_sub(cut).min(self.text.len());
    }

    fn read_unread(&mut self) -> String {
        let start = self.read_offset.min(self.text.len());
        let unread = self.text[start..].to_string();
        self.read_offset = self.text.len();
        unread
    }

    fn tail(&self, max_bytes: usize) -> String {
        utf8_tail(&self.text, max_bytes)
    }
}

#[derive(Debug, Clone, Copy)]
struct StatusState {
    status: TerminalStatus,
    exit_code: Option<i32>,
    duration_ms: Option<u64>,
}

struct TerminalEntry {
    id: String,
    chat_id: String,
    turn_seq: i64,
    tool_call_id: Option<String>,
    command: String,
    cwd: String,
    pid: u32,
    wake_on_exit: bool,
    started_at: String,
    created_seq: u64,
    started_instant: Instant,
    job: Mutex<Option<WindowsJobObject>>,
    status_state: Mutex<StatusState>,
    output_state: Mutex<OutputBuffer>,
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    suppressed_wakeup: AtomicBool,
    exit_done_tx: watch::Sender<bool>,
    exit_done_rx: watch::Receiver<bool>,
    last_event_ms: AtomicU64,
    trailing_emit_scheduled: AtomicBool,
}

impl TerminalEntry {
    fn is_running(&self) -> bool {
        let guard = self
            .status_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.status == TerminalStatus::Running
    }

    fn append_output(&self, chunk: &str) {
        let mut guard = self
            .output_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.append_str(chunk);
    }

    fn read_unread(&self) -> String {
        let mut guard = self
            .output_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.read_unread()
    }

    fn output_tail(&self, max_bytes: usize) -> String {
        let guard = self
            .output_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.tail(max_bytes)
    }

    fn close_stdin(&self) {
        let mut guard = self
            .stdin_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.take();
    }

    fn close_job_handle(&self) {
        let mut guard = self
            .job
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        drop(guard.take());
    }

    fn terminate_and_close_job(&self) {
        let job = {
            let mut guard = self
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.take()
        };
        if let Some(job) = job {
            job.terminate();
        }
    }

    fn send_stdin_bytes(&self, bytes: Vec<u8>) -> Result<(), String> {
        let tx = {
            let guard = self
                .stdin_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.clone()
        };
        let Some(sender) = tx else {
            return Err(format!("Terminal '{}' stdin is closed", self.id));
        };
        sender
            .send(bytes)
            .map_err(|_| format!("Terminal '{}' stdin channel is closed", self.id))
    }

    fn summary(&self) -> TerminalSummaryDto {
        let state = {
            let guard = self
                .status_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard
        };
        let output_tail = self.output_tail(SUMMARY_TAIL_BYTES);
        TerminalSummaryDto {
            id: self.id.clone(),
            chat_id: self.chat_id.clone(),
            command: self.command.clone(),
            cwd: self.cwd.clone(),
            pid: self.pid,
            status: state.status,
            exit_code: state.exit_code,
            wake_on_exit: self.wake_on_exit,
            output_tail,
            started_at: self.started_at.clone(),
            duration_ms: state.duration_ms,
        }
    }
}

/// Manages lifecycle, output buffering, stdin forwarding, and job-object termination for background terminals.
#[derive(Clone)]
pub struct TerminalManager {
    entries: Arc<Mutex<HashMap<String, Arc<TerminalEntry>>>>,
    next_seq: Arc<AtomicU64>,
    on_event: EventCallback,
    on_wakeup: WakeupCallback,
    on_exit: ExitCallback,
}

impl TerminalManager {
    /// Creates a new manager that emits summary updates through `on_event`, exit notices through `on_wakeup`, and non-wakeup completions through `on_exit`.
    pub fn new(on_event: EventCallback, on_wakeup: WakeupCallback, on_exit: ExitCallback) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            next_seq: Arc::new(AtomicU64::new(1)),
            on_event,
            on_wakeup,
            on_exit,
        }
    }

    /// Spawns a background PowerShell process tracked by a Windows Job Object and returns its initial summary and tool message.
    #[allow(dead_code)]
    pub fn start_terminal(
        &self,
        chat_id: &str,
        turn_seq: i64,
        default_cwd: &Path,
        args: &Value,
    ) -> Result<(TerminalSummaryDto, String), String> {
        self.start_terminal_with_tool_call(chat_id, turn_seq, None, default_cwd, args)
    }

    /// Spawns a background PowerShell process optionally tagged with the originating `tool_call_id`.
    pub fn start_terminal_with_tool_call(
        &self,
        chat_id: &str,
        turn_seq: i64,
        tool_call_id: Option<&str>,
        default_cwd: &Path,
        args: &Value,
    ) -> Result<(TerminalSummaryDto, String), String> {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "Missing or empty 'command' argument".to_string())?
            .to_string();

        let resolved_cwd = match args
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw_cwd) => resolve_tool_path(default_cwd, raw_cwd),
            None => default_cwd.to_path_buf(),
        };

        if !resolved_cwd.is_dir() {
            return Err(format!(
                "Working directory does not exist or is not a directory: {}",
                strip_verbatim_prefix(&resolved_cwd)
            ));
        }

        let wake_on_exit = args
            .get("wake_on_exit")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let id = format!("term-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let cwd_display = strip_verbatim_prefix(&resolved_cwd);
        let cmd_expr = build_powershell_command_expr(&command);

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
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("Failed to spawn background terminal: {err}"))?;

        let job = match WindowsJobObject::new() {
            Ok(job) => job,
            Err(err) => {
                let _ = child.start_kill();
                return Err(format!("Failed to create Windows Job Object: {err}"));
            }
        };

        #[cfg(windows)]
        if let Some(raw_handle) = child.raw_handle() {
            if let Err(err) = job.assign_process(raw_handle) {
                let _ = child.start_kill();
                return Err(format!("Failed to assign terminal process to job object: {err}"));
            }
        }

        let pid = child.id().unwrap_or(0);
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let stdin = child.stdin.take();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        if let Some(mut stdin_pipe) = stdin {
            tokio::spawn(async move {
                while let Some(bytes) = stdin_rx.recv().await {
                    if stdin_pipe.write_all(&bytes).await.is_err() {
                        break;
                    }
                    if stdin_pipe.flush().await.is_err() {
                        break;
                    }
                }
            });
        }

        let (exit_done_tx, exit_done_rx) = watch::channel(false);
        let created_seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let entry = Arc::new(TerminalEntry {
            id: id.clone(),
            chat_id: chat_id.to_string(),
            turn_seq,
            tool_call_id: tool_call_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            command: command.clone(),
            cwd: cwd_display.clone(),
            pid,
            wake_on_exit,
            started_at: Utc::now().to_rfc3339(),
            created_seq,
            started_instant: Instant::now(),
            job: Mutex::new(Some(job)),
            status_state: Mutex::new(StatusState {
                status: TerminalStatus::Running,
                exit_code: None,
                duration_ms: None,
            }),
            output_state: Mutex::new(OutputBuffer::default()),
            stdin_tx: Mutex::new(Some(stdin_tx)),
            suppressed_wakeup: AtomicBool::new(false),
            exit_done_tx,
            exit_done_rx,
            last_event_ms: AtomicU64::new(0),
            trailing_emit_scheduled: AtomicBool::new(false),
        });

        {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            entries.insert(id.clone(), Arc::clone(&entry));
        }

        let initial_summary = entry.summary();
        (self.on_event)(initial_summary.clone());

        let stdout_handle = stdout.map(|pipe| {
            let entry_ref = Arc::clone(&entry);
            let on_event = Arc::clone(&self.on_event);
            tokio::spawn(read_pipe_to_buffer(pipe, entry_ref, on_event))
        });
        let stderr_handle = stderr.map(|pipe| {
            let entry_ref = Arc::clone(&entry);
            let on_event = Arc::clone(&self.on_event);
            tokio::spawn(read_pipe_to_buffer(pipe, entry_ref, on_event))
        });

        let waiter_entry = Arc::clone(&entry);
        let on_event = Arc::clone(&self.on_event);
        let on_wakeup = Arc::clone(&self.on_wakeup);
        let on_exit = Arc::clone(&self.on_exit);
        tokio::spawn(async move {
            let exit_code = match child.wait().await {
                Ok(status) => status.code().unwrap_or(-1),
                Err(err) => {
                    tracing::warn!(terminal_id = %waiter_entry.id, error = %err, "Failed waiting for background terminal");
                    -1
                }
            };

            let drain = async {
                if let Some(handle) = stdout_handle {
                    let _ = handle.await;
                }
                if let Some(handle) = stderr_handle {
                    let _ = handle.await;
                }
            };
            let _ = tokio::time::timeout(Duration::from_millis(READER_DRAIN_TIMEOUT_MS), drain).await;

            waiter_entry.close_stdin();
            waiter_entry.close_job_handle();
            let duration_ms = elapsed_ms(&waiter_entry.started_instant);

            let should_emit_exit = {
                let mut state = waiter_entry
                    .status_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.status == TerminalStatus::Killed
                    || waiter_entry.suppressed_wakeup.load(Ordering::SeqCst)
                {
                    false
                } else {
                    state.status = TerminalStatus::Exited;
                    state.exit_code = Some(exit_code);
                    state.duration_ms = Some(duration_ms);
                    true
                }
            };

            let _ = waiter_entry.exit_done_tx.send(true);

            if !should_emit_exit {
                return;
            }

            let summary = waiter_entry.summary();
            (on_event)(summary);

            if waiter_entry.wake_on_exit && !waiter_entry.suppressed_wakeup.load(Ordering::SeqCst) {
                let notice = TerminalExitNotice {
                    id: waiter_entry.id.clone(),
                    chat_id: waiter_entry.chat_id.clone(),
                    turn_seq: waiter_entry.turn_seq,
                    tool_call_id: waiter_entry.tool_call_id.clone(),
                    command: waiter_entry.command.clone(),
                    cwd: waiter_entry.cwd.clone(),
                    exit_code,
                    duration_ms,
                    output: waiter_entry.output_tail(WAKEUP_TAIL_BYTES),
                };
                (on_wakeup)(notice);
            } else {
                (on_exit)(
                    waiter_entry.chat_id.clone(),
                    waiter_entry.turn_seq,
                    waiter_entry.tool_call_id.clone(),
                );
            }
        });

        let message = format!(
            "Started background terminal {id}\nPID: {pid}\nWorking directory: {cwd_display}\nwake_on_exit: {wake_on_exit}\nCommand: {command}"
        );
        Ok((initial_summary, message))
    }

    /// Executes `read`, `kill`, `stdin`, or `list` management actions on background terminals.
    pub fn manage_terminal(&self, chat_id: &str, args: &Value) -> Result<String, String> {
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "Missing 'action' argument. Expected one of: read, kill, stdin, list".to_string()
            })?;

        if action == "list" {
            return Ok(self.format_terminal_list(chat_id));
        }

        let terminal_id = args
            .get("terminal_id")
            .and_then(Value::as_str)
            .or_else(|| args.get("id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Missing 'terminal_id' for action '{action}'"))?;

        match action.as_str() {
            "read" => self.read_terminal(terminal_id),
            "kill" => self.kill_terminal_from_tool(terminal_id),
            "stdin" => {
                let input = args
                    .get("input")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Missing 'input' argument for action 'stdin'".to_string())?;
                self.send_stdin_from_tool(terminal_id, input)
            }
            other => Err(format!(
                "Unsupported action '{other}'. Expected one of: read, kill, stdin, list"
            )),
        }
    }

    /// Returns terminal summaries sorted newest first, optionally filtered to a single `chat_id`.
    pub fn list_summaries(&self, chat_id: Option<&str>) -> Vec<TerminalSummaryDto> {
        let mut entries: Vec<Arc<TerminalEntry>> = {
            let guard = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .values()
                .filter(|entry| chat_id.is_none_or(|cid| entry.chat_id == cid))
                .cloned()
                .collect()
        };

        entries.sort_by_key(|b| std::cmp::Reverse(b.created_seq));
        entries.into_iter().map(|entry| entry.summary()).collect()
    }

    /// Returns the summary for a single terminal by `terminal_id`, if it exists.
    pub fn get_terminal_summary(&self, terminal_id: &str) -> Option<TerminalSummaryDto> {
        let entry = {
            let guard = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(terminal_id).cloned()
        };
        entry.map(|e| e.summary())
    }

    /// Kills a running terminal (suppressing exit wakeup) or dismisses an already finished terminal from UI state.
    pub fn kill_or_dismiss_from_ui(&self, id: &str) -> Result<Option<TerminalSummaryDto>, String> {
        enum Action {
            Kill(Arc<TerminalEntry>),
            Dismissed,
        }

        let action = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let Some(entry) = entries.get(id).cloned() else {
                return Err(format!("Terminal '{id}' not found"));
            };

            let mut state = entry
                .status_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.status == TerminalStatus::Running {
                entry.suppressed_wakeup.store(true, Ordering::SeqCst);
                state.status = TerminalStatus::Killed;
                state.duration_ms = Some(elapsed_ms(&entry.started_instant));
                drop(state);
                Action::Kill(entry)
            } else {
                drop(state);
                entries.remove(id);
                Action::Dismissed
            }
        };

        match action {
            Action::Kill(entry) => {
                entry.close_stdin();
                entry.terminate_and_close_job();
                let summary = entry.summary();
                (self.on_event)(summary.clone());
                Ok(Some(summary))
            }
            Action::Dismissed => Ok(None),
        }
    }

    /// Terminates running terminals and removes all terminals belonging to `chat_id` started on `turn_seq >= min_turn_seq`.
    /// Waits briefly for terminated processes to exit so OS file locks are released before file restoration.
    pub async fn kill_and_remove_from_seq(
        &self,
        chat_id: &str,
        min_turn_seq: i64,
    ) -> Vec<(String, i64)> {
        let removed_entries: Vec<Arc<TerminalEntry>> = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let target_ids: Vec<String> = entries
                .iter()
                .filter(|(_, entry)| entry.chat_id == chat_id && entry.turn_seq >= min_turn_seq)
                .map(|(id, _)| id.clone())
                .collect();

            target_ids
                .into_iter()
                .filter_map(|id| entries.remove(&id))
                .collect()
        };

        self.kill_and_wait_entries(removed_entries).await
    }

    /// Terminates running terminals and removes terminals belonging to `chat_id` that were either
    /// started on turns strictly after `min_turn_seq_after` (`turn_seq > min_turn_seq_after`)
    /// or spawned by one of `removed_tool_ids`.
    pub async fn kill_and_remove_for_tool_rewind(
        &self,
        chat_id: &str,
        min_turn_seq_after: i64,
        removed_tool_ids: &HashSet<String>,
    ) -> Vec<(String, i64)> {
        let removed_entries: Vec<Arc<TerminalEntry>> = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let target_ids: Vec<String> = entries
                .iter()
                .filter(|(_, entry)| {
                    if entry.chat_id != chat_id {
                        return false;
                    }
                    entry.turn_seq > min_turn_seq_after
                        || entry
                            .tool_call_id
                            .as_deref()
                            .is_some_and(|tid| removed_tool_ids.contains(tid))
                })
                .map(|(id, _)| id.clone())
                .collect();

            target_ids
                .into_iter()
                .filter_map(|id| entries.remove(&id))
                .collect()
        };

        self.kill_and_wait_entries(removed_entries).await
    }

    async fn kill_and_wait_entries(
        &self,
        removed_entries: Vec<Arc<TerminalEntry>>,
    ) -> Vec<(String, i64)> {
        let mut wait_handles = Vec::new();
        let mut results = Vec::with_capacity(removed_entries.len());

        for entry in removed_entries {
            results.push((entry.id.clone(), entry.turn_seq));
            let mut should_kill = false;
            {
                let mut state = entry
                    .status_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if state.status == TerminalStatus::Running {
                    entry.suppressed_wakeup.store(true, Ordering::SeqCst);
                    state.status = TerminalStatus::Killed;
                    state.duration_ms = Some(elapsed_ms(&entry.started_instant));
                    should_kill = true;
                }
            }
            if should_kill {
                entry.close_stdin();
                entry.terminate_and_close_job();
                wait_handles.push(entry.exit_done_rx.clone());
            }
        }

        for mut rx in wait_handles {
            if !*rx.borrow() {
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    rx.wait_for(|&done| done),
                )
                .await;
            }
        }

        results
    }

    /// Writes `input` (appending a newline if missing) to a running terminal's stdin channel.
    pub fn write_stdin_from_ui(&self, id: &str, input: &str) -> Result<(), String> {
        let entry = self.get_entry(id)?;
        if !entry.is_running() {
            return Err(format!("Terminal '{id}' is not running"));
        }
        let mut bytes = input.as_bytes().to_vec();
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        entry.send_stdin_bytes(bytes)
    }

    fn get_entry(&self, id: &str) -> Result<Arc<TerminalEntry>, String> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(id)
            .cloned()
            .ok_or_else(|| format!("Terminal '{id}' not found"))
    }

    fn read_terminal(&self, id: &str) -> Result<String, String> {
        let entry = self.get_entry(id)?;
        let unread = entry.read_unread();
        let summary = entry.summary();

        let mut header = format!(
            "Terminal: {}\nStatus: {}\nPID: {}",
            summary.id,
            status_label(summary.status),
            summary.pid
        );
        if let Some(code) = summary.exit_code {
            header.push_str(&format!("\nExit code: {code}"));
        }

        if !unread.is_empty() {
            return Ok(format!("{header}\nNew output:\n{unread}"));
        }

        if summary.output_tail.is_empty() {
            Ok(format!("{header}\n(no new output since last read)"))
        } else {
            Ok(format!(
                "{header}\n(no new output since last read)\nCurrent tail:\n{}",
                summary.output_tail
            ))
        }
    }

    fn kill_terminal_from_tool(&self, id: &str) -> Result<String, String> {
        let entry = self.get_entry(id)?;
        entry.suppressed_wakeup.store(true, Ordering::SeqCst);

        let transitioned_to_killed = {
            let mut state = entry
                .status_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.status == TerminalStatus::Running {
                state.status = TerminalStatus::Killed;
                state.duration_ms = Some(elapsed_ms(&entry.started_instant));
                true
            } else {
                false
            }
        };

        if transitioned_to_killed {
            entry.close_stdin();
            entry.terminate_and_close_job();
            let summary = entry.summary();
            (self.on_event)(summary.clone());

            let tail = if summary.output_tail.is_empty() {
                "(no output)".to_string()
            } else {
                summary.output_tail
            };
            return Ok(format!(
                "Killed terminal {} (PID: {}).\nOutput tail:\n{}",
                summary.id, summary.pid, tail
            ));
        }

        let summary = entry.summary();
        let tail = if summary.output_tail.is_empty() {
            "(no output)".to_string()
        } else {
            summary.output_tail
        };
        Ok(format!(
            "Terminal {} was already {}.\nOutput tail:\n{}",
            summary.id,
            status_label(summary.status),
            tail
        ))
    }

    /// Permanently kills (if still running) and removes a background terminal from memory, returning `(terminal_id, message)`.
    pub fn delete_terminal_from_tool(&self, args: &Value) -> Result<(String, String), String> {
        let id = args
            .get("terminal_id")
            .and_then(Value::as_str)
            .or_else(|| args.get("id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Missing 'terminal_id' argument for Delete_Terminal".to_string())?;

        let entry = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            entries
                .remove(id)
                .ok_or_else(|| format!("Terminal '{id}' not found"))?
        };

        entry.suppressed_wakeup.store(true, Ordering::SeqCst);

        let (prev_status, was_running) = {
            let mut state = entry
                .status_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let prev = state.status;
            if prev == TerminalStatus::Running {
                state.status = TerminalStatus::Killed;
                state.duration_ms = Some(elapsed_ms(&entry.started_instant));
                (prev, true)
            } else {
                (prev, false)
            }
        };

        entry.close_stdin();
        if was_running {
            entry.terminate_and_close_job();
        } else {
            entry.close_job_handle();
        }

        let pid = entry.pid;
        let term_id = entry.id.clone();
        drop(entry);

        Ok((
            term_id.clone(),
            format!(
                "Deleted terminal {} (PID: {}, previous status: {}); process terminated and memory freed.",
                term_id,
                pid,
                status_label(prev_status)
            ),
        ))
    }

    fn send_stdin_from_tool(&self, id: &str, input: &str) -> Result<String, String> {
        let entry = self.get_entry(id)?;
        if !entry.is_running() {
            return Err(format!("Terminal '{id}' is not running"));
        }
        let mut bytes = input.as_bytes().to_vec();
        if !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        let len = bytes.len();
        entry.send_stdin_bytes(bytes)?;
        Ok(format!("Sent {len} bytes to stdin of terminal {id}"))
    }

    fn format_terminal_list(&self, current_chat_id: &str) -> String {
        let summaries = self.list_summaries(None);
        if summaries.is_empty() {
            return "No active or recorded background terminals.".to_string();
        }

        let mut own_lines = Vec::new();
        let mut other_lines = Vec::new();
        for item in summaries {
            let exit_part = item
                .exit_code
                .map(|c| format!(", exit_code={c}"))
                .unwrap_or_default();
            let line = format!(
                "- {} [{}] pid={}{}, wake_on_exit={}, cwd={}, cmd={}",
                item.id,
                status_label(item.status),
                item.pid,
                exit_part,
                item.wake_on_exit,
                item.cwd,
                collapse_single_line(&item.command, 120)
            );
            if item.chat_id == current_chat_id {
                own_lines.push(line);
            } else {
                other_lines.push(format!("{line} (chat={})", item.chat_id));
            }
        }

        let mut sections = Vec::new();
        if own_lines.is_empty() {
            sections.push("Current chat terminals:\n(none)".to_string());
        } else {
            sections.push(format!("Current chat terminals:\n{}", own_lines.join("\n")));
        }

        if !other_lines.is_empty() {
            sections.push(format!("Other chat terminals:\n{}", other_lines.join("\n")));
        }

        sections.join("\n\n")
    }
}

async fn read_pipe_to_buffer<R: AsyncRead + Unpin>(
    mut reader: R,
    entry: Arc<TerminalEntry>,
    on_event: EventCallback,
) {
    let mut buf = [0u8; READ_CHUNK_BYTES];
    let mut pending: Vec<u8> = Vec::new();
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                pending.extend_from_slice(&buf[..n]);
                let decoded = decode_valid_utf8_prefix(&mut pending);
                if !decoded.is_empty() {
                    entry.append_output(&decoded);
                    schedule_throttled_event(&entry, &on_event);
                }
            }
            Err(err) => {
                tracing::debug!(
                    terminal_id = %entry.id,
                    error = %err,
                    "Terminal pipe read ended with error"
                );
                break;
            }
        }
    }

    if !pending.is_empty() {
        let remainder = String::from_utf8_lossy(&pending).into_owned();
        entry.append_output(&remainder);
        schedule_throttled_event(&entry, &on_event);
    }
}

fn decode_valid_utf8_prefix(pending: &mut Vec<u8>) -> String {
    let mut out = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                out.push_str(valid);
                pending.clear();
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    if let Ok(valid) = std::str::from_utf8(&pending[..valid_up_to]) {
                        out.push_str(valid);
                    }
                    pending.drain(..valid_up_to);
                }
                if let Some(error_len) = err.error_len() {
                    out.push('\u{FFFD}');
                    let skip = error_len.min(pending.len());
                    pending.drain(..skip);
                    if pending.is_empty() {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }
    out
}

fn schedule_throttled_event(entry: &Arc<TerminalEntry>, on_event: &EventCallback) {
    let elapsed = elapsed_ms(&entry.started_instant);
    let last = entry.last_event_ms.load(Ordering::Relaxed);

    if elapsed.saturating_sub(last) >= EVENT_THROTTLE_MS {
        entry.last_event_ms.store(elapsed, Ordering::Relaxed);
        if entry.is_running() {
            (on_event)(entry.summary());
        }
        return;
    }

    if entry
        .trailing_emit_scheduled
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        let delay = EVENT_THROTTLE_MS
            .saturating_sub(elapsed.saturating_sub(last))
            .max(10);
        let entry_ref = Arc::clone(entry);
        let on_event = Arc::clone(on_event);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            entry_ref
                .trailing_emit_scheduled
                .store(false, Ordering::Release);
            if entry_ref.is_running() {
                entry_ref
                    .last_event_ms
                    .store(elapsed_ms(&entry_ref.started_instant), Ordering::Relaxed);
                (on_event)(entry_ref.summary());
            }
        });
    }
}

fn utf8_tail(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_string()
}

fn elapsed_ms(started: &Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn status_label(status: TerminalStatus) -> &'static str {
    match status {
        TerminalStatus::Running => "running",
        TerminalStatus::Exited => "exited",
        TerminalStatus::Killed => "killed",
    }
}

fn collapse_single_line(s: &str, max_chars: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::sync::mpsc as tokio_mpsc;

    #[test]
    fn output_buffer_trims_front_on_utf8_boundaries_and_adjusts_read_offset() {
        let mut buf = OutputBuffer::default();
        // Multi-byte Cyrillic string repeated beyond MAX_STORED_BYTES.
        let chunk = "Привет_мир_".repeat(16_000);
        buf.append_str(&chunk);
        assert!(buf.text.len() <= MAX_STORED_BYTES);
        assert_eq!(buf.read_offset, 0);

        let first = buf.read_unread();
        assert_eq!(first.len(), buf.text.len());
        assert_eq!(buf.read_offset, buf.text.len());
        assert_eq!(buf.read_unread(), "");

        buf.append_str("новая_строка");
        assert!(buf.text.len() <= MAX_STORED_BYTES);
        let delta = buf.read_unread();
        assert_eq!(delta, "новая_строка");
    }

    #[test]
    fn decode_valid_utf8_prefix_handles_split_multibyte_sequences() {
        let full = "Тест".as_bytes();
        // Split inside the first 2-byte Cyrillic character.
        let mut pending = vec![full[0]];
        assert_eq!(decode_valid_utf8_prefix(&mut pending), "");
        assert_eq!(pending.len(), 1);

        pending.extend_from_slice(&full[1..]);
        assert_eq!(decode_valid_utf8_prefix(&mut pending), "Тест");
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn start_and_natural_exit_triggers_on_wakeup_with_complete_stdout() {
        let (event_tx, mut event_rx) = tokio_mpsc::unbounded_channel::<TerminalSummaryDto>();
        let (wakeup_tx, mut wakeup_rx) = tokio_mpsc::unbounded_channel::<TerminalExitNotice>();

        let manager = TerminalManager::new(
            Arc::new(move |summary| {
                let _ = event_tx.send(summary);
            }),
            Arc::new(move |notice| {
                let _ = wakeup_tx.send(notice);
            }),
            Arc::new(|_, _, _| {}),
        );

        let cwd = std::env::temp_dir();
        let (summary, message) = manager
            .start_terminal(
                "chat-wakeup",
                1,
                &cwd,
                &json!({
                    "command": "Write-Output 'LINE_ONE'; Start-Sleep -Milliseconds 120; Write-Output 'LINE_TWO_FINAL'",
                    "wake_on_exit": true
                }),
            )
            .expect("start_terminal succeeds");

        assert!(summary.id.starts_with("term-"));
        assert_eq!(summary.status, TerminalStatus::Running);
        assert!(message.contains(&summary.id));

        let notice = tokio::time::timeout(Duration::from_secs(10), wakeup_rx.recv())
            .await
            .expect("wakeup arrives within timeout")
            .expect("wakeup channel open");

        assert_eq!(notice.id, summary.id);
        assert_eq!(notice.chat_id, "chat-wakeup");
        assert_eq!(notice.exit_code, 0);
        assert!(notice.output.contains("LINE_ONE"));
        assert!(notice.output.contains("LINE_TWO_FINAL"));

        let mut saw_exited = false;
        while let Ok(ev) = event_rx.try_recv() {
            if ev.id == summary.id && ev.status == TerminalStatus::Exited {
                saw_exited = true;
            }
        }
        assert!(saw_exited);
    }

    #[tokio::test]
    async fn kill_or_dismiss_from_ui_kills_process_and_suppresses_on_wakeup() {
        let (event_tx, _event_rx) = tokio_mpsc::unbounded_channel::<TerminalSummaryDto>();
        let (wakeup_tx, mut wakeup_rx) = tokio_mpsc::unbounded_channel::<TerminalExitNotice>();

        let manager = TerminalManager::new(
            Arc::new(move |summary| {
                let _ = event_tx.send(summary);
            }),
            Arc::new(move |notice| {
                let _ = wakeup_tx.send(notice);
            }),
            Arc::new(|_, _, _| {}),
        );

        let cwd = std::env::temp_dir();
        let (summary, _) = manager
            .start_terminal(
                "chat-kill",
                1,
                &cwd,
                &json!({
                    "command": "Write-Output 'RUNNING_NOW'; Start-Sleep -Seconds 30",
                    "wake_on_exit": true
                }),
            )
            .expect("start_terminal succeeds");

        let killed = manager
            .kill_or_dismiss_from_ui(&summary.id)
            .expect("kill succeeds")
            .expect("running terminal returns updated summary");
        assert_eq!(killed.status, TerminalStatus::Killed);

        // Wait briefly to confirm suppressed wakeup never fires.
        let wakeup = tokio::time::timeout(Duration::from_millis(500), wakeup_rx.recv()).await;
        assert!(wakeup.is_err(), "wakeup must be suppressed on manual kill");

        // Second call on already-killed terminal dismisses it and returns Ok(None).
        let dismissed = manager
            .kill_or_dismiss_from_ui(&summary.id)
            .expect("dismiss succeeds");
        assert!(dismissed.is_none());
        assert!(manager.list_summaries(None).is_empty());
    }

    #[tokio::test]
    async fn manage_terminal_read_returns_incremental_output() {
        let (event_tx, _event_rx) = tokio_mpsc::unbounded_channel::<TerminalSummaryDto>();
        let (wakeup_tx, _wakeup_rx) = tokio_mpsc::unbounded_channel::<TerminalExitNotice>();

        let manager = TerminalManager::new(
            Arc::new(move |summary| {
                let _ = event_tx.send(summary);
            }),
            Arc::new(move |notice| {
                let _ = wakeup_tx.send(notice);
            }),
            Arc::new(|_, _, _| {}),
        );

        let cwd = std::env::temp_dir();
        let (summary, _) = manager
            .start_terminal(
                "chat-read",
                1,
                &cwd,
                &json!({
                    "command": "Write-Output 'FIRST_BATCH'; [Console]::Out.Flush(); $line = [Console]::ReadLine(); Write-Output \"SECOND_BATCH:$line\"",
                    "wake_on_exit": false
                }),
            )
            .expect("start_terminal succeeds");

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if manager
                .list_summaries(Some("chat-read"))
                .iter()
                .any(|s| s.id == summary.id && s.output_tail.contains("FIRST_BATCH"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let first_read = manager
            .manage_terminal(
                "chat-read",
                &json!({
                    "action": "read",
                    "terminal_id": summary.id
                }),
            )
            .expect("first read succeeds");
        assert!(
            first_read.contains("FIRST_BATCH"),
            "expected FIRST_BATCH in initial read: {first_read}"
        );

        // Immediate second read with no new output reports no new output.
        let empty_read = manager
            .manage_terminal(
                "chat-read",
                &json!({
                    "action": "read",
                    "id": summary.id
                }),
            )
            .expect("second read succeeds");
        assert!(empty_read.contains("(no new output since last read)"));

        // Send stdin to trigger the second batch.
        manager
            .manage_terminal(
                "chat-read",
                &json!({
                    "action": "stdin",
                    "terminal_id": summary.id,
                    "input": "PING_OK"
                }),
            )
            .expect("stdin succeeds");

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if manager
                .list_summaries(Some("chat-read"))
                .iter()
                .any(|s| s.id == summary.id && s.output_tail.contains("SECOND_BATCH:PING_OK"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let second_read = manager
            .manage_terminal(
                "chat-read",
                &json!({
                    "action": "read",
                    "terminal_id": summary.id
                }),
            )
            .expect("third read succeeds");
        assert!(
            second_read.contains("SECOND_BATCH:PING_OK"),
            "expected SECOND_BATCH:PING_OK in incremental read: {second_read}"
        );
        assert!(
            !second_read.contains("FIRST_BATCH"),
            "incremental read must not repeat FIRST_BATCH: {second_read}"
        );
    }

    #[tokio::test]
    async fn kill_and_remove_from_seq_keeps_earlier_turns_and_stops_later() {
        let (event_tx, _event_rx) = tokio_mpsc::unbounded_channel::<TerminalSummaryDto>();
        let (wakeup_tx, mut wakeup_rx) = tokio_mpsc::unbounded_channel::<TerminalExitNotice>();

        let manager = TerminalManager::new(
            Arc::new(move |summary| {
                let _ = event_tx.send(summary);
            }),
            Arc::new(move |notice| {
                let _ = wakeup_tx.send(notice);
            }),
            Arc::new(|_, _, _| {}),
        );

        let cwd = std::env::temp_dir();
        let (early, _) = manager
            .start_terminal(
                "chat-rewind-term",
                1,
                &cwd,
                &json!({ "command": "Start-Sleep -Seconds 20", "wake_on_exit": true }),
            )
            .expect("start early terminal");

        let (later, _) = manager
            .start_terminal(
                "chat-rewind-term",
                3,
                &cwd,
                &json!({ "command": "Start-Sleep -Seconds 20", "wake_on_exit": true }),
            )
            .expect("start later terminal");

        let removed = manager.kill_and_remove_from_seq("chat-rewind-term", 3).await;
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0], (later.id.clone(), 3));

        let remaining = manager.list_summaries(Some("chat-rewind-term"));
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, early.id);
        assert_eq!(remaining[0].status, TerminalStatus::Running);

        let wakeup = tokio::time::timeout(Duration::from_millis(300), wakeup_rx.recv()).await;
        assert!(wakeup.is_err(), "rewound terminal must not emit wakeup");

        let _ = manager.kill_and_remove_from_seq("chat-rewind-term", 1).await;
        assert!(manager.list_summaries(Some("chat-rewind-term")).is_empty());
    }

    #[tokio::test]
    async fn natural_exit_closes_job_handle_while_retaining_logs_and_summary() {
        let (event_tx, _event_rx) = tokio_mpsc::unbounded_channel::<TerminalSummaryDto>();
        let (wakeup_tx, mut wakeup_rx) = tokio_mpsc::unbounded_channel::<TerminalExitNotice>();

        let manager = TerminalManager::new(
            Arc::new(move |summary| {
                let _ = event_tx.send(summary);
            }),
            Arc::new(move |notice| {
                let _ = wakeup_tx.send(notice);
            }),
            Arc::new(|_, _, _| {}),
        );

        let cwd = std::env::temp_dir();
        let (summary, _) = manager
            .start_terminal(
                "chat-job-release",
                1,
                &cwd,
                &json!({
                    "command": "Write-Output 'RETAINED_AFTER_JOB_CLOSE'",
                    "wake_on_exit": true
                }),
            )
            .expect("start_terminal succeeds");

        let notice = tokio::time::timeout(Duration::from_secs(10), wakeup_rx.recv())
            .await
            .expect("wakeup arrives within timeout")
            .expect("wakeup channel open");
        assert_eq!(notice.id, summary.id);
        assert_eq!(notice.exit_code, 0);

        let entry = manager
            .get_entry(&summary.id)
            .expect("exited terminal entry remains in manager");
        assert!(
            entry
                .job
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_none(),
            "WindowsJobObject handle must be released after natural exit"
        );

        let summaries = manager.list_summaries(Some("chat-job-release"));
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, summary.id);
        assert_eq!(summaries[0].status, TerminalStatus::Exited);
        assert_eq!(summaries[0].exit_code, Some(0));
        assert!(summaries[0].output_tail.contains("RETAINED_AFTER_JOB_CLOSE"));

        let read_out = manager
            .read_terminal(&summary.id)
            .expect("read_terminal still works on exited terminal");
        assert!(read_out.contains("Status: exited"));
        assert!(read_out.contains("RETAINED_AFTER_JOB_CLOSE"));
    }

    #[tokio::test]
    async fn delete_terminal_from_tool_kills_running_and_purges_exited_entries() {
        let wakeup_fired = Arc::new(AtomicBool::new(false));
        let wakeup_flag = Arc::clone(&wakeup_fired);
        let manager = TerminalManager::new(
            Arc::new(|_| {}),
            Arc::new(move |_| {
                wakeup_flag.store(true, Ordering::SeqCst);
            }),
            Arc::new(|_, _, _| {}),
        );

        let cwd = std::env::temp_dir();
        let (running_summary, _) = manager
            .start_terminal(
                "chat-del-term",
                1,
                &cwd,
                &serde_json::json!({
                    "command": "Start-Sleep -Seconds 30",
                    "wake_on_exit": true
                }),
            )
            .expect("start running terminal");

        let (del_id, del_msg) = manager
            .delete_terminal_from_tool(&serde_json::json!({ "terminal_id": running_summary.id }))
            .expect("delete running terminal");
        assert_eq!(del_id, running_summary.id);
        assert!(del_msg.contains("previous status: running"));
        assert!(manager.list_summaries(Some("chat-del-term")).is_empty());
        assert!(manager.read_terminal(&running_summary.id).is_err());

        let (exited_summary, _) = manager
            .start_terminal(
                "chat-del-term",
                2,
                &cwd,
                &serde_json::json!({
                    "command": "Write-Output 'DONE_NOW'",
                    "wake_on_exit": false
                }),
            )
            .expect("start fast terminal");

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let list = manager.list_summaries(Some("chat-del-term"));
            if list.first().is_some_and(|s| s.status == TerminalStatus::Exited) {
                break;
            }
            assert!(Instant::now() < deadline, "fast terminal did not exit in time");
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let (_, del_exited_msg) = manager
            .delete_terminal_from_tool(&serde_json::json!({ "terminal_id": exited_summary.id }))
            .expect("delete exited terminal");
        assert!(del_exited_msg.contains("previous status: exited"));
        assert!(manager.list_summaries(Some("chat-del-term")).is_empty());
        assert!(manager.read_terminal(&exited_summary.id).is_err());
        assert!(!wakeup_fired.load(Ordering::SeqCst));
    }
}
