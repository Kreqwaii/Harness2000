use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{oneshot, watch};

use crate::models::{ApprovalDecision, GlobalEvent, PendingApprovalInfo};
use crate::tools::job_object::{resolve_tool_path, strip_verbatim_prefix};
use crate::tools::terminal::TerminalManager;

static NEXT_APPROVAL_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct PendingApproval {
    id: u64,
    info: PendingApprovalInfo,
    sender: oneshot::Sender<ApprovalDecision>,
}

#[derive(Debug, Clone, Default)]
pub struct ApprovalRegistry {
    inner: Arc<Mutex<HashMap<(String, String), PendingApproval>>>,
}

impl ApprovalRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        info: PendingApprovalInfo,
    ) -> (oneshot::Receiver<ApprovalDecision>, PendingApprovalGuard) {
        let id = NEXT_APPROVAL_ID.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = oneshot::channel();
        let key = (info.chat_id.clone(), info.tool_call_id.clone());

        {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(key.clone(), PendingApproval { id, info, sender });
        }

        let guard = PendingApprovalGuard {
            registry: self.clone(),
            key,
            id,
            active: true,
        };

        (receiver, guard)
    }

    fn remove_if_matching(&self, key: &(String, String), id: u64) {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get(key) {
            if entry.id == id {
                map.remove(key);
            }
        }
    }

    pub fn resolve(
        &self,
        chat_id: &str,
        tool_call_id: &str,
        decision: ApprovalDecision,
    ) -> Result<PendingApprovalInfo, String> {
        let pending = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&(chat_id.to_string(), tool_call_id.to_string()))
        };

        let Some(pending) = pending else {
            return Err("No pending terminal approval for this tool call".to_string());
        };

        let info = pending.info;
        if pending.sender.send(decision).is_err() {
            return Err("No pending terminal approval for this tool call".to_string());
        }

        Ok(info)
    }

    pub fn cancel_chat(&self, chat_id: &str) -> Vec<PendingApprovalInfo> {
        let mut removed: Vec<(u64, PendingApprovalInfo)> = {
            let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<(String, String)> = map
                .keys()
                .filter(|(c, _)| c == chat_id)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|k| map.remove(&k))
                .map(|entry| (entry.id, entry.info))
                .collect()
        };

        removed.sort_by_key(|(id, _)| *id);
        removed.into_iter().map(|(_, info)| info).collect()
    }

    pub fn list_for_chat(&self, chat_id: &str) -> Vec<PendingApprovalInfo> {
        let mut items: Vec<(u64, PendingApprovalInfo)> = {
            let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            map.iter()
                .filter(|((c, _), _)| c == chat_id)
                .map(|(_, entry)| (entry.id, entry.info.clone()))
                .collect()
        };

        items.sort_by_key(|(id, _)| *id);
        items.into_iter().map(|(_, info)| info).collect()
    }

    #[allow(dead_code)]
    pub fn has_pending(&self, chat_id: &str, tool_call_id: &str) -> bool {
        let map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        map.contains_key(&(chat_id.to_string(), tool_call_id.to_string()))
    }
}

pub struct PendingApprovalGuard {
    registry: ApprovalRegistry,
    key: (String, String),
    id: u64,
    active: bool,
}

impl PendingApprovalGuard {
    pub fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingApprovalGuard {
    fn drop(&mut self) {
        if self.active {
            self.registry.remove_if_matching(&self.key, self.id);
        }
    }
}

fn resolve_display_cwd(args: &Value, default_cwd: &Path) -> String {
    let resolved = args
        .get("cwd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| resolve_tool_path(default_cwd, raw))
        .unwrap_or_else(|| default_cwd.to_path_buf());
    strip_verbatim_prefix(&resolved)
}

pub fn build_terminal_approval_info(
    chat_id: &str,
    tool_call_id: &str,
    tool_name: &str,
    args: &Value,
    default_cwd: &Path,
    terminals: &TerminalManager,
) -> Result<Option<PendingApprovalInfo>, String> {
    match tool_name {
        "Powershell" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Missing required 'command' parameter".to_string())?
                .to_string();
            let detached = args.get("detached").and_then(Value::as_bool) == Some(true);
            let cwd = Some(resolve_display_cwd(args, default_cwd));
            let action = if detached {
                "powershell_detached"
            } else {
                "powershell"
            }
            .to_string();

            Ok(Some(PendingApprovalInfo {
                chat_id: chat_id.to_string(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                action,
                command,
                cwd,
                terminal_id: None,
                input: None,
                detached,
                wake_on_exit: false,
            }))
        }
        "Background_Terminal" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Missing required 'command' parameter".to_string())?
                .to_string();
            let wake_on_exit = args
                .get("wake_on_exit")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let cwd = Some(resolve_display_cwd(args, default_cwd));

            Ok(Some(PendingApprovalInfo {
                chat_id: chat_id.to_string(),
                tool_call_id: tool_call_id.to_string(),
                tool_name: tool_name.to_string(),
                action: "background_terminal".to_string(),
                command,
                cwd,
                terminal_id: None,
                input: None,
                detached: false,
                wake_on_exit,
            }))
        }
        "Manage_Terminal" => {
            let action = args
                .get("action")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());

            match action.as_deref() {
                Some("read") | Some("list") => Ok(None),
                Some("stdin") => {
                    let terminal_id = args
                        .get("terminal_id")
                        .and_then(Value::as_str)
                        .or_else(|| args.get("id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            "Missing required 'terminal_id' parameter for action 'stdin'"
                                .to_string()
                        })?
                        .to_string();
                    let input = args
                        .get("input")
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            "Missing required 'input' parameter for action 'stdin'".to_string()
                        })?
                        .to_string();

                    let (command, cwd) = match terminals.get_terminal_summary(&terminal_id) {
                        Some(summary) => (summary.command, Some(summary.cwd)),
                        None => (format!("Terminal {terminal_id}"), None),
                    };

                    Ok(Some(PendingApprovalInfo {
                        chat_id: chat_id.to_string(),
                        tool_call_id: tool_call_id.to_string(),
                        tool_name: tool_name.to_string(),
                        action: "terminal_stdin".to_string(),
                        command,
                        cwd,
                        terminal_id: Some(terminal_id),
                        input: Some(input),
                        detached: false,
                        wake_on_exit: false,
                    }))
                }
                Some("kill") => {
                    let terminal_id = args
                        .get("terminal_id")
                        .and_then(Value::as_str)
                        .or_else(|| args.get("id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            "Missing required 'terminal_id' parameter for action 'kill'".to_string()
                        })?
                        .to_string();

                    let (command, cwd) = match terminals.get_terminal_summary(&terminal_id) {
                        Some(summary) => (summary.command, Some(summary.cwd)),
                        None => (format!("Terminal {terminal_id}"), None),
                    };

                    Ok(Some(PendingApprovalInfo {
                        chat_id: chat_id.to_string(),
                        tool_call_id: tool_call_id.to_string(),
                        tool_name: tool_name.to_string(),
                        action: "terminal_kill".to_string(),
                        command,
                        cwd,
                        terminal_id: Some(terminal_id),
                        input: None,
                        detached: false,
                        wake_on_exit: false,
                    }))
                }
                _ => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

async fn wait_until_true(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    // Keep branch pending if the sender is dropped so normal execution is not cancelled/steered.
    std::future::pending::<()>().await;
}

pub async fn await_terminal_approval(
    state: &crate::state::AppState,
    info: PendingApprovalInfo,
    mut cancel_rx: watch::Receiver<bool>,
    mut steer_rx: watch::Receiver<bool>,
) -> Result<ApprovalDecision, String> {
    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }
    if *steer_rx.borrow() {
        return Err("[Command denied: user sent a new message]".to_string());
    }

    let (rx, mut guard) = state.approvals.register(info.clone());

    state.broadcast_event(GlobalEvent::ToolApprovalRequired {
        chat_id: info.chat_id.clone(),
        approval: info.clone(),
    });

    let (decision_str, res) = tokio::select! {
        biased;
        _ = wait_until_true(&mut cancel_rx) => (
            "cancelled",
            Err("[Stopped by user]".to_string()),
        ),
        _ = wait_until_true(&mut steer_rx) => (
            "cancelled",
            Err("[Command denied: user sent a new message]".to_string()),
        ),
        recv = rx => match recv {
            Ok(decision) => {
                guard.disarm();
                (decision.as_str(), Ok(decision))
            }
            Err(_) => (
                "cancelled",
                Err("[Approval cancelled]".to_string()),
            ),
        }
    };

    // Ensure the pending entry is removed before broadcasting ToolApprovalResolved.
    drop(guard);

    state.touch_turn_activity(&info.chat_id);
    state.broadcast_event(GlobalEvent::ToolApprovalResolved {
        chat_id: info.chat_id,
        tool_call_id: info.tool_call_id,
        decision: decision_str.to_string(),
    });

    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn sample_info(chat_id: &str, tool_call_id: &str, command: &str) -> PendingApprovalInfo {
        PendingApprovalInfo {
            chat_id: chat_id.to_string(),
            tool_call_id: tool_call_id.to_string(),
            tool_name: "Powershell".to_string(),
            action: "powershell".to_string(),
            command: command.to_string(),
            cwd: Some("C:\\repo".to_string()),
            terminal_id: None,
            input: None,
            detached: false,
            wake_on_exit: false,
        }
    }

    fn dummy_terminal_manager() -> TerminalManager {
        TerminalManager::new(
            Arc::new(|_| {}),
            Arc::new(|_| {}),
            Arc::new(|_, _, _| {}),
        )
    }

    #[tokio::test]
    async fn register_and_resolve_approve_and_deny() {
        let registry = ApprovalRegistry::new();

        // Approve
        let info_a = sample_info("chat-1", "call-1", "echo hi");
        let (rx_a, mut guard_a) = registry.register(info_a.clone());
        assert!(registry.has_pending("chat-1", "call-1"));

        let resolved_a = registry
            .resolve("chat-1", "call-1", ApprovalDecision::Approve)
            .expect("approve should succeed");
        assert_eq!(resolved_a.tool_call_id, "call-1");
        assert_eq!(resolved_a.command, "echo hi");
        assert!(!registry.has_pending("chat-1", "call-1"));
        assert_eq!(rx_a.await.unwrap(), ApprovalDecision::Approve);
        guard_a.disarm();

        // Deny
        let info_b = sample_info("chat-1", "call-2", "rm -rf /");
        let (rx_b, mut guard_b) = registry.register(info_b.clone());
        let resolved_b = registry
            .resolve("chat-1", "call-2", ApprovalDecision::Deny)
            .expect("deny should succeed");
        assert_eq!(resolved_b.tool_call_id, "call-2");
        assert_eq!(rx_b.await.unwrap(), ApprovalDecision::Deny);
        guard_b.disarm();

        // Missing returns error
        let err = registry
            .resolve("chat-1", "missing", ApprovalDecision::Approve)
            .unwrap_err();
        assert_eq!(err, "No pending terminal approval for this tool call");
    }

    #[tokio::test]
    async fn register_overwrites_existing_key_and_drops_old_sender() {
        let registry = ApprovalRegistry::new();

        let (rx_old, _guard_old) = registry.register(sample_info("chat-1", "call-dup", "old cmd"));
        let (rx_new, mut guard_new) =
            registry.register(sample_info("chat-1", "call-dup", "new cmd"));

        // Old receiver is closed because old sender was dropped on overwrite.
        assert!(rx_old.await.is_err());

        // Dropping _guard_old must NOT remove the newer entry (different registration id).
        drop(_guard_old);
        assert!(registry.has_pending("chat-1", "call-dup"));

        let resolved = registry
            .resolve("chat-1", "call-dup", ApprovalDecision::Approve)
            .expect("resolve new entry");
        assert_eq!(resolved.command, "new cmd");
        assert_eq!(rx_new.await.unwrap(), ApprovalDecision::Approve);
        guard_new.disarm();
    }

    #[tokio::test]
    async fn cancel_chat_removes_only_matching_chat_and_drops_senders() {
        let registry = ApprovalRegistry::new();

        let (rx1, _g1) = registry.register(sample_info("chat-a", "call-1", "cmd 1"));
        let (rx2, _g2) = registry.register(sample_info("chat-a", "call-2", "cmd 2"));
        let (rx3, mut g3) = registry.register(sample_info("chat-b", "call-1", "cmd 3"));

        let cancelled = registry.cancel_chat("chat-a");
        assert_eq!(cancelled.len(), 2);
        assert_eq!(cancelled[0].tool_call_id, "call-1");
        assert_eq!(cancelled[1].tool_call_id, "call-2");

        assert!(rx1.await.is_err());
        assert!(rx2.await.is_err());
        assert!(!registry.has_pending("chat-a", "call-1"));
        assert!(!registry.has_pending("chat-a", "call-2"));
        assert!(registry.has_pending("chat-b", "call-1"));

        registry
            .resolve("chat-b", "call-1", ApprovalDecision::Approve)
            .expect("chat-b still pending");
        assert_eq!(rx3.await.unwrap(), ApprovalDecision::Approve);
        g3.disarm();
    }

    #[test]
    fn list_for_chat_returns_items_in_registration_order() {
        let registry = ApprovalRegistry::new();

        let (_r1, _g1) = registry.register(sample_info("chat-order", "call-z", "first"));
        let (_r2, _g2) = registry.register(sample_info("chat-other", "call-x", "other"));
        let (_r3, _g3) = registry.register(sample_info("chat-order", "call-a", "second"));
        let (_r4, _g4) = registry.register(sample_info("chat-order", "call-m", "third"));

        let listed = registry.list_for_chat("chat-order");
        let ids: Vec<&str> = listed.iter().map(|i| i.tool_call_id.as_str()).collect();
        assert_eq!(ids, vec!["call-z", "call-a", "call-m"]);
    }

    #[test]
    fn guard_drop_cleans_up_pending_entry() {
        let registry = ApprovalRegistry::new();

        {
            let (_rx, _guard) = registry.register(sample_info("chat-drop", "call-drop", "cmd"));
            assert!(registry.has_pending("chat-drop", "call-drop"));
        }

        assert!(!registry.has_pending("chat-drop", "call-drop"));
        assert!(registry.list_for_chat("chat-drop").is_empty());
    }

    #[test]
    fn build_terminal_approval_info_covers_all_actions_and_validations() {
        let terminals = dummy_terminal_manager();
        let default_cwd = PathBuf::from(r"C:\workspace\project");

        // 1. Powershell (normal)
        let ps = build_terminal_approval_info(
            "c1",
            "t1",
            "Powershell",
            &json!({ "command": "  Get-ChildItem  " }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .expect("should require approval");
        assert_eq!(ps.action, "powershell");
        assert_eq!(ps.command, "Get-ChildItem");
        assert_eq!(ps.cwd.as_deref(), Some(r"C:\workspace\project"));
        assert!(!ps.detached);
        assert!(!ps.wake_on_exit);
        assert!(ps.terminal_id.is_none());
        assert!(ps.input.is_none());

        // 2. Powershell (detached + custom relative cwd)
        let ps_det = build_terminal_approval_info(
            "c1",
            "t2",
            "Powershell",
            &json!({ "command": "notepad.exe", "detached": true, "cwd": "sub" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .expect("should require approval");
        assert_eq!(ps_det.action, "powershell_detached");
        assert_eq!(ps_det.command, "notepad.exe");
        assert!(ps_det.detached);
        assert!(ps_det.cwd.as_deref().unwrap().ends_with("sub"));

        // 3. Background_Terminal (default wake_on_exit = true, and explicit false)
        let bg_default = build_terminal_approval_info(
            "c1",
            "t3",
            "Background_Terminal",
            &json!({ "command": "cargo test" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .expect("should require approval");
        assert_eq!(bg_default.action, "background_terminal");
        assert_eq!(bg_default.command, "cargo test");
        assert!(bg_default.wake_on_exit);
        assert!(!bg_default.detached);

        let bg_nowake = build_terminal_approval_info(
            "c1",
            "t4",
            "Background_Terminal",
            &json!({ "command": "npm run dev", "wake_on_exit": false }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .expect("should require approval");
        assert!(!bg_nowake.wake_on_exit);

        // 4. Manage_Terminal: read and list return None
        assert!(build_terminal_approval_info(
            "c1",
            "t5",
            "Manage_Terminal",
            &json!({ "action": "read", "terminal_id": "term-1" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .is_none());

        assert!(build_terminal_approval_info(
            "c1",
            "t6",
            "Manage_Terminal",
            &json!({ "action": "LIST" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .is_none());

        // 5. Manage_Terminal: stdin (fallback when terminal not found, supports `id` alias)
        let stdin_info = build_terminal_approval_info(
            "c1",
            "t7",
            "Manage_Terminal",
            &json!({ "action": "stdin", "id": "term-42", "input": "y\n" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .expect("stdin should require approval");
        assert_eq!(stdin_info.action, "terminal_stdin");
        assert_eq!(stdin_info.command, "Terminal term-42");
        assert!(stdin_info.cwd.is_none());
        assert_eq!(stdin_info.terminal_id.as_deref(), Some("term-42"));
        assert_eq!(stdin_info.input.as_deref(), Some("y\n"));

        // 6. Manage_Terminal: kill (fallback when terminal not found)
        let kill_info = build_terminal_approval_info(
            "c1",
            "t8",
            "Manage_Terminal",
            &json!({ "action": "kill", "terminal_id": "term-99" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .expect("kill should require approval");
        assert_eq!(kill_info.action, "terminal_kill");
        assert_eq!(kill_info.command, "Terminal term-99");
        assert!(kill_info.cwd.is_none());
        assert_eq!(kill_info.terminal_id.as_deref(), Some("term-99"));
        assert!(kill_info.input.is_none());

        // 7. Unknown Manage_Terminal action or unrelated tool -> None
        assert!(build_terminal_approval_info(
            "c1",
            "t9",
            "Manage_Terminal",
            &json!({ "action": "bogus" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .is_none());

        assert!(build_terminal_approval_info(
            "c1",
            "t10",
            "Read_File",
            &json!({ "path": "Cargo.toml" }),
            &default_cwd,
            &terminals,
        )
        .unwrap()
        .is_none());

        // 8. Validation errors
        assert!(build_terminal_approval_info(
            "c1",
            "e1",
            "Powershell",
            &json!({ "command": "   " }),
            &default_cwd,
            &terminals,
        )
        .is_err());

        assert!(build_terminal_approval_info(
            "c1",
            "e2",
            "Background_Terminal",
            &json!({}),
            &default_cwd,
            &terminals,
        )
        .is_err());

        assert!(build_terminal_approval_info(
            "c1",
            "e3",
            "Manage_Terminal",
            &json!({ "action": "stdin", "input": "hello" }),
            &default_cwd,
            &terminals,
        )
        .is_err());

        assert!(build_terminal_approval_info(
            "c1",
            "e4",
            "Manage_Terminal",
            &json!({ "action": "stdin", "terminal_id": "term-1" }),
            &default_cwd,
            &terminals,
        )
        .is_err());

        assert!(build_terminal_approval_info(
            "c1",
            "e5",
            "Manage_Terminal",
            &json!({ "action": "kill" }),
            &default_cwd,
            &terminals,
        )
        .is_err());
    }
}
