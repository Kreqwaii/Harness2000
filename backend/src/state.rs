use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use tokio::{
    sync::{broadcast, oneshot, watch},
    task::AbortHandle,
};

use crate::{
    attachments::AttachmentStore,
    error::AppError,
    mcp::McpManager,
    models::{
        append_turn_text_block, GlobalEvent, LiveTurnSnapshot, MessageImageDto, StageName,
        StageTiming, TurnBlock,
    },
    snapshots::SnapshotManager,
    tools::{
        choice::ChoiceRegistry,
        powershell::WarmPowershellPool,
        terminal::{
            EventCallback, ExitCallback, TerminalExitNotice, TerminalManager, WakeupCallback,
        },
    },
};

const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
const HTTP_TCP_KEEPALIVE_SECS: u64 = 30;
const HTTP_POOL_IDLE_TIMEOUT_SECS: u64 = 90;
const GLOBAL_EVENTS_CAPACITY: usize = 16384;

/// Result delivered to a caller awaiting a synchronous `Spawn_Subagent` or `Send_Agent_Message` reply.
#[derive(Debug, Clone)]
pub struct AgentWaitOutcome {
    pub agent_id: String,
    pub agent_name: String,
    pub output: String,
    pub stopped: bool,
    pub is_error: bool,
}

/// Shared oneshot reply channel resolved when the target agent completes the turn handling an inbox message.
pub type SharedReplySender = Arc<Mutex<Option<oneshot::Sender<AgentWaitOutcome>>>>;

/// Queued incoming inter-agent message delivered via autonomous wakeup or mid-turn inbox injection.
#[derive(Debug, Clone)]
pub struct AgentInboxNotice {
    pub sender_chat_id: String,
    pub sender_name: String,
    pub recipient_chat_id: String,
    pub content: String,
    pub origin_root_seq: Option<i64>,
    pub is_auto_finish: bool,
    pub notify_sender_on_finish: bool,
    pub reply_tx: Option<SharedReplySender>,
}

/// Scheduled timer wakeup notice fired when a `Schedule_Wakeup` timer elapses.
#[derive(Debug, Clone)]
pub struct ScheduledWakeupNotice {
    pub timer_id: String,
    pub chat_id: String,
    pub turn_seq: i64,
    pub delay_secs: u64,
    pub reason: String,
}

/// Post-turn verification notice fired when a chat finishes a turn with incomplete tasks.
#[derive(Debug, Clone)]
pub struct TaskVerificationNotice {
    pub notice_id: String,
    pub tasks: Vec<(String, String)>,
}

/// Unified wakeup item queued when a chat is busy or idle.
#[derive(Debug, Clone)]
pub enum WakeupNotice {
    Terminal(TerminalExitNotice),
    Agent(AgentInboxNotice),
    Timer(ScheduledWakeupNotice),
    TaskVerification(TaskVerificationNotice),
}

/// Active background timer entry tracked while counting down.
pub struct ScheduledTimerEntry {
    pub id: String,
    pub chat_id: String,
    pub turn_seq: i64,
    pub delay_secs: u64,
    pub reason: String,
    pub cancel_tx: watch::Sender<bool>,
}

/// Per-turn communication tracking for deduplicating sync/async replies and firing completion waiters.
#[derive(Default)]
pub struct TurnCommState {
    pub sent_to: HashSet<String>,
    pub sync_waiters: HashMap<String, Vec<SharedReplySender>>,
    pub explicit_replies_for_waiters: HashMap<String, Vec<String>>,
    pub auto_notify_targets: Vec<(String, String, Option<i64>)>,
}

/// RAII guard tracking a synchronous `waiter -> target` dependency so mutual wait cycles never deadlock.
pub struct AgentWaitGuard {
    waiter_id: String,
    target_id: String,
    edges: Arc<Mutex<HashMap<String, HashMap<String, usize>>>>,
}

impl Drop for AgentWaitGuard {
    fn drop(&mut self) {
        let mut guard = self
            .edges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(targets) = guard.get_mut(&self.waiter_id) {
            if let Some(count) = targets.get_mut(&self.target_id) {
                if *count <= 1 {
                    targets.remove(&self.target_id);
                } else {
                    *count -= 1;
                }
            }
            if targets.is_empty() {
                guard.remove(&self.waiter_id);
            }
        }
    }
}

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
    pub checkpoint_message_id: Option<String>,
    pub last_seq: u64,
    pub turn_started_at: Instant,
    pub stage_started_at: Instant,
    pub active_stage: StageName,
    pub completed_stages: Vec<StageTiming>,
    pub thinking: String,
    pub content: String,
    pub needs_content_separator: bool,
    pub blocks: Vec<TurnBlock>,
    pub context_tokens: Option<u64>,
}

impl ActiveTurnState {
    fn to_snapshot(&self, now: Instant) -> LiveTurnSnapshot {
        LiveTurnSnapshot {
            chat_id: self.chat_id.clone(),
            run_id: self.run_id.clone(),
            last_seq: self.last_seq,
            after_seq: self.after_seq,
            checkpoint_message_id: self.checkpoint_message_id.clone(),
            active_stage: self.active_stage,
            completed_stages: self.completed_stages.clone(),
            stage_elapsed_ms: now.duration_since(self.stage_started_at).as_millis() as u64,
            total_elapsed_ms: now.duration_since(self.turn_started_at).as_millis() as u64,
            thinking: self.thinking.clone(),
            content: self.content.clone(),
            blocks: self.blocks.clone(),
            context_tokens: self.context_tokens,
        }
    }

    fn to_meta_snapshot(&self, now: Instant) -> LiveTurnSnapshot {
        LiveTurnSnapshot {
            chat_id: self.chat_id.clone(),
            run_id: self.run_id.clone(),
            last_seq: self.last_seq,
            after_seq: self.after_seq,
            checkpoint_message_id: self.checkpoint_message_id.clone(),
            active_stage: self.active_stage,
            completed_stages: self.completed_stages.clone(),
            stage_elapsed_ms: now.duration_since(self.stage_started_at).as_millis() as u64,
            total_elapsed_ms: now.duration_since(self.turn_started_at).as_millis() as u64,
            thinking: String::new(),
            content: String::new(),
            blocks: Vec::new(),
            context_tokens: self.context_tokens,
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
    WakeupBlock {
        wakeup_source: &'a str,
        content: &'a str,
    },
    ResetStep {
        thinking: &'a str,
        content: &'a str,
        blocks: &'a [TurnBlock],
    },
    ContextTokens(u64),
    None,
}

pub type SharedSubscriberWatchSet = Arc<std::sync::RwLock<HashSet<String>>>;
pub type SubscriberRegistry = Arc<Mutex<HashMap<String, SharedSubscriberWatchSet>>>;
pub type SelectiveSubscriberRegistration = (
    String,
    SharedSubscriberWatchSet,
    broadcast::Receiver<GlobalEvent>,
    Vec<LiveTurnSnapshot>,
);

/// Shared application state injected into Axum route handlers.
#[derive(Clone)]
pub struct AppState {
    pub db: sqlx::SqlitePool,
    pub http: reqwest::Client,
    pub active_turns: Arc<Mutex<HashMap<String, ActiveTurnEntry>>>,
    pub active_turn_snapshots: Arc<Mutex<HashMap<String, ActiveTurnState>>>,
    pub active_titles: Arc<Mutex<HashMap<String, TitleTaskEntry>>>,
    pub events_tx: broadcast::Sender<GlobalEvent>,
    pub event_subscribers: SubscriberRegistry,
    pub terminals: TerminalManager,
    pub ps_pool: WarmPowershellPool,
    pub pending_wakeups: Arc<Mutex<HashMap<String, Vec<WakeupNotice>>>>,
    pub scheduled_timers: Arc<Mutex<HashMap<String, ScheduledTimerEntry>>>,
    pub manually_stopped_chats: Arc<Mutex<HashSet<String>>>,
    pub idle_task_wakeup_streaks: Arc<Mutex<HashMap<String, usize>>>,
    pub active_turn_comms: Arc<Mutex<HashMap<String, TurnCommState>>>,
    pub agent_wait_edges: Arc<Mutex<HashMap<String, HashMap<String, usize>>>>,
    pub snapshots: SnapshotManager,
    pub attachments: AttachmentStore,
    pub choices: ChoiceRegistry,
    pub mcp: McpManager,
    pub stt: crate::stt::SttService,
    pub remote: Arc<crate::remote::RemoteManager>,
    pub config_dir: PathBuf,
}

/// Control channels and FIFO handoff queue for a single chat's active turn.
pub struct ActiveTurnEntry {
    hard_cancel_tx: watch::Sender<bool>,
    steer_interrupt_tx: watch::Sender<bool>,
    llm_cancel_tx: watch::Sender<bool>,
    waiters: VecDeque<oneshot::Sender<TurnPermit>>,
}

/// RAII guard representing an active generation turn for a single chat.
pub struct TurnPermit {
    chat_id: String,
    active_turns: Arc<Mutex<HashMap<String, ActiveTurnEntry>>>,
    hard_rx: watch::Receiver<bool>,
    steer_rx: watch::Receiver<bool>,
    llm_rx: watch::Receiver<bool>,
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
            .tcp_keepalive(Duration::from_secs(HTTP_TCP_KEEPALIVE_SECS))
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
        let attachments_for_stt = attachments_dir.clone();
        let attachments = AttachmentStore::new(db.clone(), attachments_dir);
        let default_cfg = crate::config::Config::load();
        let stt = crate::stt::SttService::new(
            default_cfg.whisper_bin_dir,
            default_cfg.whisper_model_path,
            attachments_for_stt,
        );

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
        let ps_pool = WarmPowershellPool::default();
        let choices = ChoiceRegistry::new();
        let mcp = McpManager::new(db.clone(), http.clone());
        let remote = Arc::new(crate::remote::RemoteManager::disabled());

        let state = Self {
            db,
            http,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            active_turn_snapshots: Arc::new(Mutex::new(HashMap::new())),
            active_titles: Arc::new(Mutex::new(HashMap::new())),
            events_tx,
            event_subscribers: Arc::new(Mutex::new(HashMap::new())),
            terminals,
            ps_pool,
            pending_wakeups: Arc::new(Mutex::new(HashMap::new())),
            scheduled_timers: Arc::new(Mutex::new(HashMap::new())),
            manually_stopped_chats: Arc::new(Mutex::new(HashSet::new())),
            idle_task_wakeup_streaks: Arc::new(Mutex::new(HashMap::new())),
            active_turn_comms: Arc::new(Mutex::new(HashMap::new())),
            agent_wait_edges: Arc::new(Mutex::new(HashMap::new())),
            snapshots,
            attachments,
            choices,
            mcp,
            stt,
            remote,
            config_dir,
        };

        let _ = self_cell.set(state.clone());
        state
    }

    /// Replaces the speech-to-text service instance with custom paths.
    pub fn with_stt(mut self, stt: crate::stt::SttService) -> Self {
        self.stt = stt;
        self
    }

    /// Replaces the remote tunnel manager instance.
    pub fn with_remote(mut self, remote: Arc<crate::remote::RemoteManager>) -> Self {
        self.remote = remote;
        self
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
                checkpoint_message_id: None,
                last_seq: 0,
                turn_started_at: now,
                stage_started_at: now,
                active_stage: StageName::BuildingPrompt,
                completed_stages: Vec::new(),
                thinking: String::new(),
                content: String::new(),
                needs_content_separator: false,
                blocks: Vec::new(),
                context_tokens: None,
            },
        );
    }

    /// Associates the live turn with its incrementally checkpointed SQLite `messages.id`.
    pub fn set_live_turn_checkpoint_message_id(
        &self,
        chat_id: &str,
        run_id: &str,
        message_id: &str,
    ) {
        let mut guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get_mut(chat_id).filter(|e| e.run_id == run_id) {
            entry.checkpoint_message_id = Some(message_id.to_string());
        }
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
                        truncated: None,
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
                LiveTurnPatch::WakeupBlock {
                    wakeup_source,
                    content,
                } => {
                    entry.needs_content_separator = true;
                    entry.blocks.push(TurnBlock::Wakeup {
                        wakeup_source: wakeup_source.to_string(),
                        content: content.to_string(),
                    });
                }
                LiveTurnPatch::ResetStep {
                    thinking,
                    content,
                    blocks,
                } => {
                    entry.thinking.clear();
                    entry.thinking.push_str(thinking);
                    entry.content.clear();
                    entry.content.push_str(content);
                    entry.blocks = blocks.to_vec();
                    entry.needs_content_separator =
                        matches!(entry.blocks.last(), Some(TurnBlock::ToolCall { .. }));
                }
                LiveTurnPatch::ContextTokens(tokens) => {
                    entry.context_tokens = Some(tokens);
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

    /// Registers a selective `/api/events` SSE subscriber and atomically subscribes to `events_tx`
    /// while returning full snapshots for `initial_watch` and lightweight meta snapshots for unwatched turns.
    pub fn register_selective_subscriber(
        &self,
        initial_watch: HashSet<String>,
    ) -> SelectiveSubscriberRegistration {
        let subscriber_id = uuid::Uuid::new_v4().to_string();
        let watch_arc = Arc::new(std::sync::RwLock::new(initial_watch));

        {
            let mut subs = self
                .event_subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            subs.insert(subscriber_id.clone(), Arc::clone(&watch_arc));
        }

        let now = Instant::now();
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let rx = self.events_tx.subscribe();
        let watched = watch_arc
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let initial_turns = guard
            .values()
            .map(|e| {
                if watched.contains(&e.chat_id) {
                    e.to_snapshot(now)
                } else {
                    e.to_meta_snapshot(now)
                }
            })
            .collect();
        drop(watched);

        (subscriber_id, watch_arc, rx, initial_turns)
    }

    /// Removes a selective `/api/events` SSE subscriber when its stream closes.
    pub fn unregister_selective_subscriber(&self, subscriber_id: &str) {
        let mut subs = self
            .event_subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subs.remove(subscriber_id);
    }

    /// Updates the watched chat IDs for `subscriber_id` and returns full live turn snapshots
    /// for active turns in `chat_ids`, or `None` if `subscriber_id` is not registered.
    pub fn update_subscriber_watch(
        &self,
        subscriber_id: &str,
        chat_ids: HashSet<String>,
    ) -> Option<Vec<LiveTurnSnapshot>> {
        let watch_arc = {
            let subs = self
                .event_subscribers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            subs.get(subscriber_id).cloned()?
        };

        let now = Instant::now();
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let snapshots = guard
            .values()
            .filter(|e| chat_ids.contains(&e.chat_id))
            .map(|e| e.to_snapshot(now))
            .collect();

        {
            let mut watched = watch_arc
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *watched = chat_ids;
        }

        Some(snapshots)
    }

    /// Snapshots active turns for selective SSE lag resynchronization (full for `watched`, meta for others).
    pub fn snapshot_selective_live_turns(&self, watched: &HashSet<String>) -> Vec<LiveTurnSnapshot> {
        let now = Instant::now();
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .values()
            .map(|e| {
                if watched.contains(&e.chat_id) {
                    e.to_snapshot(now)
                } else {
                    e.to_meta_snapshot(now)
                }
            })
            .collect()
    }

    /// Broadcasts a global event to any subscribed `/api/events` SSE clients.
    pub fn broadcast_event(&self, event: GlobalEvent) {
        let _ = self.events_tx.send(event);
    }

    /// Queues a wakeup item (terminal exit or agent message) to run once the active turn for `chat_id` yields.
    pub fn enqueue_wakeup(&self, chat_id: &str, notice: WakeupNotice) {
        let mut guard = self
            .pending_wakeups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.entry(chat_id.to_string()).or_default().push(notice);
    }

    /// Drains and returns all queued wakeup items for `chat_id` in FIFO order.
    pub fn take_pending_wakeups(&self, chat_id: &str) -> Vec<WakeupNotice> {
        let mut guard = self
            .pending_wakeups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id).unwrap_or_default()
    }

    /// Schedules a background wakeup timer for `chat_id` that automatically wakes the chat after `delay_secs`.
    pub fn schedule_wakeup(
        &self,
        chat_id: &str,
        turn_seq: i64,
        delay_secs: u64,
        reason: String,
    ) -> String {
        let timer_id = format!("tmr-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);

        {
            let mut guard = self
                .scheduled_timers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                timer_id.clone(),
                ScheduledTimerEntry {
                    id: timer_id.clone(),
                    chat_id: chat_id.to_string(),
                    turn_seq,
                    delay_secs,
                    reason,
                    cancel_tx,
                },
            );
        }

        let state_clone = self.clone();
        let tid = timer_id.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = wait_for_cancel(&mut cancel_rx) => return,
                _ = tokio::time::sleep(Duration::from_secs(delay_secs)) => {}
            }

            let removed = {
                let mut guard = state_clone
                    .scheduled_timers
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&tid)
            };

            if let Some(entry) = removed {
                let notice = ScheduledWakeupNotice {
                    timer_id: entry.id,
                    chat_id: entry.chat_id,
                    turn_seq: entry.turn_seq,
                    delay_secs: entry.delay_secs,
                    reason: entry.reason,
                };
                crate::api::chat_stream::handle_timer_wakeup(state_clone, notice);
            }
        });

        timer_id
    }

    /// Returns the number of currently active (counting down) scheduled timers for `chat_id`.
    #[cfg(test)]
    pub fn active_scheduled_timer_count(&self, chat_id: &str) -> usize {
        let guard = self
            .scheduled_timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.values().filter(|e| e.chat_id == chat_id).count()
    }

    /// Drops any queued wakeup items and cancels active scheduled timers for `chat_id` (e.g. when stopped or deleted).
    pub fn clear_pending_wakeups(&self, chat_id: &str) {
        {
            let mut guard = self
                .pending_wakeups
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(chat_id);
        }

        let cancelled = {
            let mut timers = self
                .scheduled_timers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ids: Vec<String> = timers
                .iter()
                .filter(|(_, entry)| entry.chat_id == chat_id)
                .map(|(id, _)| id.clone())
                .collect();
            let mut removed = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(entry) = timers.remove(&id) {
                    removed.push(entry);
                }
            }
            removed
        };

        for entry in cancelled {
            let _ = entry.cancel_tx.send(true);
        }
    }

    /// Marks `chat_id` as manually stopped so post-turn task verification does not auto-wake it until resumed.
    pub fn mark_chat_manually_stopped(&self, chat_id: &str) {
        let mut guard = self
            .manually_stopped_chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(chat_id.to_string());
    }

    /// Clears the manual-stop suppression flag on `chat_id` when the user starts a new turn.
    pub fn clear_chat_manually_stopped(&self, chat_id: &str) {
        let mut guard = self
            .manually_stopped_chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id);
    }

    /// Returns whether `chat_id` was manually stopped since the last user message.
    pub fn is_chat_manually_stopped(&self, chat_id: &str) -> bool {
        let guard = self
            .manually_stopped_chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.contains(chat_id)
    }

    /// Resets the consecutive zero-tool-call task verification counter for `chat_id`.
    pub fn reset_task_wakeup_streak(&self, chat_id: &str) {
        let mut guard = self
            .idle_task_wakeup_streaks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id);
    }

    /// Updates and returns the consecutive zero-tool-call task verification streak for `chat_id`.
    pub fn record_task_wakeup_turn_result(&self, chat_id: &str, used_tools: bool) -> usize {
        let mut guard = self
            .idle_task_wakeup_streaks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if used_tools {
            guard.remove(chat_id);
            0
        } else {
            let entry = guard.entry(chat_id.to_string()).or_insert(0);
            *entry += 1;
            *entry
        }
    }

    /// Cleans up in-memory manual-stop and task-wakeup tracking for a deleted chat.
    pub fn cleanup_chat_task_runtime(&self, chat_id: &str) {
        self.clear_chat_manually_stopped(chat_id);
        self.reset_task_wakeup_streak(chat_id);
    }

    /// Returns true if `chat_id` already has an active timer, `wake_on_exit` terminal, or running async subagent that will wake it.
    pub fn has_pending_autonomous_wake_sources(&self, chat_id: &str) -> bool {
        {
            let timers = self
                .scheduled_timers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if timers.values().any(|entry| entry.chat_id == chat_id) {
                return true;
            }
        }

        if self
            .terminals
            .list_summaries(Some(chat_id))
            .iter()
            .any(|t| t.status == crate::models::TerminalStatus::Running && t.wake_on_exit)
        {
            return true;
        }

        let notifying_peers: Vec<String> = {
            let comms = self
                .active_turn_comms
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            comms
                .iter()
                .filter(|(peer_id, comm)| {
                    peer_id.as_str() != chat_id
                        && !comm.sent_to.contains(chat_id)
                        && comm
                            .auto_notify_targets
                            .iter()
                            .any(|(target_id, _, _)| target_id == chat_id)
                })
                .map(|(peer_id, _)| peer_id.clone())
                .collect()
        };

        notifying_peers
            .iter()
            .any(|peer_id| self.is_generating(peer_id))
    }

    /// Removes any queued `WakeupNotice::Terminal` matching `terminal_id` across all chats.
    pub fn remove_pending_terminal_wakeup(&self, terminal_id: &str) {
        let mut guard = self
            .pending_wakeups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|_, queue| {
            queue.retain(|item| !matches!(item, WakeupNotice::Terminal(n) if n.id == terminal_id));
            !queue.is_empty()
        });
    }

    /// Drops queued terminal exit and timer notices spawned on `turn_seq >= min_turn_seq`,
    /// cancels active scheduled timers on `turn_seq >= min_turn_seq`, and drops agent notices with `origin_root_seq >= min_origin_root_seq`.
    pub fn clear_pending_wakeups_from_seq(
        &self,
        chat_id: &str,
        min_turn_seq: i64,
        min_origin_root_seq: Option<i64>,
    ) {
        {
            let mut guard = self
                .pending_wakeups
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(list) = guard.get_mut(chat_id) {
                list.retain(|item| match item {
                    WakeupNotice::Terminal(notice) => notice.turn_seq < min_turn_seq,
                    WakeupNotice::Timer(notice) => notice.turn_seq < min_turn_seq,
                    WakeupNotice::Agent(notice) => match (min_origin_root_seq, notice.origin_root_seq) {
                        (Some(cutoff), Some(origin)) => origin < cutoff,
                        _ => false,
                    },
                    WakeupNotice::TaskVerification(_) => false,
                });
                if list.is_empty() {
                    guard.remove(chat_id);
                }
            }
        }

        let cancelled = {
            let mut timers = self
                .scheduled_timers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ids: Vec<String> = timers
                .iter()
                .filter(|(_, entry)| entry.chat_id == chat_id && entry.turn_seq >= min_turn_seq)
                .map(|(id, _)| id.clone())
                .collect();
            let mut removed = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(entry) = timers.remove(&id) {
                    removed.push(entry);
                }
            }
            removed
        };

        for entry in cancelled {
            let _ = entry.cancel_tx.send(true);
        }
    }

    /// Resets per-turn communication state at the start of an active turn on `chat_id`.
    pub fn reset_turn_comm(&self, chat_id: &str) {
        let mut guard = self
            .active_turn_comms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(chat_id.to_string(), TurnCommState::default());
    }

    /// Ensures a `TurnCommState` entry exists without wiping preserved waiters on a steered handoff.
    pub fn ensure_turn_comm(&self, chat_id: &str) {
        let mut guard = self
            .active_turn_comms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.entry(chat_id.to_string()).or_default();
    }

    /// Detaches a synchronous `Spawn_Subagent` / `Send_Agent_Message` waiter when the caller is steered,
    /// leaving the target agent running and promoting completion auto-notification so replies are never lost.
    pub fn detach_sync_waiter(
        &self,
        waiter_id: &str,
        waiter_name: &str,
        target_id: &str,
        origin_root_seq: Option<i64>,
        shared_tx: &SharedReplySender,
        notify_on_finish: bool,
    ) -> Option<String> {
        {
            let mut wakeups = self
                .pending_wakeups
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(queue) = wakeups.get_mut(target_id) {
                for item in queue.iter_mut() {
                    if let WakeupNotice::Agent(notice) = item {
                        if notice
                            .reply_tx
                            .as_ref()
                            .is_some_and(|tx| Arc::ptr_eq(tx, shared_tx))
                        {
                            notice.reply_tx = None;
                            if notify_on_finish {
                                notice.notify_sender_on_finish = true;
                            }
                        }
                    }
                }
            }
        }

        let mut comms = self
            .active_turn_comms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = comms.get_mut(target_id)?;

        let mut buffered_reply = None;
        if let Some(waiters) = entry.sync_waiters.get_mut(waiter_id) {
            waiters.retain(|tx| !Arc::ptr_eq(tx, shared_tx));
            if waiters.is_empty() {
                entry.sync_waiters.remove(waiter_id);
                if let Some(replies) = entry.explicit_replies_for_waiters.remove(waiter_id) {
                    if !replies.is_empty() {
                        buffered_reply = Some(replies.join("\n\n"));
                    }
                }
            }
        }

        if notify_on_finish
            && !entry
                .auto_notify_targets
                .iter()
                .any(|(sid, _, _)| sid == waiter_id)
        {
            entry.auto_notify_targets.push((
                waiter_id.to_string(),
                waiter_name.to_string(),
                origin_root_seq,
            ));
        }

        buffered_reply
    }

    /// Registers incoming `AgentInboxNotice` callbacks into the active turn's communication state.
    pub fn attach_agent_notices_to_turn(&self, chat_id: &str, notices: &[AgentInboxNotice]) {
        if notices.is_empty() {
            return;
        }
        let mut guard = self
            .active_turn_comms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(chat_id.to_string()).or_default();
        for notice in notices {
            if let Some(ref tx) = notice.reply_tx {
                entry
                    .sync_waiters
                    .entry(notice.sender_chat_id.clone())
                    .or_default()
                    .push(Arc::clone(tx));
            }
            if notice.notify_sender_on_finish {
                let already = entry
                    .auto_notify_targets
                    .iter()
                    .any(|(sid, _, _)| sid == &notice.sender_chat_id);
                if !already {
                    entry.auto_notify_targets.push((
                        notice.sender_chat_id.clone(),
                        notice.sender_name.clone(),
                        notice.origin_root_seq,
                    ));
                }
            }
        }
    }

    /// Records an outgoing `Send_Agent_Message` during `sender_chat_id`'s active turn.
    /// Returns `true` if `recipient_chat_id` is already synchronously awaiting this turn.
    pub fn record_outgoing_agent_message(
        &self,
        sender_chat_id: &str,
        recipient_chat_id: &str,
        content: &str,
        caller_is_waiting_for_reply: bool,
    ) -> bool {
        let mut guard = self
            .active_turn_comms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard.entry(sender_chat_id.to_string()).or_default();
        entry.sent_to.insert(recipient_chat_id.to_string());

        if !caller_is_waiting_for_reply && entry.sync_waiters.contains_key(recipient_chat_id) {
            entry
                .explicit_replies_for_waiters
                .entry(recipient_chat_id.to_string())
                .or_default()
                .push(content.to_string());
            return true;
        }
        false
    }

    /// Takes and clears the active turn's communication state when the turn finishes.
    pub fn take_turn_comm(&self, chat_id: &str) -> TurnCommState {
        let mut guard = self
            .active_turn_comms
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id).unwrap_or_default()
    }

    /// Registers a `waiter -> target` edge if it does not introduce a cycle in the active wait graph.
    pub fn try_begin_agent_wait(
        &self,
        waiter_id: &str,
        target_id: &str,
    ) -> Option<AgentWaitGuard> {
        if waiter_id == target_id {
            return None;
        }
        let mut guard = self
            .agent_wait_edges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let mut visited = HashSet::new();
        let mut queue = vec![target_id.to_string()];
        visited.insert(target_id.to_string());
        while let Some(node) = queue.pop() {
            if let Some(neighbors) = guard.get(&node) {
                for next in neighbors.keys() {
                    if next == waiter_id {
                        return None;
                    }
                    if visited.insert(next.clone()) {
                        queue.push(next.clone());
                    }
                }
            }
        }

        *guard
            .entry(waiter_id.to_string())
            .or_default()
            .entry(target_id.to_string())
            .or_insert(0) += 1;

        Some(AgentWaitGuard {
            waiter_id: waiter_id.to_string(),
            target_id: target_id.to_string(),
            edges: Arc::clone(&self.agent_wait_edges),
        })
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

        let (hard_tx, hard_rx) = watch::channel(false);
        let (steer_tx, steer_rx) = watch::channel(false);
        let (llm_tx, llm_rx) = watch::channel(false);
        guard.insert(
            chat_id.to_string(),
            ActiveTurnEntry {
                hard_cancel_tx: hard_tx,
                steer_interrupt_tx: steer_tx,
                llm_cancel_tx: llm_tx,
                waiters: VecDeque::new(),
            },
        );

        Ok(TurnPermit {
            chat_id: chat_id.to_string(),
            active_turns: Arc::clone(&self.active_turns),
            hard_rx,
            steer_rx,
            llm_rx,
        })
    }

    /// Acquires a turn permit for a user message: starts immediately if idle, or triggers a smart steer
    /// interrupt on the active turn (aborting LLM stream and subagent waits while letting active tools finish)
    /// and awaits direct FIFO permit handoff.
    pub async fn acquire_turn_with_steer(&self, chat_id: &str) -> Result<(TurnPermit, bool), AppError> {
        let waiter_rx = {
            let mut guard = self
                .active_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if let Some(entry) = guard.get_mut(chat_id) {
                let _ = entry.steer_interrupt_tx.send(true);
                let _ = entry.llm_cancel_tx.send(true);
                let (tx, rx) = oneshot::channel();
                entry.waiters.push_back(tx);
                rx
            } else {
                let (hard_tx, hard_rx) = watch::channel(false);
                let (steer_tx, steer_rx) = watch::channel(false);
                let (llm_tx, llm_rx) = watch::channel(false);
                guard.insert(
                    chat_id.to_string(),
                    ActiveTurnEntry {
                        hard_cancel_tx: hard_tx,
                        steer_interrupt_tx: steer_tx,
                        llm_cancel_tx: llm_tx,
                        waiters: VecDeque::new(),
                    },
                );
                return Ok((
                    TurnPermit {
                        chat_id: chat_id.to_string(),
                        active_turns: Arc::clone(&self.active_turns),
                        hard_rx,
                        steer_rx,
                        llm_rx,
                    },
                    false,
                ));
            }
        };

        let permit = waiter_rx.await.map_err(|_| {
            AppError::Conflict(format!("Generation for chat {chat_id} was stopped"))
        })?;
        Ok((permit, true))
    }

    /// Signals hard cancellation for an active turn on `chat_id` and drops queued steer handoffs.
    pub fn stop_turn(&self, chat_id: &str) -> bool {
        self.choices.cancel_chat(chat_id);

        let mut guard = self
            .active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Some(entry) = guard.get_mut(chat_id) {
            let _ = entry.hard_cancel_tx.send(true);
            let _ = entry.steer_interrupt_tx.send(true);
            let _ = entry.llm_cancel_tx.send(true);
            entry.waiters.clear();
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

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

impl TurnPermit {
    /// Returns a watch receiver that flips to `true` when hard `stop_turn` is called.
    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.hard_rx.clone()
    }

    /// Returns a watch receiver that flips to `true` on either smart user steer or hard stop.
    pub fn subscribe_steer(&self) -> watch::Receiver<bool> {
        self.steer_rx.clone()
    }

    /// Returns a watch receiver that aborts the in-flight LLM stream on either smart steer or hard stop.
    pub fn subscribe_llm_cancel(&self) -> watch::Receiver<bool> {
        self.llm_rx.clone()
    }

    /// Returns true if hard stop (`stop_turn`) was requested for this turn.
    pub fn is_hard_stopped(&self) -> bool {
        *self.hard_rx.borrow()
    }

    /// Returns true if at least one follow-up user turn is queued waiting for permit handoff.
    pub fn has_waiting_handoff(&self) -> bool {
        let guard = self
            .active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(&self.chat_id)
            .is_some_and(|entry| entry.waiters.iter().any(|w| !w.is_closed()))
    }
}

impl Drop for TurnPermit {
    fn drop(&mut self) {
        let mut guard = self
            .active_turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = guard.get_mut(&self.chat_id) else {
            return;
        };

        while let Some(waiter_tx) = entry.waiters.pop_front() {
            if waiter_tx.is_closed() {
                continue;
            }
            let has_more_waiters = entry.waiters.iter().any(|w| !w.is_closed());
            let (hard_tx, hard_rx) = watch::channel(false);
            let (steer_tx, steer_rx) = watch::channel(has_more_waiters);
            let (llm_tx, llm_rx) = watch::channel(has_more_waiters);
            entry.hard_cancel_tx = hard_tx;
            entry.steer_interrupt_tx = steer_tx;
            entry.llm_cancel_tx = llm_tx;
            let next_permit = TurnPermit {
                chat_id: self.chat_id.clone(),
                active_turns: Arc::clone(&self.active_turns),
                hard_rx,
                steer_rx,
                llm_rx,
            };
            if waiter_tx.send(next_permit).is_ok() {
                return;
            }
        }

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

    fn sample_notice(id: &str, chat_id: &str) -> WakeupNotice {
        WakeupNotice::Terminal(TerminalExitNotice {
            id: id.to_string(),
            chat_id: chat_id.to_string(),
            turn_seq: 1,
            command: "echo hi".to_string(),
            cwd: "C:\\work".to_string(),
            exit_code: 0,
            duration_ms: 12,
            output: "hi".to_string(),
        })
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
        assert!(matches!(&taken[0], WakeupNotice::Terminal(t) if t.id == "t1"));
        assert!(matches!(&taken[1], WakeupNotice::Terminal(t) if t.id == "t2"));
        assert!(state.take_pending_wakeups("chat-1").is_empty());

        state.clear_pending_wakeups("chat-2");
        assert!(state.take_pending_wakeups("chat-2").is_empty());
    }

    #[tokio::test]
    async fn agent_wait_graph_allows_fanout_and_rejects_cycles() {
        let state = test_state().await;
        let g_ab = state.try_begin_agent_wait("a", "b").expect("a -> b ok");
        let g_ac = state.try_begin_agent_wait("a", "c").expect("a -> c parallel fanout ok");
        let g_bc = state.try_begin_agent_wait("b", "c").expect("b -> c diamond ok");

        assert!(state.try_begin_agent_wait("b", "a").is_none());
        assert!(state.try_begin_agent_wait("c", "a").is_none());

        drop(g_ab);
        drop(g_bc);
        assert!(state.try_begin_agent_wait("c", "a").is_none());

        drop(g_ac);
        assert!(state.try_begin_agent_wait("c", "a").is_some());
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
        let seq4 = state.record_and_broadcast_turn_event(
            "chat-1",
            "run-1",
            false,
            "context_usage",
            serde_json::json!({ "context_tokens": 1234, "context_window": 256000 }),
            LiveTurnPatch::ContextTokens(1234),
        );
        assert_eq!((seq1, seq2, seq3, seq4), (1, 2, 3, 4));

        let (mut rx, active) = state.subscribe_with_active_turns();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].last_seq, 4);
        assert_eq!(active[0].active_stage, StageName::Thinking);
        assert_eq!(active[0].thinking, "step 1");
        assert_eq!(active[0].content, "hello");
        assert_eq!(active[0].blocks.len(), 2);
        assert_eq!(active[0].context_tokens, Some(1234));

        let done_seq = state.finish_live_turn_and_broadcast(
            "chat-1",
            "run-1",
            false,
            "done",
            serde_json::json!({ "stopped": false }),
        );
        assert_eq!(done_seq, 5);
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
                assert_eq!(seq, 5);
                assert_eq!(event, "done");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn acquire_turn_with_steer_hands_off_fifo_and_preserves_hard_cancel() {
        let state = test_state().await;
        let (p1, was_steered_1) = state.acquire_turn_with_steer("chat-1").await.expect("p1");
        assert!(!was_steered_1);
        assert!(!p1.is_hard_stopped());
        assert!(!*p1.subscribe_steer().borrow());
        assert!(!*p1.subscribe_llm_cancel().borrow());

        let s2 = state.clone();
        let wait_2 = tokio::spawn(async move { s2.acquire_turn_with_steer("chat-1").await });
        tokio::task::yield_now().await;

        let s3 = state.clone();
        let wait_3 = tokio::spawn(async move { s3.acquire_turn_with_steer("chat-1").await });
        tokio::task::yield_now().await;

        assert!(!p1.is_hard_stopped());
        assert!(*p1.subscribe_steer().borrow());
        assert!(*p1.subscribe_llm_cancel().borrow());
        assert!(p1.has_waiting_handoff());

        drop(p1);
        let (p2, was_steered_2) = wait_2.await.expect("join 2").expect("p2");
        assert!(was_steered_2);
        assert!(state.is_generating("chat-1"));
        assert!(!p2.is_hard_stopped());
        // p3 is still waiting behind p2, so p2 starts pre-steered.
        assert!(*p2.subscribe_steer().borrow());
        assert!(p2.has_waiting_handoff());

        drop(p2);
        let (p3, was_steered_3) = wait_3.await.expect("join 3").expect("p3");
        assert!(was_steered_3);
        assert!(!p3.is_hard_stopped());
        assert!(!*p3.subscribe_steer().borrow());
        assert!(!p3.has_waiting_handoff());

        drop(p3);
        assert!(!state.is_generating("chat-1"));
    }

    #[tokio::test]
    async fn detach_sync_waiter_promotes_auto_notify_and_returns_buffered_reply() {
        let state = test_state().await;
        state.reset_turn_comm("sub-1");

        let (tx, _rx) = oneshot::channel::<AgentWaitOutcome>();
        let shared_tx = Arc::new(Mutex::new(Some(tx)));
        let notice = AgentInboxNotice {
            sender_chat_id: "main-1".to_string(),
            sender_name: "main".to_string(),
            recipient_chat_id: "sub-1".to_string(),
            content: "task".to_string(),
            origin_root_seq: Some(1),
            is_auto_finish: false,
            notify_sender_on_finish: false,
            reply_tx: Some(Arc::clone(&shared_tx)),
        };
        state.attach_agent_notices_to_turn("sub-1", &[notice]);

        assert!(state.record_outgoing_agent_message("sub-1", "main-1", "early reply", false));

        let buffered = state.detach_sync_waiter(
            "main-1",
            "main",
            "sub-1",
            Some(1),
            &shared_tx,
            true,
        );
        assert_eq!(buffered.as_deref(), Some("early reply"));

        // Subsequent Send_Agent_Message must not be blackholed into sync_waiters.
        assert!(!state.record_outgoing_agent_message("sub-1", "main-1", "later msg", false));

        let comm = state.take_turn_comm("sub-1");
        assert!(!comm.sync_waiters.contains_key("main-1"));
        assert_eq!(comm.auto_notify_targets.len(), 1);
        assert_eq!(comm.auto_notify_targets[0].0, "main-1");
    }

    #[tokio::test]
    async fn clear_pending_wakeups_and_from_seq_cancel_scheduled_timers_and_filter_timer_notices() {
        let state = test_state().await;

        let t1 = state.schedule_wakeup("chat-1", 2, 3600, "early timer".to_string());
        let t2 = state.schedule_wakeup("chat-1", 5, 3600, "later timer".to_string());
        let t3 = state.schedule_wakeup("chat-2", 1, 3600, "other chat timer".to_string());
        assert!(t1.starts_with("tmr-"));
        assert!(t2.starts_with("tmr-"));
        assert!(t3.starts_with("tmr-"));
        assert_eq!(state.active_scheduled_timer_count("chat-1"), 2);
        assert_eq!(state.active_scheduled_timer_count("chat-2"), 1);

        state.enqueue_wakeup(
            "chat-1",
            WakeupNotice::Timer(ScheduledWakeupNotice {
                timer_id: "tmr-queued-1".to_string(),
                chat_id: "chat-1".to_string(),
                turn_seq: 2,
                delay_secs: 10,
                reason: "kept".to_string(),
            }),
        );
        state.enqueue_wakeup(
            "chat-1",
            WakeupNotice::Timer(ScheduledWakeupNotice {
                timer_id: "tmr-queued-2".to_string(),
                chat_id: "chat-1".to_string(),
                turn_seq: 5,
                delay_secs: 10,
                reason: "dropped on rewind".to_string(),
            }),
        );

        // Rewind from turn_seq = 4: keeps turn_seq 2 timer and notice, cancels turn_seq 5 timer and notice.
        state.clear_pending_wakeups_from_seq("chat-1", 4, Some(4));
        assert_eq!(state.active_scheduled_timer_count("chat-1"), 1);
        assert_eq!(state.active_scheduled_timer_count("chat-2"), 1);

        let remaining = state.take_pending_wakeups("chat-1");
        assert_eq!(remaining.len(), 1);
        assert!(matches!(
            &remaining[0],
            WakeupNotice::Timer(n) if n.timer_id == "tmr-queued-1" && n.turn_seq == 2
        ));

        // Re-enqueue a timer notice and verify full clear_pending_wakeups cancels remaining active timers.
        state.enqueue_wakeup(
            "chat-1",
            WakeupNotice::Timer(ScheduledWakeupNotice {
                timer_id: "tmr-queued-3".to_string(),
                chat_id: "chat-1".to_string(),
                turn_seq: 2,
                delay_secs: 10,
                reason: "dropped on stop".to_string(),
            }),
        );
        state.clear_pending_wakeups("chat-1");
        assert_eq!(state.active_scheduled_timer_count("chat-1"), 0);
        assert!(state.take_pending_wakeups("chat-1").is_empty());

        // chat-2 timer is untouched until cleared.
        assert_eq!(state.active_scheduled_timer_count("chat-2"), 1);
        state.clear_pending_wakeups("chat-2");
        assert_eq!(state.active_scheduled_timer_count("chat-2"), 0);
    }

    #[tokio::test]
    async fn selective_subscriber_registry_returns_meta_vs_full_snapshots_and_updates_watch() {
        let state = test_state().await;

        state.begin_live_turn("chat-watched", "run-w", Some(1));
        state.record_and_broadcast_turn_event(
            "chat-watched",
            "run-w",
            false,
            "content",
            serde_json::json!({ "delta": "watched content" }),
            LiveTurnPatch::Content {
                delta: "watched content",
            },
        );

        state.begin_live_turn("chat-unwatched", "run-u", Some(2));
        state.record_and_broadcast_turn_event(
            "chat-unwatched",
            "run-u",
            false,
            "thinking",
            serde_json::json!({ "delta": "heavy secret thought" }),
            LiveTurnPatch::Thinking {
                delta: "heavy secret thought",
            },
        );

        let (sub_id, watch_arc, _rx, initial_turns) =
            state.register_selective_subscriber(HashSet::from(["chat-watched".to_string()]));
        assert_eq!(initial_turns.len(), 2);

        let watched_snap = initial_turns
            .iter()
            .find(|t| t.chat_id == "chat-watched")
            .expect("watched snapshot");
        assert_eq!(watched_snap.content, "watched content");
        assert_eq!(watched_snap.blocks.len(), 1);

        let unwatched_snap = initial_turns
            .iter()
            .find(|t| t.chat_id == "chat-unwatched")
            .expect("unwatched meta snapshot");
        assert!(unwatched_snap.thinking.is_empty());
        assert!(unwatched_snap.content.is_empty());
        assert!(unwatched_snap.blocks.is_empty());
        assert_eq!(unwatched_snap.run_id, "run-u");
        assert_eq!(unwatched_snap.last_seq, 1);

        // Switching watch set to chat-unwatched hydrates its full snapshot.
        let updated = state
            .update_subscriber_watch(&sub_id, HashSet::from(["chat-unwatched".to_string()]))
            .expect("subscriber exists");
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].chat_id, "chat-unwatched");
        assert_eq!(updated[0].thinking, "heavy secret thought");
        assert!(watch_arc
            .read()
            .expect("read watch")
            .contains("chat-unwatched"));

        // Unregister cleans up and subsequent update returns None.
        state.unregister_selective_subscriber(&sub_id);
        assert!(state
            .update_subscriber_watch(&sub_id, HashSet::new())
            .is_none());
    }
}
