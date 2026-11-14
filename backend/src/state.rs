use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use tokio::{
    sync::{broadcast, watch},
    task::AbortHandle,
};

use crate::{
    attachments::AttachmentStore,
    error::AppError,
    models::{
        append_turn_text_block, GlobalEvent, LiveTurnSnapshot, MessageImageDto, StageName,
        StageTiming, TurnBlock,
    },
    snapshots::SnapshotManager,
    tools::terminal::{
        EventCallback, ExitCallback, TerminalExitNotice, TerminalManager, WakeupCallback,
    },
};

const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
const HTTP_POOL_IDLE_TIMEOUT_SECS: u64 = 90;
const GLOBAL_EVENTS_CAPACITY: usize = 4096;

/// Tracks an in-flight background chat title generation task.
pub struct TitleTaskEntry {
    task_id: tokio::task::Id,
    rx: watch::Receiver<Option<String>>,
    abort_handle: AbortHandle,
}

/// In-memory accumulation state for an actively streaming turn.
pub struct ActiveTurnState {
    pub chat_id: String,
    pub run_id: String,
    pub after_seq: Option<i64>,
    pub last_seq: u64,
    pub turn_started_at: Instant,
    pub stage_started_at: Instant,
    pub active_stage: StageName,
    pub completed_stages: Vec<StageTiming>,
    pub thinking: String,
    pub content: String,
    pub needs_content_separator: bool,
    pub blocks: Vec<TurnBlock>,
}

impl ActiveTurnState {
    fn to_snapshot(&self, now: Instant) -> LiveTurnSnapshot {
        LiveTurnSnapshot {
            chat_id: self.chat_id.clone(),
            run_id: self.run_id.clone(),
            last_seq: self.last_seq,
            after_seq: self.after_seq,
            active_stage: self.active_stage,
            completed_stages: self.completed_stages.clone(),
            stage_elapsed_ms: now.duration_since(self.stage_started_at).as_millis() as u64,
            total_elapsed_ms: now.duration_since(self.turn_started_at).as_millis() as u64,
            thinking: self.thinking.clone(),
            content: self.content.clone(),
            blocks: self.blocks.clone(),
        }
    }
}

/// Typed delta applied atomically to an `ActiveTurnState` before broadcasting.
pub enum LiveTurnPatch<'a> {
    UserSaved {
        seq: i64,
    },
    Stage {
        stage: StageName,
        completed: &'a [StageTiming],
    },
    Thinking {
        delta: &'a str,
    },
    Content {
        delta: &'a str,
    },
    ToolCallStart {
        id: &'a str,
        name: &'a str,
        summary: &'a str,
        arguments: &'a str,
    },
    ToolCallResult {
        id: &'a str,
        result: &'a str,
        is_error: bool,
        duration_ms: u64,
        image: Option<&'a MessageImageDto>,
    },
    None,
}

/// Shared application state injected into Axum route handlers.
#[derive(Clone)]
pub struct AppState {
    pub db: sqlx::SqlitePool,
    pub http: reqwest::Client,
    pub active_turns: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    pub active_turn_snapshots: Arc<Mutex<HashMap<String, ActiveTurnState>>>,
    pub active_titles: Arc<Mutex<HashMap<String, TitleTaskEntry>>>,
    pub events_tx: broadcast::Sender<GlobalEvent>,
    pub terminals: TerminalManager,
    pub pending_wakeups: Arc<Mutex<HashMap<String, Vec<TerminalExitNotice>>>>,
    pub snapshots: SnapshotManager,
    pub attachments: AttachmentStore,
    pub config_dir: PathBuf,
}

/// RAII guard representing an active generation turn for a single chat.
pub struct TurnPermit {
    chat_id: String,
    active_turns: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    rx: watch::Receiver<bool>,
}

impl AppState {
    /// Creates application state with HTTP client, global event bus, terminal manager, snapshot manager, and attachment store.
    pub fn new(
        db: sqlx::SqlitePool,
        snapshots_dir: PathBuf,
        attachments_dir: PathBuf,
        config_dir: PathBuf,
    ) -> Self {
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .pool_idle_timeout(Duration::from_secs(HTTP_POOL_IDLE_TIMEOUT_SECS))
            .build()
            .expect("Failed to construct reqwest HTTP client");

        let (events_tx, _) = broadcast::channel::<GlobalEvent>(GLOBAL_EVENTS_CAPACITY);
        let self_cell: Arc<OnceLock<AppState>> = Arc::new(OnceLock::new());

        let event_bus = events_tx.clone();
        let on_event: EventCallback = Arc::new(move |summary| {
            let _ = event_bus.send(GlobalEvent::TerminalUpdated(summary));
        });

        let wakeup_cell = Arc::clone(&self_cell);
        let on_wakeup: WakeupCallback = Arc::new(move |notice| {
            if let Some(state) = wakeup_cell.get().cloned() {
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(crate::api::chat_stream::handle_terminal_wakeup(
                        state, notice,
                    ));
                }
            }
        });

        let snapshots = SnapshotManager::new(db.clone(), snapshots_dir);
        let attachments = AttachmentStore::new(db.clone(), attachments_dir);

        let exit_snapshots = snapshots.clone();
        let on_exit: ExitCallback = Arc::new(move |chat_id, turn_seq| {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let snaps = exit_snapshots.clone();
                handle.spawn(async move {
                    snaps
                        .finalize_or_refresh_turn_snapshot(&chat_id, turn_seq)
                        .await;
                });
            }
        });

        let terminals = TerminalManager::new(on_event, on_wakeup, on_exit);

        let state = Self {
            db,
            http,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            active_turn_snapshots: Arc::new(Mutex::new(HashMap::new())),
            active_titles: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
            terminals,
            pending_wakeups: Arc::new(Mutex::new(HashMap::new())),
            snapshots,
            attachments,
            config_dir,
        };

        let _ = self_cell.set(state.clone());
        state
    }

    /// Registers a live in-memory snapshot for an active turn so reconnects and reloads can hydrate immediately.
    pub fn begin_live_turn(&self, chat_id: &str, run_id: &str, after_seq: Option<i64>) {
        let now = Instant::now();
        let mut guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            chat_id.to_string(),
            ActiveTurnState {
                chat_id: chat_id.to_string(),
                run_id: run_id.to_string(),
                after_seq,
                last_seq: 0,
                turn_started_at: now,
                stage_started_at: now,
                active_stage: StageName::BuildingPrompt,
                completed_stages: Vec::new(),
                thinking: String::new(),
                content: String::new(),
                needs_content_separator: false,
                blocks: Vec::new(),
            },
        );
    }

    /// Atomically updates the active turn snapshot, assigns a monotonic sequence number, and broadcasts on `events_tx`.
    pub fn record_and_broadcast_turn_event(
        &self,
        chat_id: &str,
        run_id: &str,
        is_wakeup: bool,
        event_name: &str,
        data: serde_json::Value,
        patch: LiveTurnPatch<'_>,
    ) -> u64 {
        let mut guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let seq = if let Some(entry) = guard.get_mut(chat_id).filter(|e| e.run_id == run_id) {
            entry.last_seq += 1;
            match patch {
                LiveTurnPatch::UserSaved { seq: msg_seq } => {
                    entry.after_seq = Some(entry.after_seq.map_or(msg_seq, |prev| prev.max(msg_seq)));
                }
                LiveTurnPatch::Stage { stage, completed } => {
                    if entry.active_stage != stage {
                        entry.stage_started_at = Instant::now();
                        entry.active_stage = stage;
                    }
                    entry.completed_stages = completed.to_vec();
                }
                LiveTurnPatch::Thinking { delta } => {
                    entry.thinking.push_str(delta);
                    append_turn_text_block(&mut entry.blocks, true, delta);
                }
                LiveTurnPatch::Content { delta } => {
                    if entry.needs_content_separator
                        && !entry.content.is_empty()
                        && !delta.is_empty()
                    {
                        entry.content.push_str("\n\n");
                        entry.needs_content_separator = false;
                    }
                    entry.content.push_str(delta);
                    append_turn_text_block(&mut entry.blocks, false, delta);
                }
                LiveTurnPatch::ToolCallStart {
                    id,
                    name,
                    summary,
                    arguments,
                } => {
                    entry.needs_content_separator = true;
                    entry.blocks.push(TurnBlock::ToolCall {
                        id: id.to_string(),
                        name: name.to_string(),
                        summary: summary.to_string(),
                        arguments: arguments.to_string(),
                        extra_content: None,
                        result: None,
                        is_error: false,
                        duration_ms: None,
                        image: None,
                    });
                }
                LiveTurnPatch::ToolCallResult {
                    id,
                    result,
                    is_error,
                    duration_ms,
                    image,
                } => {
                    if let Some(TurnBlock::ToolCall {
                        result: res_slot,
                        is_error: err_slot,
                        duration_ms: dur_slot,
                        image: img_slot,
                        ..
                    }) = entry
                        .blocks
                        .iter_mut()
                        .rev()
                        .find(|b| matches!(b, TurnBlock::ToolCall { id: bid, .. } if bid == id))
                    {
                        *res_slot = Some(result.to_string());
                        *err_slot = is_error;
                        *dur_slot = Some(duration_ms);
                        *img_slot = image.cloned().map(Box::new);
                    }
                }
                LiveTurnPatch::None => {}
            }
            entry.last_seq
        } else {
            1
        };

        let global_event = build_global_turn_event(chat_id, run_id, seq, is_wakeup, event_name, data);
        let _ = self.events_tx.send(global_event);
        seq
    }

    /// Atomically removes the active turn snapshot and broadcasts the terminal event (`done` or `error`).
    pub fn finish_live_turn_and_broadcast(
        &self,
        chat_id: &str,
        run_id: &str,
        is_wakeup: bool,
        event_name: &str,
        data: serde_json::Value,
    ) -> u64 {
        let mut guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let seq = if guard.get(chat_id).is_some_and(|e| e.run_id == run_id) {
            guard
                .remove(chat_id)
                .map_or(1, |entry| entry.last_seq + 1)
        } else {
            1
        };

        let global_event = build_global_turn_event(chat_id, run_id, seq, is_wakeup, event_name, data);
        let _ = self.events_tx.send(global_event);
        seq
    }

    /// Returns a point-in-time snapshot of an active turn on `chat_id`, if any.
    pub fn get_live_turn(&self, chat_id: &str) -> Option<LiveTurnSnapshot> {
        let now = Instant::now();
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(chat_id).map(|entry| entry.to_snapshot(now))
    }

    /// Returns true if `chat_id` currently has an active snapshot matching `run_id`.
    pub fn has_live_turn_run(&self, chat_id: &str, run_id: &str) -> bool {
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(chat_id).is_some_and(|e| e.run_id == run_id)
    }

    /// Clears the active turn snapshot for `chat_id` if it still belongs to `run_id`.
    pub fn clear_live_turn_if_run(&self, chat_id: &str, run_id: &str) {
        let mut guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.get(chat_id).is_some_and(|e| e.run_id == run_id) {
            guard.remove(chat_id);
        }
    }

    /// Atomically subscribes to `events_tx` and snapshots all currently active turns without gaps.
    pub fn subscribe_with_active_turns(
        &self,
    ) -> (broadcast::Receiver<GlobalEvent>, Vec<LiveTurnSnapshot>) {
        let now = Instant::now();
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let rx = self.events_tx.subscribe();
        let snapshots = guard.values().map(|e| e.to_snapshot(now)).collect();
        (rx, snapshots)
    }

    /// Snapshots all currently active turns (used for SSE lag resynchronization).
    pub fn snapshot_all_live_turns(&self) -> Vec<LiveTurnSnapshot> {
        let now = Instant::now();
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.values().map(|e| e.to_snapshot(now)).collect()
    }

    /// Broadcasts a global event to any subscribed `/api/events` SSE clients.
    pub fn broadcast_event(&self, event: GlobalEvent) {
        let _ = self.events_tx.send(event);
    }

    /// Queues a terminal exit notice to run once the active turn for `chat_id` yields.
    pub fn enqueue_wakeup(&self, chat_id: &str, notice: TerminalExitNotice) {
        let mut guard = self
            .pending_wakeups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.entry(chat_id.to_string()).or_default().push(notice);
    }

    /// Drains and returns all queued terminal exit notices for `chat_id` in FIFO order.
    pub fn take_pending_wakeups(&self, chat_id: &str) -> Vec<TerminalExitNotice> {
        let mut guard = self
            .pending_wakeups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id).unwrap_or_default()
    }

    /// Drops any queued terminal exit notices for `chat_id` (e.g. when the chat is deleted).
    pub fn clear_pending_wakeups(&self, chat_id: &str) {
        let mut guard = self
            .pending_wakeups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id);
    }

    /// Drops queued terminal exit notices spawned on `turn_seq >= min_turn_seq`, preserving earlier ones.
    pub fn clear_pending_wakeups_from_seq(&self, chat_id: &str, min_turn_seq: i64) {
        let mut guard = self
            .pending_wakeups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(list) = guard.get_mut(chat_id) {
            list.retain(|notice| notice.turn_seq < min_turn_seq);
            if list.is_empty() {
                guard.remove(chat_id);
            }
        }
    }

    /// Registers an active turn for `chat_id`, returning `Conflict` if one is already running.
    pub fn try_begin_turn(&self, chat_id: &str) -> Result<TurnPermit, AppError> {
        let mut guard = self
            .active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if guard.contains_key(chat_id) {
            return Err(AppError::Conflict(format!(
                "Chat {chat_id} is already generating a response"
            )));
        }

        let (tx, rx) = watch::channel(false);
        guard.insert(chat_id.to_string(), tx);

        Ok(TurnPermit {
            chat_id: chat_id.to_string(),
            active_turns: Arc::clone(&self.active_turns),
            rx,
        })
    }

    /// Signals cancellation for an active turn on `chat_id`, returning whether a turn existed.
    pub fn stop_turn(&self, chat_id: &str) -> bool {
        let guard = self
            .active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(tx) = guard.get(chat_id) {
            let _ = tx.send(true);
            return true;
        }
        false
    }

    /// Returns true when a generation turn is currently active for `chat_id`.
    pub fn is_generating(&self, chat_id: &str) -> bool {
        let guard = self
            .active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.contains_key(chat_id)
    }

    /// Returns true when a background title task is currently running for `chat_id`.
    pub fn is_generating_title(&self, chat_id: &str) -> bool {
        let guard = self
            .active_titles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.contains_key(chat_id)
    }

    /// Subscribes to the completion receiver of an active title task for `chat_id`, if any.
    pub fn subscribe_active_title(&self, chat_id: &str) -> Option<watch::Receiver<Option<String>>> {
        let guard = self
            .active_titles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(chat_id).map(|entry| entry.rx.clone())
    }

    /// Aborts and removes any active background title task for `chat_id`.
    pub fn cancel_title_generation(&self, chat_id: &str) {
        let removed = {
            let mut guard = self
                .active_titles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(chat_id)
        };
        if let Some(entry) = removed {
            entry.abort_handle.abort();
        }
    }

    /// Spawns a non-blocking parallel title generation task that automatically retries after the turn if parallel execution fails.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_title_generation(
        &self,
        chat_id: &str,
        base_url: String,
        api_key: String,
        model: String,
        user_prompt: String,
        image_data_urls: Vec<String>,
        mut turn_rx: watch::Receiver<bool>,
        turn_succeeded: Arc<AtomicBool>,
    ) -> watch::Receiver<Option<String>> {
        let mut guard = self
            .active_titles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(existing) = guard.get(chat_id) {
            return existing.rx.clone();
        }

        let (tx, rx) = watch::channel::<Option<String>>(None);
        let db = self.db.clone();
        let http = self.http.clone();
        let events_tx = self.events_tx.clone();
        let active_titles = Arc::clone(&self.active_titles);
        let cid = chat_id.to_string();

        let handle = tokio::spawn(async move {
            let mut generated = crate::llm::client::generate_title(
                &http,
                &base_url,
                &api_key,
                &model,
                &user_prompt,
                &image_data_urls,
            )
            .await;

            // If parallel request failed (e.g. single-slot upstream rejected concurrent call),
            // wait for the user's turn to finish and retry once sequentially if the turn succeeded.
            if generated.is_none() && !*turn_rx.borrow() {
                while turn_rx.changed().await.is_ok() {}
                if !*turn_rx.borrow() && turn_succeeded.load(Ordering::Acquire) {
                    generated = crate::llm::client::generate_title(
                        &http,
                        &base_url,
                        &api_key,
                        &model,
                        &user_prompt,
                        &image_data_urls,
                    )
                    .await;
                }
            }

            let mut saved_title = String::new();
            if let Some(title) = generated {
                match crate::db::chats::set_chat_title_if_empty(&db, &cid, &title).await {
                    Ok(true) => {
                        tracing::info!(
                            chat_id = %cid,
                            title_chars = title.chars().count(),
                            "Generated chat title"
                        );
                        saved_title = title.clone();
                        let _ = events_tx.send(GlobalEvent::TitleUpdated {
                            chat_id: cid.clone(),
                            title,
                        });
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(
                            chat_id = %cid,
                            error = %err,
                            "Failed to save generated title"
                        );
                    }
                }
            }

            let _ = tx.send(Some(saved_title));
            let current_id = tokio::task::id();
            let mut map = active_titles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if map.get(&cid).is_some_and(|e| e.task_id == current_id) {
                map.remove(&cid);
            }
        });

        guard.insert(
            chat_id.to_string(),
            TitleTaskEntry {
                task_id: handle.id(),
                rx: rx.clone(),
                abort_handle: handle.abort_handle(),
            },
        );

        rx
    }
}

fn build_global_turn_event(
    chat_id: &str,
    run_id: &str,
    seq: u64,
    is_wakeup: bool,
    event_name: &str,
    data: serde_json::Value,
) -> GlobalEvent {
    if is_wakeup {
        GlobalEvent::WakeupTurnEvent {
            chat_id: chat_id.to_string(),
            run_id: run_id.to_string(),
            seq,
            event: event_name.to_string(),
            data,
        }
    } else {
        GlobalEvent::TurnEvent {
            chat_id: chat_id.to_string(),
            run_id: run_id.to_string(),
            seq,
            event: event_name.to_string(),
            data,
        }
    }
}

impl TurnPermit {
    /// Returns a watch receiver that flips to `true` when `stop_turn` is called.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.rx.clone()
    }
}

impl Drop for TurnPermit {
    fn drop(&mut self) {
        let mut guard = self
            .active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&self.chat_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_state() -> AppState {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        AppState::new(
            pool,
            std::env::temp_dir().join(format!("h2k_state_test_{}", uuid::Uuid::new_v4())),
            std::env::temp_dir().join(format!("h2k_att_test_{}", uuid::Uuid::new_v4())),
            std::env::temp_dir().join(format!("h2k_config_test_{}", uuid::Uuid::new_v4())),
        )
    }

    fn sample_notice(id: &str, chat_id: &str) -> TerminalExitNotice {
        TerminalExitNotice {
            id: id.to_string(),
            chat_id: chat_id.to_string(),
            turn_seq: 1,
            command: "echo hi".to_string(),
            cwd: "C:\\work".to_string(),
            exit_code: 0,
            duration_ms: 12,
            output: "hi".to_string(),
        }
    }

    #[tokio::test]
    async fn turn_permit_enforces_single_turn_and_cleans_up_on_drop() {
        let state = test_state().await;
        assert!(!state.is_generating("chat-1"));
        assert!(!state.stop_turn("chat-1"));

        let permit = state.try_begin_turn("chat-1").expect("first turn succeeds");
        assert!(state.is_generating("chat-1"));
        assert!(matches!(
            state.try_begin_turn("chat-1"),
            Err(AppError::Conflict(_))
        ));

        let rx = permit.subscribe();
        assert!(!*rx.borrow());
        assert!(state.stop_turn("chat-1"));
        assert!(*rx.borrow());

        drop(permit);
        assert!(!state.is_generating("chat-1"));
        assert!(state.try_begin_turn("chat-1").is_ok());
    }

    #[tokio::test]
    async fn pending_wakeups_queue_take_and_clear_preserve_order() {
        let state = test_state().await;
        state.enqueue_wakeup("chat-1", sample_notice("t1", "chat-1"));
        state.enqueue_wakeup("chat-1", sample_notice("t2", "chat-1"));
        state.enqueue_wakeup("chat-2", sample_notice("t3", "chat-2"));

        let taken = state.take_pending_wakeups("chat-1");
        assert_eq!(taken.len(), 2);
        assert_eq!(taken[0].id, "t1");
        assert_eq!(taken[1].id, "t2");
        assert!(state.take_pending_wakeups("chat-1").is_empty());

        state.clear_pending_wakeups("chat-2");
        assert!(state.take_pending_wakeups("chat-2").is_empty());
    }

    #[tokio::test]
    async fn broadcast_event_reaches_subscribers() {
        let state = test_state().await;
        let mut rx = state.events_tx.subscribe();
        state.broadcast_event(GlobalEvent::ProjectsChanged);
        let event = rx.recv().await.expect("receive event");
        assert!(matches!(event, GlobalEvent::ProjectsChanged));
    }

    #[tokio::test]
    async fn live_turn_snapshot_tracks_deltas_and_atomically_subscribes() {
        let state = test_state().await;
        state.begin_live_turn("chat-1", "run-1", Some(5));

        let seq1 = state.record_and_broadcast_turn_event(
            "chat-1",
            "run-1",
            false,
            "stage",
            serde_json::json!({ "stage": "thinking" }),
            LiveTurnPatch::Stage {
                stage: StageName::Thinking,
                completed: &[],
            },
        );
        let seq2 = state.record_and_broadcast_turn_event(
            "chat-1",
            "run-1",
            false,
            "thinking",
            serde_json::json!({ "delta": "step 1" }),
            LiveTurnPatch::Thinking { delta: "step 1" },
        );
        let seq3 = state.record_and_broadcast_turn_event(
            "chat-1",
            "run-1",
            false,
            "content",
            serde_json::json!({ "delta": "hello" }),
            LiveTurnPatch::Content { delta: "hello" },
        );
        assert_eq!((seq1, seq2, seq3), (1, 2, 3));

        let (mut rx, active) = state.subscribe_with_active_turns();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].last_seq, 3);
        assert_eq!(active[0].active_stage, StageName::Thinking);
        assert_eq!(active[0].thinking, "step 1");
        assert_eq!(active[0].content, "hello");
        assert_eq!(active[0].blocks.len(), 2);

        let done_seq = state.finish_live_turn_and_broadcast(
            "chat-1",
            "run-1",
            false,
            "done",
            serde_json::json!({ "stopped": false }),
        );
        assert_eq!(done_seq, 4);
        assert!(state.get_live_turn("chat-1").is_none());

        let received = rx.recv().await.expect("receive done event");
        match received {
            GlobalEvent::TurnEvent {
                chat_id,
                run_id,
                seq,
                event,
                ..
            } => {
                assert_eq!(chat_id, "chat-1");
                assert_eq!(run_id, "run-1");
                assert_eq!(seq, 4);
                assert_eq!(event, "done");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
