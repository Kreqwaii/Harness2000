use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant, UNIX_EPOCH},
};

use tokio::{
    sync::{broadcast, oneshot, watch, Notify},
    task::AbortHandle,
};

use crate::{
    attachments::AttachmentStore,
    error::AppError,
    mcp::McpManager,
    models::{
        append_turn_text_block, AgentActivityEntry, ChatSummary, FileChangeDto, GlobalEvent,
        LiveTurnSnapshot, MessageImageDto, StageName, StageTiming, SystemSettings,
        SystemUpdateStatus, TestNotificationResponse, TurnBlock, UpdateSystemSettingsRequest,
    },
    notifications::NotificationService,
    snapshots::SnapshotManager,
    tools::{
        approval::ApprovalRegistry,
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

/// Default maximum number of concurrently executing subagents before queueing.
pub const DEFAULT_MAX_CONCURRENT_SUBAGENTS: usize = 8;
pub const MIN_CONCURRENT_SUBAGENTS: usize = 1;
pub const MAX_CONCURRENT_SUBAGENTS: usize = 256;
pub const DEFAULT_COMPLETION_NOTIFICATIONS_ENABLED: bool = true;
pub const DEFAULT_COMPLETION_SOUND_ENABLED: bool = true;
pub const DEFAULT_COMPLETION_SOUND_VOLUME: u8 = 75;
pub const MAX_COMPLETION_SOUND_VOLUME: u8 = 100;
pub const DEFAULT_USAGE_GUARD_ENABLED: bool = false;
pub const SETTINGS_FILENAME: &str = "settings.json";
const MAX_CONCURRENT_SUBAGENTS_ENV: &str = "HARNESS_MAX_CONCURRENT_SUBAGENTS";

/// Process exit code signaling the supervisor launcher to swap staged binary and restart.
pub const GRACEFUL_RESTART_EXIT_CODE: i32 = 42;
const STAGED_EXE_FILENAME: &str = "harness2000_staged.exe";
const STAGED_EXE_ENV: &str = "HARNESS_STAGED_EXE";

const AGENT_ACTIVITY_BROADCAST_INTERVAL: Duration = Duration::from_secs(5);
const LIVE_MODELS_CACHE_TTL: Duration = Duration::from_secs(180);
const LIVE_MODELS_ERROR_RETRY_TTL: Duration = Duration::from_secs(60);
const LIVE_MODELS_FETCH_TIMEOUT: Duration = Duration::from_millis(2500);
const RESTART_NOTIFY_DELAY: Duration = Duration::from_millis(150);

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

/// Kind of autopilot task wakeup notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskWakeupKind {
    Continue,
    FinalVerification,
    Recovery,
}

/// Post-turn autopilot notice fired for incomplete tasks, final verification, or transient error recovery.
#[derive(Debug, Clone)]
pub struct TaskVerificationNotice {
    pub notice_id: String,
    pub kind: TaskWakeupKind,
    /// `(short_id, content, reopened, reopen_note)`
    pub tasks: Vec<(String, String, bool, Option<String>)>,
    pub pass_number: i64,
    pub retry_attempt: i64,
    pub retry_error: Option<String>,
}

/// Automatic recovery wakeup fired when an upstream content filter blocks a response
/// in a chat without active checklist tasks (rate-limited to 3 wakeups per 60s).
#[derive(Debug, Clone)]
pub struct FilterRecoveryNotice {
    pub notice_id: String,
    pub attempt: usize,
    pub max_attempts: usize,
    pub error: String,
}

/// Unified wakeup item queued when a chat is busy or idle.
#[derive(Debug, Clone)]
pub enum WakeupNotice {
    Terminal(TerminalExitNotice),
    Agent(AgentInboxNotice),
    Timer(ScheduledWakeupNotice),
    TaskVerification(TaskVerificationNotice),
    FilterRecovery(FilterRecoveryNotice),
}

/// Active background timer entry tracked while counting down.
pub struct ScheduledTimerEntry {
    pub id: String,
    pub chat_id: String,
    pub turn_seq: i64,
    pub delay_secs: u64,
    pub fires_at: Instant,
    pub fires_at_utc: String,
    pub reason: String,
    pub cancel_tx: watch::Sender<bool>,
}

/// Public snapshot of an active scheduled wakeup timer for a chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTimerInfo {
    pub id: String,
    pub remaining_secs: u64,
    pub delay_secs: u64,
    pub reason: Option<String>,
}

struct TurnActivity {
    last_activity_instant: Instant,
    last_activity_at_ms: i64,
    last_broadcast_instant: Option<Instant>,
}

struct QueuedSubagentEntry {
    id: u64,
    cancel_tx: watch::Sender<bool>,
    queued_since: Instant,
    queued_at_ms: i64,
}

struct SlotWaiter {
    entry_id: u64,
    tx: oneshot::Sender<SubagentSlotPermit>,
}

struct SubagentSlotPool {
    max_slots: usize,
    in_use: usize,
    wait_order: VecDeque<String>,
    waiters_by_root: HashMap<String, VecDeque<SlotWaiter>>,
}

/// RAII concurrency slot held only while a subagent executes an upstream LLM request
/// (never held across tool execution or synchronous inter-agent waits).
pub struct SubagentSlotPermit {
    pool: Arc<Mutex<SubagentSlotPool>>,
    armed: bool,
}

impl Drop for SubagentSlotPermit {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        release_subagent_slot(&self.pool);
    }
}

fn pop_next_waiter_locked(guard: &mut SubagentSlotPool) -> Option<SlotWaiter> {
    loop {
        let root_id = guard.wait_order.pop_front()?;
        let next_waiter = guard
            .waiters_by_root
            .get_mut(&root_id)
            .and_then(VecDeque::pop_front);
        if guard
            .waiters_by_root
            .get(&root_id)
            .is_some_and(VecDeque::is_empty)
        {
            guard.waiters_by_root.remove(&root_id);
        } else {
            guard.wait_order.push_back(root_id);
        }
        if let Some(waiter) = next_waiter {
            return Some(waiter);
        }
    }
}

fn release_subagent_slot(pool: &Arc<Mutex<SubagentSlotPool>>) {
    let mut guard = pool
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.in_use > guard.max_slots {
        guard.in_use = guard.in_use.saturating_sub(1);
        return;
    }
    while let Some(waiter) = pop_next_waiter_locked(&mut guard) {
        let permit = SubagentSlotPermit {
            pool: Arc::clone(pool),
            armed: true,
        };
        match waiter.tx.send(permit) {
            Ok(()) => return,
            Err(mut returned) => {
                // Disarm before dropping so Drop never re-locks `pool` recursively.
                returned.armed = false;
                drop(returned);
            }
        }
    }
    guard.in_use = guard.in_use.saturating_sub(1);
}

fn remove_slot_waiter(pool: &Arc<Mutex<SubagentSlotPool>>, root_chat_id: &str, entry_id: u64) {
    let mut guard = pool
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut became_empty = false;
    if let Some(queue) = guard.waiters_by_root.get_mut(root_chat_id) {
        queue.retain(|w| w.entry_id != entry_id);
        if queue.is_empty() {
            became_empty = true;
        }
    }
    if became_empty {
        guard.waiters_by_root.remove(root_chat_id);
        guard.wait_order.retain(|r| r != root_chat_id);
    }
}

type UpdateStatusKey = (bool, Option<u64>, bool, bool, bool, usize, bool);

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
    pub file_changes: Vec<FileChangeDto>,
}

impl ActiveTurnState {
    fn to_snapshot(&self, now: Instant, approvals: &ApprovalRegistry) -> LiveTurnSnapshot {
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
            file_changes: self.file_changes.clone(),
            pending_approvals: approvals.list_for_chat(&self.chat_id),
        }
    }

    fn to_meta_snapshot(&self, now: Instant, approvals: &ApprovalRegistry) -> LiveTurnSnapshot {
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
            file_changes: Vec::new(),
            pending_approvals: approvals.list_for_chat(&self.chat_id),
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
        images: &'a [MessageImageDto],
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

/// Cached model IDs per provider along with fetch timestamp (`None` records a recent failed fetch for retry backoff).
type LiveModelsCache = HashMap<String, (Instant, Option<Vec<String>>)>;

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
    pub task_waiting_chats: Arc<Mutex<HashMap<String, String>>>,
    pub task_retry_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    pub filter_retry_cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    pub filter_wakeup_timestamps: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
    pub turn_task_progress: Arc<Mutex<HashSet<String>>>,
    turn_activity: Arc<Mutex<HashMap<String, TurnActivity>>>,
    pub chat_consecutive_failures: Arc<Mutex<HashMap<String, (u32, String)>>>,
    subagent_slot_pool: Arc<Mutex<SubagentSlotPool>>,
    completion_notifications_enabled: Arc<AtomicBool>,
    completion_sound_enabled: Arc<AtomicBool>,
    completion_sound_volume: Arc<AtomicU8>,
    completion_sound_name: Arc<Mutex<Option<String>>>,
    usage_guard_enabled: Arc<AtomicBool>,
    notifications: NotificationService,
    queued_subagents: Arc<Mutex<HashMap<String, QueuedSubagentEntry>>>,
    queued_subagent_seq: Arc<AtomicU64>,
    provider_live_models: Arc<Mutex<LiveModelsCache>>,
    provider_live_models_refreshing: Arc<Mutex<HashSet<String>>>,
    pub restart_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    restart_requested_exit: Arc<AtomicBool>,
    restart_pending: Arc<AtomicBool>,
    auto_restart_when_idle: Arc<AtomicBool>,
    last_update_status_key: Arc<Mutex<Option<UpdateStatusKey>>>,
    pub active_turn_comms: Arc<Mutex<HashMap<String, TurnCommState>>>,
    pub agent_wait_edges: Arc<Mutex<HashMap<String, HashMap<String, usize>>>>,
    pub snapshots: SnapshotManager,
    pub attachments: AttachmentStore,
    pub choices: ChoiceRegistry,
    pub approvals: ApprovalRegistry,
    pub mcp: McpManager,
    pub stt: crate::stt::SttService,
    pub remote: Arc<crate::remote::RemoteManager>,
    pub usage_guard: crate::usage_guard::UsageGuardManager,
    pub file_changes: Arc<crate::db::file_changes::TurnFileTracker>,
    pub config_dir: PathBuf,
    pub server_port: u16,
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
    state: AppState,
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
        let (shutdown_tx, _) = watch::channel(false);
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
        let on_exit: ExitCallback = Arc::new(move |chat_id, turn_seq, tool_call_id| {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let snaps = exit_snapshots.clone();
                handle.spawn(async move {
                    snaps
                        .refresh_turn_snapshot_fresh(&chat_id, turn_seq)
                        .await;
                    if let Some(tid) = tool_call_id {
                        snaps.finalize_tool_snapshot(&chat_id, &tid).await;
                    }
                });
            }
        });

        let terminals = TerminalManager::new(on_event, on_wakeup, on_exit);
        let ps_pool = WarmPowershellPool::default();
        let choices = ChoiceRegistry::new();
        let approvals = ApprovalRegistry::new();
        let mcp = McpManager::new(db.clone(), http.clone());
        let remote = Arc::new(crate::remote::RemoteManager::disabled());
        let usage_guard = crate::usage_guard::UsageGuardManager::new(
            db.clone(),
            crate::usage_guard::UsageGuardConfig::from_env(),
        );

        let disk_settings = read_settings_from_file(&config_dir.join(SETTINGS_FILENAME));
        let max_concurrent_subagents = disk_settings
            .max_concurrent_subagents
            .unwrap_or_else(resolve_max_concurrent_subagents);
        let completion_notifications_enabled = disk_settings
            .completion_notifications_enabled
            .unwrap_or(DEFAULT_COMPLETION_NOTIFICATIONS_ENABLED);
        let completion_sound_enabled = disk_settings
            .completion_sound_enabled
            .unwrap_or(DEFAULT_COMPLETION_SOUND_ENABLED);
        let completion_sound_volume = disk_settings
            .completion_sound_volume
            .unwrap_or(DEFAULT_COMPLETION_SOUND_VOLUME)
            .min(MAX_COMPLETION_SOUND_VOLUME);
        let completion_sound_name = if crate::notifications::custom_sound_wav_path(&config_dir).is_file() {
            disk_settings.completion_sound_name.flatten()
        } else {
            None
        };
        let usage_guard_enabled = disk_settings
            .usage_guard_enabled
            .unwrap_or(DEFAULT_USAGE_GUARD_ENABLED);
        let _ = usage_guard.set_enabled(usage_guard_enabled);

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
            task_waiting_chats: Arc::new(Mutex::new(HashMap::new())),
            task_retry_cancels: Arc::new(Mutex::new(HashMap::new())),
            filter_retry_cancels: Arc::new(Mutex::new(HashMap::new())),
            filter_wakeup_timestamps: Arc::new(Mutex::new(HashMap::new())),
            turn_task_progress: Arc::new(Mutex::new(HashSet::new())),
            turn_activity: Arc::new(Mutex::new(HashMap::new())),
            chat_consecutive_failures: Arc::new(Mutex::new(HashMap::new())),
            subagent_slot_pool: Arc::new(Mutex::new(SubagentSlotPool {
                max_slots: max_concurrent_subagents,
                in_use: 0,
                wait_order: VecDeque::new(),
                waiters_by_root: HashMap::new(),
            })),
            completion_notifications_enabled: Arc::new(AtomicBool::new(
                completion_notifications_enabled,
            )),
            completion_sound_enabled: Arc::new(AtomicBool::new(completion_sound_enabled)),
            completion_sound_volume: Arc::new(AtomicU8::new(completion_sound_volume)),
            completion_sound_name: Arc::new(Mutex::new(completion_sound_name)),
            usage_guard_enabled: Arc::new(AtomicBool::new(usage_guard_enabled)),
            notifications: NotificationService::new(),
            queued_subagents: Arc::new(Mutex::new(HashMap::new())),
            queued_subagent_seq: Arc::new(AtomicU64::new(1)),
            provider_live_models: Arc::new(Mutex::new(HashMap::new())),
            provider_live_models_refreshing: Arc::new(Mutex::new(HashSet::new())),
            restart_notify: Arc::new(Notify::new()),
            shutdown_tx,
            restart_requested_exit: Arc::new(AtomicBool::new(false)),
            restart_pending: Arc::new(AtomicBool::new(false)),
            auto_restart_when_idle: Arc::new(AtomicBool::new(false)),
            last_update_status_key: Arc::new(Mutex::new(None)),
            active_turn_comms: Arc::new(Mutex::new(HashMap::new())),
            agent_wait_edges: Arc::new(Mutex::new(HashMap::new())),
            snapshots,
            attachments,
            choices,
            approvals,
            mcp,
            stt,
            remote,
            usage_guard,
            file_changes: Arc::new(crate::db::file_changes::TurnFileTracker::new()),
            config_dir,
            server_port: 0,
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

    /// Sets the local HTTP port this backend instance listens on (used to guard the localhost browser proxy).
    pub fn with_server_port(mut self, port: u16) -> Self {
        self.server_port = port;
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
                file_changes: Vec::new(),
            },
        );
    }

    pub fn set_live_turn_file_changes(
        &self,
        chat_id: &str,
        turn_seq: i64,
        file_changes: Vec<FileChangeDto>,
    ) {
        if let Ok(mut guard) = self.active_turn_snapshots.lock() {
            if let Some(entry) = guard.get_mut(chat_id) {
                if entry.after_seq == Some(turn_seq) || entry.after_seq.is_none() {
                    entry.file_changes = file_changes;
                }
            }
        }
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

    /// Clears the live turn's checkpoint `messages.id` when an empty rolled-back checkpoint is deleted.
    pub fn clear_live_turn_checkpoint_message_id(&self, chat_id: &str, run_id: &str) {
        let mut guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get_mut(chat_id).filter(|e| e.run_id == run_id) {
            entry.checkpoint_message_id = None;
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
                        images: Vec::new(),
                        truncated: None,
                    });
                }
                LiveTurnPatch::ToolCallResult {
                    id,
                    result,
                    is_error,
                    duration_ms,
                    image,
                    images,
                } => {
                    if let Some(TurnBlock::ToolCall {
                        result: res_slot,
                        is_error: err_slot,
                        duration_ms: dur_slot,
                        image: img_slot,
                        images: imgs_slot,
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
                        *imgs_slot = if images.len() > 1 {
                            images.to_vec()
                        } else {
                            Vec::new()
                        };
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
        drop(guard);
        self.touch_turn_activity(chat_id);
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
        guard
            .get(chat_id)
            .map(|entry| entry.to_snapshot(now, &self.approvals))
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
        let snapshots = guard
            .values()
            .map(|e| e.to_snapshot(now, &self.approvals))
            .collect();
        (rx, snapshots)
    }

    /// Snapshots all currently active turns (used for SSE lag resynchronization).
    pub fn snapshot_all_live_turns(&self) -> Vec<LiveTurnSnapshot> {
        let now = Instant::now();
        let guard = self
            .active_turn_snapshots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .values()
            .map(|e| e.to_snapshot(now, &self.approvals))
            .collect()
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
                    e.to_snapshot(now, &self.approvals)
                } else {
                    e.to_meta_snapshot(now, &self.approvals)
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
            .map(|e| e.to_snapshot(now, &self.approvals))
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
                    e.to_snapshot(now, &self.approvals)
                } else {
                    e.to_meta_snapshot(now, &self.approvals)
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
        let fires_at = Instant::now() + Duration::from_secs(delay_secs);
        let fires_at_utc =
            (chrono::Utc::now() + chrono::Duration::seconds(delay_secs as i64)).to_rfc3339();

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
                    fires_at,
                    fires_at_utc,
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

    /// Returns the RFC3339 fire timestamp of the earliest active `Schedule_Wakeup` timer for `chat_id`,
    /// or `None` if no real timer is currently armed.
    pub fn next_scheduled_wakeup_at(&self, chat_id: &str) -> Option<String> {
        let guard = self
            .scheduled_timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .values()
            .filter(|entry| entry.chat_id == chat_id)
            .min_by_key(|entry| entry.fires_at)
            .map(|entry| entry.fires_at_utc.clone())
    }

    /// Lists active scheduled wakeup timers for `chat_id`, sorted by remaining seconds.
    pub fn list_scheduled_wakeups(&self, chat_id: &str) -> Vec<ScheduledTimerInfo> {
        let now = Instant::now();
        let guard = self
            .scheduled_timers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut timers: Vec<ScheduledTimerInfo> = guard
            .values()
            .filter(|entry| entry.chat_id == chat_id)
            .map(|entry| {
                let reason = if entry.reason.trim().is_empty() {
                    None
                } else {
                    Some(entry.reason.clone())
                };
                ScheduledTimerInfo {
                    id: entry.id.clone(),
                    remaining_secs: entry.fires_at.saturating_duration_since(now).as_secs(),
                    delay_secs: entry.delay_secs,
                    reason,
                }
            })
            .collect();
        timers.sort_by(|a, b| a.remaining_secs.cmp(&b.remaining_secs).then_with(|| a.id.cmp(&b.id)));
        timers
    }

    /// Cancels a scheduled wakeup timer for `chat_id` matching exact `timer_id` or a unique prefix.
    pub fn cancel_scheduled_wakeup(&self, chat_id: &str, timer_id: &str) -> bool {
        let needle = timer_id.trim();
        if needle.is_empty() {
            return false;
        }

        let removed = {
            let mut timers = self
                .scheduled_timers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            let exact_key = timers
                .get(needle)
                .filter(|entry| entry.chat_id == chat_id)
                .map(|_| needle.to_string());

            let target_key = exact_key.or_else(|| {
                let mut matches: Vec<String> = timers
                    .iter()
                    .filter(|(id, entry)| {
                        entry.chat_id == chat_id
                            && (id.starts_with(needle)
                                || id
                                    .strip_prefix("tmr-")
                                    .is_some_and(|hex| hex.starts_with(needle)))
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                if matches.len() == 1 {
                    matches.pop()
                } else {
                    None
                }
            });

            target_key.and_then(|key| timers.remove(&key))
        };

        if let Some(entry) = removed {
            let _ = entry.cancel_tx.send(true);
            return true;
        }
        false
    }

    /// Cancels all active scheduled wakeup timers for `chat_id` and returns the count cancelled.
    pub fn cancel_all_scheduled_wakeups(&self, chat_id: &str) -> usize {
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

        let count = cancelled.len();
        for entry in cancelled {
            let _ = entry.cancel_tx.send(true);
        }
        count
    }

    /// Drops any queued wakeup items, clears task wait state, cancels queued subagent slots,
    /// and cancels active scheduled timers for `chat_id` (e.g. when stopped or deleted).
    pub fn clear_pending_wakeups(&self, chat_id: &str) {
        {
            let mut guard = self
                .pending_wakeups
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(chat_id);
        }

        self.clear_task_waiting(chat_id);
        self.cancel_task_retry(chat_id);
        self.cancel_filter_recovery(chat_id);
        self.cancel_queued_subagent(chat_id);
        let _ = self.cancel_all_scheduled_wakeups(chat_id);
    }

    /// Arms a cancellable transient-error recovery retry timer for `chat_id`.
    /// Replaces any existing pending retry timer for the same chat.
    pub fn schedule_task_retry(
        &self,
        chat_id: &str,
        delay_ms: u64,
        retry_attempt: i64,
        retry_error: Option<String>,
    ) {
        self.cancel_task_retry(chat_id);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        {
            let mut guard = self
                .task_retry_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(chat_id.to_string(), cancel_tx);
        }

        let state_clone = self.clone();
        let cid = chat_id.to_string();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = wait_for_cancel(&mut cancel_rx) => return,
                _ = tokio::time::sleep(Duration::from_millis(delay_ms.max(50))) => {}
            }

            {
                let mut guard = state_clone
                    .task_retry_cancels
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&cid);
            }

            if state_clone.is_chat_manually_stopped(&cid)
                || state_clone.task_waiting_reason(&cid).is_some()
                || state_clone.is_generating(&cid)
            {
                return;
            }

            let notice = WakeupNotice::TaskVerification(TaskVerificationNotice {
                notice_id: format!("rty-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
                kind: TaskWakeupKind::Recovery,
                tasks: Vec::new(),
                pass_number: 0,
                retry_attempt,
                retry_error,
            });
            crate::api::chat_stream::handle_wakeup_batch(state_clone, cid, vec![notice]).await;
        });
    }

    /// Cancels any active transient-error recovery retry timer for `chat_id`.
    pub fn cancel_task_retry(&self, chat_id: &str) -> bool {
        let removed = {
            let mut guard = self
                .task_retry_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(chat_id)
        };
        if let Some(cancel_tx) = removed {
            let _ = cancel_tx.send(true);
            true
        } else {
            false
        }
    }

    /// Maximum automatic no-task content-filter recovery wakeups allowed per sliding 60s window.
    pub const MAX_FILTER_WAKEUPS_PER_WINDOW: usize = 3;

    /// Records a filter-recovery wakeup attempt in a sliding `window` and returns the 1-based
    /// count within the window, or `None` if `MAX_FILTER_WAKEUPS_PER_WINDOW` (3) was already reached.
    pub fn try_record_filter_wakeup_at(
        &self,
        chat_id: &str,
        now: Instant,
        window: Duration,
    ) -> Option<usize> {
        let mut guard = self
            .filter_wakeup_timestamps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entries = guard.entry(chat_id.to_string()).or_default();
        while let Some(&oldest) = entries.front() {
            if now.saturating_duration_since(oldest) >= window {
                entries.pop_front();
            } else {
                break;
            }
        }
        if entries.len() >= Self::MAX_FILTER_WAKEUPS_PER_WINDOW {
            return None;
        }
        entries.push_back(now);
        Some(entries.len())
    }

    /// Arms a cancellable automatic recovery wakeup for a chat without active tasks after an
    /// upstream content-filter block. Rate-limited to at most 3 wakeups per 60 seconds per chat.
    pub fn schedule_filter_recovery_wakeup(&self, chat_id: &str, error: String) -> Option<usize> {
        let window_ms = std::env::var("HARNESS_FILTER_WAKEUP_WINDOW_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&ms| ms >= 100)
            .unwrap_or(60_000);
        let delay_ms = std::env::var("HARNESS_FILTER_WAKEUP_DELAY_MS")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&ms| ms >= 50)
            .unwrap_or(2_000);

        let attempt = self.try_record_filter_wakeup_at(
            chat_id,
            Instant::now(),
            Duration::from_millis(window_ms),
        )?;

        self.cancel_filter_recovery(chat_id);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        {
            let mut guard = self
                .filter_retry_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(chat_id.to_string(), cancel_tx);
        }

        let state_clone = self.clone();
        let cid = chat_id.to_string();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = wait_for_cancel(&mut cancel_rx) => return,
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }

            {
                let mut guard = state_clone
                    .filter_retry_cancels
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.remove(&cid);
            }

            if state_clone.is_chat_manually_stopped(&cid) || state_clone.is_generating(&cid) {
                return;
            }

            let notice = WakeupNotice::FilterRecovery(FilterRecoveryNotice {
                notice_id: format!("flt-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
                attempt,
                max_attempts: Self::MAX_FILTER_WAKEUPS_PER_WINDOW,
                error,
            });
            crate::api::chat_stream::handle_wakeup_batch(state_clone, cid, vec![notice]).await;
        });

        Some(attempt)
    }

    /// Cancels any pending automatic content-filter recovery timer for `chat_id`.
    pub fn cancel_filter_recovery(&self, chat_id: &str) -> bool {
        let removed = {
            let mut guard = self
                .filter_retry_cancels
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(chat_id)
        };
        if let Some(cancel_tx) = removed {
            let _ = cancel_tx.send(true);
            true
        } else {
            false
        }
    }

    /// Clears sliding-window filter-recovery timestamps for a deleted chat.
    pub fn clear_filter_wakeup_history(&self, chat_id: &str) {
        let mut guard = self
            .filter_wakeup_timestamps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id);
    }

    /// Clears the per-turn task progress marker at the start of a turn.
    pub fn clear_task_progress_in_turn(&self, chat_id: &str) {
        let mut guard = self
            .turn_task_progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id);
    }

    /// Records that the agent made real checklist progress (`add`/`complete`/`reopen`/`verify_pass`) during this turn.
    pub fn mark_task_progress_in_turn(&self, chat_id: &str) {
        let mut guard = self
            .turn_task_progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(chat_id.to_string());
    }

    /// Consumes and returns whether real checklist progress happened during the turn.
    pub fn take_task_progress_in_turn(&self, chat_id: &str) -> bool {
        let mut guard = self
            .turn_task_progress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id)
    }

    /// Marks `chat_id` as intentionally waiting on external work so task-verification auto-wakeup stays paused.
    pub fn set_task_waiting(&self, chat_id: &str, reason: String) {
        let mut guard = self
            .task_waiting_chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(chat_id.to_string(), reason);
    }

    /// Clears task wait state for `chat_id`, returning true if it was previously set.
    pub fn clear_task_waiting(&self, chat_id: &str) -> bool {
        let mut guard = self
            .task_waiting_chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id).is_some()
    }

    /// Returns the active task wait reason for `chat_id`, if any.
    pub fn task_waiting_reason(&self, chat_id: &str) -> Option<String> {
        let guard = self
            .task_waiting_chats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(chat_id).cloned()
    }

    /// Marks `chat_id` as manually stopped so post-turn task verification does not auto-wake it until resumed.
    pub fn mark_chat_manually_stopped(&self, chat_id: &str) {
        self.cancel_filter_recovery(chat_id);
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

    /// Cleans up in-memory manual-stop, task-wakeup, wait, retry, progress, and failure tracking for a deleted chat.
    pub fn cleanup_chat_task_runtime(&self, chat_id: &str) {
        self.clear_chat_manually_stopped(chat_id);
        self.reset_task_wakeup_streak(chat_id);
        self.clear_task_waiting(chat_id);
        self.cancel_task_retry(chat_id);
        self.cancel_filter_recovery(chat_id);
        self.clear_filter_wakeup_history(chat_id);
        self.clear_task_progress_in_turn(chat_id);
        self.clear_chat_turn_failure(chat_id);
    }

    /// Subscribes to the backend graceful-shutdown signal so long-lived SSE streams can close cleanly.
    pub fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown_tx.subscribe()
    }

    /// Signals all long-lived SSE streams to flush and close cleanly during server shutdown/restart.
    pub fn signal_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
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
                    WakeupNotice::TaskVerification(_) | WakeupNotice::FilterRecovery(_) => false,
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
        let permit = {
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

            TurnPermit {
                chat_id: chat_id.to_string(),
                active_turns: Arc::clone(&self.active_turns),
                state: self.clone(),
                hard_rx,
                steer_rx,
                llm_rx,
            }
        };

        self.clear_turn_activity(chat_id);
        self.touch_turn_activity(chat_id);
        self.notify_update_status_if_restart_pending();
        Ok(permit)
    }

    /// Acquires a turn permit for a user message: starts immediately if idle, or triggers a smart steer
    /// interrupt on the active turn (aborting LLM stream and subagent waits while letting active tools finish)
    /// and awaits direct FIFO permit handoff.
    pub async fn acquire_turn_with_steer(&self, chat_id: &str) -> Result<(TurnPermit, bool), AppError> {
        let maybe_immediate = {
            let mut guard = self
                .active_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if let Some(entry) = guard.get_mut(chat_id) {
                let _ = entry.steer_interrupt_tx.send(true);
                let _ = entry.llm_cancel_tx.send(true);
                let (tx, rx) = oneshot::channel();
                entry.waiters.push_back(tx);
                Err(rx)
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
                Ok(TurnPermit {
                    chat_id: chat_id.to_string(),
                    active_turns: Arc::clone(&self.active_turns),
                    state: self.clone(),
                    hard_rx,
                    steer_rx,
                    llm_rx,
                })
            }
        };

        let waiter_rx = match maybe_immediate {
            Ok(permit) => {
                self.clear_turn_activity(chat_id);
                self.touch_turn_activity(chat_id);
                self.notify_update_status_if_restart_pending();
                return Ok((permit, false));
            }
            Err(rx) => rx,
        };

        let permit = waiter_rx.await.map_err(|_| {
            AppError::Conflict(format!("Generation for chat {chat_id} was stopped"))
        })?;
        Ok((permit, true))
    }

    /// Signals hard cancellation for an active turn or queued subagent on `chat_id` and drops queued steer handoffs.
    pub fn stop_turn(&self, chat_id: &str) -> bool {
        self.choices.cancel_chat(chat_id);
        let cancelled_approvals = self.approvals.cancel_chat(chat_id);
        for info in cancelled_approvals {
            self.broadcast_event(GlobalEvent::ToolApprovalResolved {
                chat_id: info.chat_id,
                tool_call_id: info.tool_call_id,
                decision: "cancelled".to_string(),
            });
        }
        let cancelled_queued = self.cancel_queued_subagent(chat_id);

        let stopped_active = {
            let mut guard = self
                .active_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());

            if let Some(entry) = guard.get_mut(chat_id) {
                let _ = entry.hard_cancel_tx.send(true);
                let _ = entry.steer_interrupt_tx.send(true);
                let _ = entry.llm_cancel_tx.send(true);
                entry.waiters.clear();
                true
            } else {
                false
            }
        };

        stopped_active || cancelled_queued
    }

    /// Cancels all active turns and queued subagents when the process begins graceful shutdown/restart
    /// so detached background tasks stop touching SQLite before WAL checkpoint and pool close.
    pub fn cancel_all_active_turns_for_shutdown(&self) {
        let mut ids: Vec<String> = {
            let guard = self
                .active_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.keys().cloned().collect()
        };
        {
            let guard = self
                .queued_subagents
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for id in guard.keys() {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        }
        for id in ids {
            self.stop_turn(&id);
        }
    }

    /// Updates last activity timestamps for `chat_id` and emits a throttled `AgentActivity` SSE event (every ~5s or on first touch).
    pub fn touch_turn_activity(&self, chat_id: &str) {
        let now = Instant::now();
        let now_ms = chrono::Utc::now().timestamp_millis();

        let should_broadcast = {
            let mut guard = self
                .turn_activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = guard
                .entry(chat_id.to_string())
                .or_insert(TurnActivity {
                    last_activity_instant: now,
                    last_activity_at_ms: now_ms,
                    last_broadcast_instant: None,
                });
            entry.last_activity_instant = now;
            entry.last_activity_at_ms = now_ms;

            let emit = entry
                .last_broadcast_instant
                .is_none_or(|prev| now.duration_since(prev) >= AGENT_ACTIVITY_BROADCAST_INTERVAL);
            if emit {
                entry.last_broadcast_instant = Some(now);
            }
            emit
        };

        if should_broadcast {
            let queued = self.is_subagent_queued(chat_id);
            self.broadcast_event(GlobalEvent::AgentActivity {
                chat_id: chat_id.to_string(),
                last_activity_at_ms: now_ms,
                queued,
            });
        }
    }

    /// Clears tracked turn activity for `chat_id` when its generation finishes.
    pub fn clear_turn_activity(&self, chat_id: &str) {
        let mut guard = self
            .turn_activity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id);
    }

    /// Returns how many seconds have elapsed since the last recorded activity on `chat_id`.
    pub fn turn_silent_secs(&self, chat_id: &str) -> Option<u64> {
        let guard = self
            .turn_activity
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(chat_id)
            .map(|entry| entry.last_activity_instant.elapsed().as_secs())
    }

    /// Lists activity/silence entries for all currently active and queued generating chats.
    pub fn list_generating_activity(&self) -> Vec<AgentActivityEntry> {
        let now_ms = chrono::Utc::now().timestamp_millis();

        let active_ids: Vec<String> = {
            let guard = self
                .active_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.keys().cloned().collect()
        };
        let active_set: HashSet<String> = active_ids.iter().cloned().collect();

        let active_timings: HashMap<String, (u64, i64)> = {
            let guard = self
                .turn_activity
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active_ids
                .iter()
                .filter_map(|id| {
                    guard.get(id).map(|entry| {
                        (
                            id.clone(),
                            (
                                entry.last_activity_instant.elapsed().as_secs(),
                                entry.last_activity_at_ms,
                            ),
                        )
                    })
                })
                .collect()
        };

        let queued_map: HashMap<String, (u64, i64)> = {
            let guard = self
                .queued_subagents
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .iter()
                .map(|(id, entry)| {
                    (
                        id.clone(),
                        (entry.queued_since.elapsed().as_secs(), entry.queued_at_ms),
                    )
                })
                .collect()
        };

        let mut entries = Vec::with_capacity(active_ids.len() + queued_map.len());
        for chat_id in active_ids {
            if let Some(&(silent_secs, last_activity_at_ms)) = queued_map.get(&chat_id) {
                entries.push(AgentActivityEntry {
                    chat_id,
                    silent_secs,
                    last_activity_at_ms,
                    queued: true,
                });
            } else {
                let (silent_secs, last_activity_at_ms) = active_timings
                    .get(&chat_id)
                    .copied()
                    .unwrap_or((0, now_ms));
                entries.push(AgentActivityEntry {
                    chat_id,
                    silent_secs,
                    last_activity_at_ms,
                    queued: false,
                });
            }
        }
        for (chat_id, (silent_secs, last_activity_at_ms)) in queued_map {
            if active_set.contains(&chat_id) {
                continue;
            }
            entries.push(AgentActivityEntry {
                chat_id,
                silent_secs,
                last_activity_at_ms,
                queued: true,
            });
        }

        entries.sort_by(|a, b| {
            a.queued
                .cmp(&b.queued)
                .then_with(|| b.silent_secs.cmp(&a.silent_secs))
                .then_with(|| a.chat_id.cmp(&b.chat_id))
        });
        entries
    }

    /// Increments and returns the consecutive turn failure count for `chat_id`, saving the latest error.
    pub fn record_chat_turn_failure(&self, chat_id: &str, error: &str) -> u32 {
        let mut guard = self
            .chat_consecutive_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = guard
            .entry(chat_id.to_string())
            .or_insert_with(|| (0, String::new()));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = error.to_string();
        entry.0
    }

    /// Clears the consecutive turn failure counter for `chat_id` after a successful turn or reset.
    pub fn clear_chat_turn_failure(&self, chat_id: &str) {
        let mut guard = self
            .chat_consecutive_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_id);
    }

    /// Returns the consecutive failure count and last error message for `chat_id`, if any.
    pub fn chat_consecutive_failures(&self, chat_id: &str) -> Option<(u32, String)> {
        let guard = self
            .chat_consecutive_failures
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(chat_id).cloned()
    }

    /// Returns the path to `config/settings.json`.
    pub fn settings_file_path(&self) -> PathBuf {
        self.config_dir.join(SETTINGS_FILENAME)
    }

    /// Updates the live subagent concurrency ceiling, immediately waking round-robin waiters
    /// if capacity grew. Excess in-flight slots drain naturally on drop when capacity shrinks.
    pub fn apply_max_concurrent_subagents(&self, value: usize) -> usize {
        let clamped = value.clamp(MIN_CONCURRENT_SUBAGENTS, MAX_CONCURRENT_SUBAGENTS);
        let mut guard = self
            .subagent_slot_pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.max_slots = clamped;
        while guard.in_use < guard.max_slots {
            let Some(waiter) = pop_next_waiter_locked(&mut guard) else {
                break;
            };
            let permit = SubagentSlotPermit {
                pool: Arc::clone(&self.subagent_slot_pool),
                armed: true,
            };
            match waiter.tx.send(permit) {
                Ok(()) => {
                    guard.in_use += 1;
                }
                Err(mut returned) => {
                    returned.armed = false;
                    drop(returned);
                }
            }
        }
        clamped
    }

    /// Hot-reloads editable runtime settings from `config/settings.json` if present and valid.
    pub fn sync_subagent_settings_from_disk(&self) -> usize {
        let disk = read_settings_from_file(&self.settings_file_path());
        if let Some(enabled) = disk.completion_notifications_enabled {
            self.completion_notifications_enabled
                .store(enabled, Ordering::Release);
        }
        if let Some(sound) = disk.completion_sound_enabled {
            self.completion_sound_enabled
                .store(sound, Ordering::Release);
        }
        if let Some(volume) = disk.completion_sound_volume {
            self.completion_sound_volume
                .store(volume.min(MAX_COMPLETION_SOUND_VOLUME), Ordering::Release);
        }
        if let Some(usage_enabled) = disk.usage_guard_enabled {
            self.usage_guard_enabled
                .store(usage_enabled, Ordering::Release);
            if let Some(status) = self.usage_guard.set_enabled(usage_enabled) {
                self.broadcast_event(GlobalEvent::UsageGuardUpdated { status });
            }
        }
        let custom_exists = crate::notifications::custom_sound_wav_path(&self.config_dir).is_file();
        let mut name_guard = self
            .completion_sound_name
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !custom_exists {
            *name_guard = None;
        } else if let Some(from_disk) = disk.completion_sound_name {
            *name_guard = from_disk;
        } else if name_guard.is_none() {
            *name_guard = Some(crate::notifications::CUSTOM_SOUND_FILENAME.to_string());
        }
        drop(name_guard);

        if let Some(from_disk) = disk.max_concurrent_subagents {
            return self.apply_max_concurrent_subagents(from_disk);
        }
        self.subagent_slot_pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .max_slots
    }

    fn build_system_settings_snapshot(&self, max_concurrent_subagents: usize) -> SystemSettings {
        let completion_sound_name = self
            .completion_sound_name
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        SystemSettings {
            max_concurrent_subagents,
            default_max_concurrent_subagents: DEFAULT_MAX_CONCURRENT_SUBAGENTS,
            min_concurrent_subagents: MIN_CONCURRENT_SUBAGENTS,
            max_concurrent_subagents_limit: MAX_CONCURRENT_SUBAGENTS,
            completion_notifications_enabled: self
                .completion_notifications_enabled
                .load(Ordering::Acquire),
            completion_sound_enabled: self.completion_sound_enabled.load(Ordering::Acquire),
            completion_sound_volume: self.completion_sound_volume.load(Ordering::Acquire),
            completion_sound_name,
            usage_guard_enabled: self.usage_guard_enabled.load(Ordering::Acquire),
            settings_path: self.settings_file_path().to_string_lossy().into_owned(),
        }
    }

    /// Returns the current runtime settings after syncing any external edits from `config/settings.json`.
    pub fn get_system_settings(&self) -> SystemSettings {
        let current = self.sync_subagent_settings_from_disk();
        self.build_system_settings_snapshot(current)
    }

    /// Validates, atomically persists to `config/settings.json`, and applies partial or full system settings live.
    pub fn update_system_settings(
        &self,
        req: UpdateSystemSettingsRequest,
    ) -> Result<SystemSettings, AppError> {
        let current_max = self.sync_subagent_settings_from_disk();
        let next_max = match req.max_concurrent_subagents {
            Some(value) => {
                if !(MIN_CONCURRENT_SUBAGENTS..=MAX_CONCURRENT_SUBAGENTS).contains(&value) {
                    return Err(AppError::BadRequest(format!(
                        "max_concurrent_subagents must be between {MIN_CONCURRENT_SUBAGENTS} and {MAX_CONCURRENT_SUBAGENTS}"
                    )));
                }
                value
            }
            None => current_max,
        };
        let next_notifications = req.completion_notifications_enabled.unwrap_or_else(|| {
            self.completion_notifications_enabled
                .load(Ordering::Acquire)
        });
        let next_sound = req
            .completion_sound_enabled
            .unwrap_or_else(|| self.completion_sound_enabled.load(Ordering::Acquire));
        let next_volume = match req.completion_sound_volume {
            Some(vol) if vol > MAX_COMPLETION_SOUND_VOLUME => {
                return Err(AppError::BadRequest(format!(
                    "completion_sound_volume must be between 0 and {MAX_COMPLETION_SOUND_VOLUME}"
                )));
            }
            Some(vol) => vol,
            None => self.completion_sound_volume.load(Ordering::Acquire),
        };
        let current_sound_name = self
            .completion_sound_name
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let next_usage_guard = req
            .usage_guard_enabled
            .unwrap_or_else(|| self.usage_guard_enabled.load(Ordering::Acquire));

        let path = self.settings_file_path();
        write_settings_to_file(
            &path,
            DiskSettings {
                max_concurrent_subagents: Some(next_max),
                completion_notifications_enabled: Some(next_notifications),
                completion_sound_enabled: Some(next_sound),
                completion_sound_volume: Some(next_volume),
                completion_sound_name: Some(current_sound_name),
                usage_guard_enabled: Some(next_usage_guard),
            },
        )
        .map_err(|err| {
            AppError::Internal(format!(
                "Failed to write settings file '{}': {err}",
                path.display()
            ))
        })?;

        let applied = self.apply_max_concurrent_subagents(next_max);
        self.completion_notifications_enabled
            .store(next_notifications, Ordering::Release);
        self.completion_sound_enabled
            .store(next_sound, Ordering::Release);
        self.completion_sound_volume
            .store(next_volume, Ordering::Release);
        self.usage_guard_enabled
            .store(next_usage_guard, Ordering::Release);
        if let Some(status) = self.usage_guard.set_enabled(next_usage_guard) {
            self.broadcast_event(GlobalEvent::UsageGuardUpdated { status });
        }
        Ok(self.build_system_settings_snapshot(applied))
    }

    /// Persists the display name of an uploaded custom notification sound (or clears it back to default).
    pub fn set_custom_notification_sound_name(
        &self,
        sound_name: Option<String>,
    ) -> Result<SystemSettings, AppError> {
        let current_max = self.sync_subagent_settings_from_disk();
        let current_notifications = self
            .completion_notifications_enabled
            .load(Ordering::Acquire);
        let current_sound = self.completion_sound_enabled.load(Ordering::Acquire);
        let current_volume = self.completion_sound_volume.load(Ordering::Acquire);
        let current_usage_guard = self.usage_guard_enabled.load(Ordering::Acquire);

        let path = self.settings_file_path();
        write_settings_to_file(
            &path,
            DiskSettings {
                max_concurrent_subagents: Some(current_max),
                completion_notifications_enabled: Some(current_notifications),
                completion_sound_enabled: Some(current_sound),
                completion_sound_volume: Some(current_volume),
                completion_sound_name: Some(sound_name.clone()),
                usage_guard_enabled: Some(current_usage_guard),
            },
        )
        .map_err(|err| {
            AppError::Internal(format!(
                "Failed to write settings file '{}': {err}",
                path.display()
            ))
        })?;

        *self
            .completion_sound_name
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = sound_name;
        Ok(self.build_system_settings_snapshot(current_max))
    }

    /// Validates, atomically persists to `config/settings.json`, and applies `max_concurrent_subagents` live.
    #[allow(dead_code)]
    pub fn update_max_concurrent_subagents(
        &self,
        value: usize,
    ) -> Result<SystemSettings, AppError> {
        self.update_system_settings(UpdateSystemSettingsRequest {
            max_concurrent_subagents: Some(value),
            ..Default::default()
        })
    }

    /// Registers the Windows toast click callback to focus the Harness2000 browser tab and navigate to the chat.
    pub fn register_notification_click_handler(&self) {
        let state = self.clone();
        let runtime_handle = tokio::runtime::Handle::try_current().ok();
        self.notifications.set_click_handler(move |click| {
            let urgent_alert_id = click
                .urgent_alert_id
                .clone()
                .filter(|s| !s.trim().is_empty());

            // If the user clicked an urgent push toast, claim the urgent window immediately on the backend
            // so the focused tab unlocks right away without waiting for a separate roundtrip.
            if let (Some(alert_id), Some(handle)) = (urgent_alert_id.clone(), runtime_handle.clone())
            {
                let claim_state = state.clone();
                let click_chat_id = click.chat_id.clone();
                let click_root_id = click.root_chat_id.clone();
                let click_is_side = click.is_side_chat;
                handle.spawn(async move {
                    match claim_state.usage_guard.claim_urgent_alert(&alert_id).await {
                        Ok((resp, changed)) => {
                            if changed {
                                claim_state.broadcast_event(GlobalEvent::UsageGuardUpdated {
                                    status: resp.status,
                                });
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                alert_id = %alert_id,
                                error = %err,
                                "Failed to claim urgent alert on Windows toast click"
                            );
                        }
                    }
                    if !click_chat_id.is_empty() {
                        claim_state.broadcast_event(GlobalEvent::ChatFocusRequested {
                            chat_id: click_chat_id,
                            root_chat_id: click_root_id,
                            is_side_chat: click_is_side,
                            urgent_alert_id: Some(alert_id),
                        });
                    }
                });
            } else if !click.chat_id.is_empty() {
                state.broadcast_event(GlobalEvent::ChatFocusRequested {
                    chat_id: click.chat_id.clone(),
                    root_chat_id: click.root_chat_id.clone(),
                    is_side_chat: click.is_side_chat,
                    urgent_alert_id: urgent_alert_id.clone(),
                });
            }

            let server_port = if state.server_port == 0 {
                8377
            } else {
                state.server_port
            };
            let title = click.chat_title;
            let chat_id = click.chat_id;
            let root_chat_id = click.root_chat_id;
            let is_side_chat = click.is_side_chat;

            let _ = std::thread::Builder::new()
                .name("harness-notify-focus".to_string())
                .spawn(move || {
                    let base = if std::net::TcpStream::connect_timeout(
                        &std::net::SocketAddr::from(([127, 0, 0, 1], 5173)),
                        Duration::from_millis(60),
                    )
                    .is_ok()
                    {
                        "http://localhost:5173".to_string()
                    } else {
                        format!("http://127.0.0.1:{server_port}")
                    };
                    let fallback_url = if let Some(alert_id) = urgent_alert_id {
                        if chat_id.is_empty() {
                            format!("{base}/?urgent={alert_id}")
                        } else {
                            format!("{base}/?chat={chat_id}&urgent={alert_id}")
                        }
                    } else if chat_id.is_empty() {
                        base
                    } else if is_side_chat {
                        if let Some(root_id) = root_chat_id {
                            format!("{base}/?chat={root_id}&side={chat_id}")
                        } else {
                            format!("{base}/?chat={chat_id}")
                        }
                    } else {
                        format!("{base}/?chat={chat_id}")
                    };
                    crate::notifications::focus_harness_browser_or_open(&title, &fallback_url);
                });
        });
    }

    /// Creates a one-time urgent alert and pushes it to both local Windows Toast and remote/mobile clients.
    pub async fn notify_owner_urgent(
        &self,
        chat: &ChatSummary,
        reason: &str,
        duration_secs: i64,
    ) -> Result<crate::usage_guard::UrgentAlertRecord, crate::error::AppError> {
        let title = crate::notifications::format_notification_title(chat);
        let record = self
            .usage_guard
            .create_urgent_alert(
                &chat.id,
                chat.root_chat_id.as_deref(),
                chat.is_side_chat,
                &title,
                reason,
                duration_secs,
            )
            .await?;

        let settings = self.get_system_settings();
        let sound_volume = settings.completion_sound_volume.clamp(70, 100);

        self.broadcast_event(GlobalEvent::UrgentOwnerAlert {
            alert_id: record.id.clone(),
            chat_id: record.chat_id.clone(),
            root_chat_id: record.root_chat_id.clone(),
            is_side_chat: record.is_side_chat,
            chat_title: record.chat_title.clone(),
            reason: record.reason.clone(),
            duration_secs: record.duration_secs,
            sound_volume,
            created_at: record.created_at.clone(),
        });

        let _ = self.notifications.notify_urgent(
            &self.config_dir,
            &record.chat_id,
            record.root_chat_id.as_deref(),
            record.is_side_chat,
            &record.chat_title,
            &record.reason,
            record.duration_secs,
            &record.id,
            sound_volume,
        );

        Ok(record)
    }

    /// Broadcasts completion notification metadata to remote/browser clients and dispatches native Windows toast + sound.
    pub fn notify_chat_work_finished(
        &self,
        chat: &ChatSummary,
        response_content: &str,
        is_error: bool,
    ) {
        let settings = self.get_system_settings();
        let notify = settings.completion_notifications_enabled;
        let play_sound = settings.completion_sound_enabled && settings.completion_sound_volume > 0;
        let sound_volume = settings.completion_sound_volume;

        if !notify && !play_sound {
            return;
        }

        let title = crate::notifications::format_notification_title(chat);
        let preview = crate::notifications::format_response_preview(response_content, is_error);

        self.broadcast_event(GlobalEvent::ChatWorkCompleted {
            chat_id: chat.id.clone(),
            root_chat_id: chat.root_chat_id.clone(),
            is_side_chat: chat.is_side_chat,
            title,
            preview,
            is_error,
            notify,
            play_sound,
            sound_volume,
        });

        let _ = self.notifications.notify_completion(
            &self.config_dir,
            chat,
            response_content,
            is_error,
            notify,
            play_sound,
            sound_volume,
        );
    }

    /// Triggers a preview desktop notification and/or sound honoring live settings.
    pub fn trigger_test_notification(&self) -> TestNotificationResponse {
        let settings = self.get_system_settings();
        self.notifications.notify_test(
            &self.config_dir,
            settings.completion_notifications_enabled,
            settings.completion_sound_enabled,
            settings.completion_sound_volume,
        )
    }

    /// Non-blocking attempt to acquire a subagent LLM concurrency slot when capacity is free
    /// and no other waiters are queued.
    #[cfg(test)]
    pub fn try_acquire_subagent_slot(&self) -> Option<SubagentSlotPermit> {
        self.sync_subagent_settings_from_disk();
        let mut guard = self
            .subagent_slot_pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.in_use < guard.max_slots && guard.wait_order.is_empty() {
            guard.in_use += 1;
            Some(SubagentSlotPermit {
                pool: Arc::clone(&self.subagent_slot_pool),
                armed: true,
            })
        } else {
            None
        }
    }

    /// Acquires a concurrency slot for `chat_id`, registering it in `queued_subagents` while waiting.
    #[cfg(test)]
    pub async fn acquire_subagent_slot(&self, chat_id: &str) -> Option<SubagentSlotPermit> {
        self.acquire_subagent_slot_for_root(chat_id, chat_id, None, None)
            .await
    }

    /// Acquires a concurrency slot using fair round-robin scheduling across `root_chat_id`,
    /// returning `None` immediately if cancelled via `cancel_queued_subagent`, `cancel_rx`, or `steer_rx`.
    pub async fn acquire_subagent_slot_for_root(
        &self,
        chat_id: &str,
        root_chat_id: &str,
        mut cancel_rx: Option<watch::Receiver<bool>>,
        mut steer_rx: Option<watch::Receiver<bool>>,
    ) -> Option<SubagentSlotPermit> {
        self.sync_subagent_settings_from_disk();
        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow())
            || steer_rx.as_ref().is_some_and(|rx| *rx.borrow())
        {
            return None;
        }

        let entry_id = self.queued_subagent_seq.fetch_add(1, Ordering::Relaxed);
        let slot_rx = {
            let mut guard = self
                .subagent_slot_pool
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.in_use < guard.max_slots && guard.wait_order.is_empty() {
                guard.in_use += 1;
                return Some(SubagentSlotPermit {
                    pool: Arc::clone(&self.subagent_slot_pool),
                    armed: true,
                });
            }
            let (slot_tx, slot_rx) = oneshot::channel::<SubagentSlotPermit>();
            let root_queue = guard
                .waiters_by_root
                .entry(root_chat_id.to_string())
                .or_default();
            let was_empty = root_queue.is_empty();
            root_queue.push_back(SlotWaiter {
                entry_id,
                tx: slot_tx,
            });
            if was_empty {
                guard.wait_order.push_back(root_chat_id.to_string());
            }
            slot_rx
        };

        let now = Instant::now();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let (q_cancel_tx, mut q_cancel_rx) = watch::channel(false);

        let previous = {
            let mut guard = self
                .queued_subagents
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                chat_id.to_string(),
                QueuedSubagentEntry {
                    id: entry_id,
                    cancel_tx: q_cancel_tx,
                    queued_since: now,
                    queued_at_ms: now_ms,
                },
            )
        };
        if let Some(prev) = previous {
            let _ = prev.cancel_tx.send(true);
        }

        self.broadcast_event(GlobalEvent::AgentActivity {
            chat_id: chat_id.to_string(),
            last_activity_at_ms: now_ms,
            queued: true,
        });
        self.notify_update_status_if_restart_pending();

        struct QueuedSlotCleanup {
            state: AppState,
            chat_id: String,
            root_chat_id: String,
            entry_id: u64,
            armed: bool,
        }

        impl Drop for QueuedSlotCleanup {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                remove_slot_waiter(
                    &self.state.subagent_slot_pool,
                    &self.root_chat_id,
                    self.entry_id,
                );
                let removed = self
                    .state
                    .remove_queued_subagent_if_id(&self.chat_id, self.entry_id);
                if removed {
                    self.state.broadcast_event(GlobalEvent::AgentActivity {
                        chat_id: self.chat_id.clone(),
                        last_activity_at_ms: chrono::Utc::now().timestamp_millis(),
                        queued: false,
                    });
                    if !self.state.maybe_trigger_pending_restart() {
                        self.state.notify_update_status_if_restart_pending();
                    }
                }
            }
        }

        let mut cleanup = QueuedSlotCleanup {
            state: self.clone(),
            chat_id: chat_id.to_string(),
            root_chat_id: root_chat_id.to_string(),
            entry_id,
            armed: true,
        };

        let permit = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut q_cancel_rx) => None,
            _ = wait_optional_cancel(&mut cancel_rx) => None,
            _ = wait_optional_cancel(&mut steer_rx) => None,
            acquired = slot_rx => acquired.ok(),
        };

        cleanup.armed = false;
        remove_slot_waiter(&self.subagent_slot_pool, root_chat_id, entry_id);
        let removed = self.remove_queued_subagent_if_id(chat_id, entry_id);
        if removed {
            self.broadcast_event(GlobalEvent::AgentActivity {
                chat_id: chat_id.to_string(),
                last_activity_at_ms: chrono::Utc::now().timestamp_millis(),
                queued: false,
            });
        }
        if permit.is_none() && !self.maybe_trigger_pending_restart() {
            self.notify_update_status_if_restart_pending();
        }

        permit
    }

    fn remove_queued_subagent_if_id(&self, chat_id: &str, entry_id: u64) -> bool {
        let mut guard = self
            .queued_subagents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.get(chat_id).is_some_and(|e| e.id == entry_id) {
            guard.remove(chat_id);
            true
        } else {
            false
        }
    }

    /// Cancels a subagent waiting in the concurrency queue, waking its `acquire_subagent_slot` call with `None`.
    pub fn cancel_queued_subagent(&self, chat_id: &str) -> bool {
        let removed = {
            let mut guard = self
                .queued_subagents
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(chat_id)
        };

        if let Some(entry) = removed {
            let _ = entry.cancel_tx.send(true);
            self.broadcast_event(GlobalEvent::AgentActivity {
                chat_id: chat_id.to_string(),
                last_activity_at_ms: chrono::Utc::now().timestamp_millis(),
                queued: false,
            });
            if !self.maybe_trigger_pending_restart() {
                self.notify_update_status_if_restart_pending();
            }
            return true;
        }
        false
    }

    /// Returns true if `chat_id` is currently waiting for a subagent concurrency slot.
    pub fn is_subagent_queued(&self, chat_id: &str) -> bool {
        let guard = self
            .queued_subagents
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.contains_key(chat_id)
    }

    /// Returns cached live model IDs immediately (0ms, never blocks prompt building) and
    /// triggers a deduplicated background refresh every 3 minutes (stale-while-revalidate).
    /// On network error/timeout the previous cached models are kept intact.
    pub fn get_live_provider_models_cached_and_refresh(
        &self,
        provider_id: &str,
        base_url: &str,
        api_key: &str,
    ) -> Option<Vec<String>> {
        let cached = {
            let guard = self
                .provider_live_models
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(provider_id).cloned()
        };

        let needs_refresh = match &cached {
            Some((fetched_at, _)) => fetched_at.elapsed() >= LIVE_MODELS_CACHE_TTL,
            None => true,
        };

        if needs_refresh {
            let should_spawn = {
                let mut inflight = self
                    .provider_live_models_refreshing
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inflight.insert(provider_id.to_string())
            };

            if should_spawn {
                let http = self.http.clone();
                let cache = Arc::clone(&self.provider_live_models);
                let inflight = Arc::clone(&self.provider_live_models_refreshing);
                let pid = provider_id.to_string();
                let url = base_url.to_string();
                let key = api_key.to_string();

                tokio::spawn(async move {
                    let result = tokio::time::timeout(
                        LIVE_MODELS_FETCH_TIMEOUT,
                        crate::llm::client::fetch_models(&http, &url, &key),
                    )
                    .await;

                    match result {
                        Ok(Ok(models)) => {
                            let mut guard = cache
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            guard.insert(pid.clone(), (Instant::now(), Some(models)));
                        }
                        Ok(Err(err)) => {
                            tracing::debug!(
                                provider_id = %pid,
                                error = %err,
                                "Background live provider model refresh failed; keeping cached models"
                            );
                            let retry_ts = Instant::now()
                                .checked_sub(LIVE_MODELS_CACHE_TTL - LIVE_MODELS_ERROR_RETRY_TTL)
                                .unwrap_or_else(Instant::now);
                            let mut guard = cache
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            match guard.get_mut(&pid) {
                                Some((fetched_at, _)) => *fetched_at = retry_ts,
                                None => {
                                    guard.insert(pid.clone(), (retry_ts, None));
                                }
                            }
                        }
                        Err(_) => {
                            tracing::debug!(
                                provider_id = %pid,
                                timeout_ms = LIVE_MODELS_FETCH_TIMEOUT.as_millis() as u64,
                                "Background live provider model refresh timed out; keeping cached models"
                            );
                            let retry_ts = Instant::now()
                                .checked_sub(LIVE_MODELS_CACHE_TTL - LIVE_MODELS_ERROR_RETRY_TTL)
                                .unwrap_or_else(Instant::now);
                            let mut guard = cache
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            match guard.get_mut(&pid) {
                                Some((fetched_at, _)) => *fetched_at = retry_ts,
                                None => {
                                    guard.insert(pid.clone(), (retry_ts, None));
                                }
                            }
                        }
                    }

                    let mut in_guard = inflight
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    in_guard.remove(&pid);
                });
            }
        }

        cached.and_then(|(_, models)| models)
    }

    /// Returns true when graceful shutdown was triggered for a launcher-managed restart (exit code 42).
    pub fn should_exit_for_restart(&self) -> bool {
        self.restart_requested_exit.load(Ordering::SeqCst)
    }

    /// Counts distinct chats currently generating or queued in the subagent concurrency pool.
    pub fn active_generating_count(&self) -> usize {
        let active_ids: HashSet<String> = {
            let guard = self
                .active_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.keys().cloned().collect()
        };
        let queued_extra = {
            let guard = self
                .queued_subagents
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.keys().filter(|id| !active_ids.contains(*id)).count()
        };
        active_ids.len() + queued_extra
    }

    /// Returns true if any chat is generating/queued or native microphone STT is actively recording/transcribing.
    pub fn is_busy_for_idle_restart(&self) -> bool {
        self.active_generating_count() > 0 || self.stt.is_recording_or_transcribing()
    }

    fn compute_update_status_with_key(&self) -> (SystemUpdateStatus, UpdateStatusKey) {
        let (staged_available, staged_mtime_secs, staged_modified_at) =
            resolve_staged_exe_path().map_or((false, None, None), |p| file_modified_info(&p));
        let (_, _, running_modified_at) = std::env::current_exe()
            .ok()
            .map_or((false, None, None), |p| file_modified_info(&p));
        let active_generating_chats = self.active_generating_count();
        let stt_recording = self.stt.is_recording_or_transcribing();
        let restart_pending = self.restart_pending.load(Ordering::SeqCst);
        let restarting = self.restart_requested_exit.load(Ordering::SeqCst);
        let auto_restart_when_idle = self.auto_restart_when_idle.load(Ordering::SeqCst);

        let status = SystemUpdateStatus {
            staged_available,
            staged_modified_at,
            running_modified_at,
            active_generating_chats,
            stt_recording,
            restart_pending,
            restarting,
            auto_restart_when_idle,
        };
        let key = (
            staged_available,
            staged_mtime_secs,
            restart_pending,
            restarting,
            auto_restart_when_idle,
            active_generating_chats,
            stt_recording,
        );
        (status, key)
    }

    fn record_status_key_and_broadcast(&self, status: &SystemUpdateStatus, key: UpdateStatusKey) {
        {
            let mut guard = self
                .last_update_status_key
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *guard = Some(key);
        }
        self.broadcast_event(GlobalEvent::SystemUpdateChanged {
            status: status.clone(),
        });
    }

    fn notify_update_status_if_restart_pending(&self) {
        if !self.restart_pending.load(Ordering::SeqCst) {
            return;
        }
        let (status, key) = self.compute_update_status_with_key();
        let changed = {
            let mut guard = self
                .last_update_status_key
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.as_ref() != Some(&key) {
                *guard = Some(key);
                true
            } else {
                false
            }
        };
        if changed {
            self.broadcast_event(GlobalEvent::SystemUpdateChanged { status });
        }
    }

    fn schedule_restart_notify(&self) {
        let notify = Arc::clone(&self.restart_notify);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            // Brief delay lets HTTP responses and SSE `restarting: true` events flush before shutdown closes streams.
            handle.spawn(async move {
                tokio::time::sleep(RESTART_NOTIFY_DELAY).await;
                notify.notify_one();
            });
        } else {
            notify.notify_one();
        }
    }

    fn commit_restart_exit(&self) -> SystemUpdateStatus {
        self.restart_pending.store(true, Ordering::SeqCst);
        let newly_triggered = !self.restart_requested_exit.swap(true, Ordering::SeqCst);
        let (status, key) = self.compute_update_status_with_key();
        self.record_status_key_and_broadcast(&status, key);
        if newly_triggered {
            self.schedule_restart_notify();
        }
        status
    }

    /// Returns the current staged-binary and graceful-restart status snapshot.
    pub fn system_update_status(&self) -> SystemUpdateStatus {
        self.compute_update_status_with_key().0
    }

    /// Polls staged-binary status, broadcasts `SystemUpdateChanged` when state changes,
    /// and triggers a pending/auto restart if all chats are idle.
    pub fn poll_and_broadcast_update_status(&self) -> SystemUpdateStatus {
        let (status, key) = self.compute_update_status_with_key();
        let changed = {
            let mut guard = self
                .last_update_status_key
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.as_ref() != Some(&key) {
                *guard = Some(key);
                true
            } else {
                false
            }
        };

        if changed {
            self.broadcast_event(GlobalEvent::SystemUpdateChanged {
                status: status.clone(),
            });
        }
        if self.maybe_trigger_pending_restart() {
            return self.system_update_status();
        }
        status
    }

    /// Applies a restart control mode (`"now"`, `"when_idle"`, or `"cancel"`) and broadcasts the updated status.
    pub fn request_restart(&self, mode: &str) -> SystemUpdateStatus {
        match mode {
            "now" => self.commit_restart_exit(),
            "when_idle" => {
                self.restart_pending.store(true, Ordering::SeqCst);
                if !self.is_busy_for_idle_restart() {
                    return self.commit_restart_exit();
                }
                let (status, key) = self.compute_update_status_with_key();
                if !status.restarting
                    && status.active_generating_chats == 0
                    && !status.stt_recording
                {
                    return self.commit_restart_exit();
                }
                self.record_status_key_and_broadcast(&status, key);
                status
            }
            "cancel" => {
                if !self.restart_requested_exit.load(Ordering::SeqCst) {
                    self.restart_pending.store(false, Ordering::SeqCst);
                }
                let (status, key) = self.compute_update_status_with_key();
                self.record_status_key_and_broadcast(&status, key);
                status
            }
            _ => self.system_update_status(),
        }
    }

    /// Updates the `auto_restart_when_idle` flag, broadcasts the updated status, and triggers restart if already idle with a staged binary.
    pub fn set_auto_restart_when_idle(&self, enabled: bool) -> SystemUpdateStatus {
        self.auto_restart_when_idle.store(enabled, Ordering::SeqCst);
        let (status, key) = self.compute_update_status_with_key();
        if enabled && status.staged_available && !self.is_busy_for_idle_restart() {
            return self.commit_restart_exit();
        }
        self.record_status_key_and_broadcast(&status, key);
        status
    }

    /// Triggers graceful restart exit (code 42) when no chats are generating/queued,
    /// microphone STT is idle, and either `restart_pending` is set or `auto_restart_when_idle`
    /// is enabled with a staged binary present.
    pub fn maybe_trigger_pending_restart(&self) -> bool {
        let pending = self.restart_pending.load(Ordering::SeqCst);
        let auto_when_idle = self.auto_restart_when_idle.load(Ordering::SeqCst);
        if !pending && !auto_when_idle {
            return false;
        }
        if self.is_busy_for_idle_restart() {
            return false;
        }
        if !pending {
            let staged_available =
                resolve_staged_exe_path().is_some_and(|path| file_modified_info(&path).0);
            if !staged_available {
                return false;
            }
        }

        if !self.restart_requested_exit.swap(true, Ordering::SeqCst) {
            tracing::info!(
                pending,
                auto_when_idle,
                "[System] All generating chats idle; triggering graceful restart"
            );
            let (status, key) = self.compute_update_status_with_key();
            self.record_status_key_and_broadcast(&status, key);
            self.schedule_restart_notify();
        }
        true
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

async fn wait_optional_cancel(opt: &mut Option<watch::Receiver<bool>>) {
    match opt {
        Some(rx) => wait_for_cancel(rx).await,
        None => std::future::pending::<()>().await,
    }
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
        let handed_off = {
            let mut guard = self
                .active_turns
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get_mut(&self.chat_id) else {
                return;
            };

            let mut sent = false;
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
                    state: self.state.clone(),
                    hard_rx,
                    steer_rx,
                    llm_rx,
                };
                if waiter_tx.send(next_permit).is_ok() {
                    sent = true;
                    break;
                }
            }

            if !sent {
                guard.remove(&self.chat_id);
            }
            sent
        };

        if handed_off {
            self.state.clear_turn_activity(&self.chat_id);
            self.state.touch_turn_activity(&self.chat_id);
        } else {
            self.state.clear_turn_activity(&self.chat_id);
            if !self.state.maybe_trigger_pending_restart() {
                self.state.notify_update_status_if_restart_pending();
            }
        }
    }
}

fn resolve_max_concurrent_subagents() -> usize {
    std::env::var(MAX_CONCURRENT_SUBAGENTS_ENV)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|val| val.clamp(MIN_CONCURRENT_SUBAGENTS, MAX_CONCURRENT_SUBAGENTS))
        .unwrap_or(DEFAULT_MAX_CONCURRENT_SUBAGENTS)
}

#[derive(Debug, Default, Clone)]
struct DiskSettings {
    max_concurrent_subagents: Option<usize>,
    completion_notifications_enabled: Option<bool>,
    completion_sound_enabled: Option<bool>,
    completion_sound_volume: Option<u8>,
    completion_sound_name: Option<Option<String>>,
    usage_guard_enabled: Option<bool>,
}

fn read_settings_from_file(path: &Path) -> DiskSettings {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return DiskSettings::default();
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return DiskSettings::default();
    };
    let max_concurrent_subagents = parsed
        .get("max_concurrent_subagents")
        .and_then(|v| v.as_u64())
        .and_then(|v| usize::try_from(v).ok())
        .map(|val| val.clamp(MIN_CONCURRENT_SUBAGENTS, MAX_CONCURRENT_SUBAGENTS));
    let completion_notifications_enabled = parsed
        .get("completion_notifications_enabled")
        .and_then(|v| v.as_bool());
    let completion_sound_enabled = parsed
        .get("completion_sound_enabled")
        .and_then(|v| v.as_bool());
    let completion_sound_volume = parsed
        .get("completion_sound_volume")
        .and_then(|v| v.as_u64())
        .map(|v| (v.min(u64::from(MAX_COMPLETION_SOUND_VOLUME))) as u8);
    let completion_sound_name = parsed.get("completion_sound_name").map(|v| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    });
    let usage_guard_enabled = parsed
        .get("usage_guard_enabled")
        .and_then(|v| v.as_bool());
    DiskSettings {
        max_concurrent_subagents,
        completion_notifications_enabled,
        completion_sound_enabled,
        completion_sound_volume,
        completion_sound_name,
        usage_guard_enabled,
    }
}

fn write_settings_to_file(path: &Path, settings: DiskSettings) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut map = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|val| val.as_object().cloned())
        .unwrap_or_default();
    if let Some(value) = settings.max_concurrent_subagents {
        map.insert(
            "max_concurrent_subagents".to_string(),
            serde_json::json!(value),
        );
    }
    if let Some(enabled) = settings.completion_notifications_enabled {
        map.insert(
            "completion_notifications_enabled".to_string(),
            serde_json::json!(enabled),
        );
    }
    if let Some(sound) = settings.completion_sound_enabled {
        map.insert(
            "completion_sound_enabled".to_string(),
            serde_json::json!(sound),
        );
    }
    if let Some(volume) = settings.completion_sound_volume {
        map.insert(
            "completion_sound_volume".to_string(),
            serde_json::json!(volume.min(MAX_COMPLETION_SOUND_VOLUME)),
        );
    }
    if let Some(sound_name_opt) = settings.completion_sound_name {
        match sound_name_opt {
            Some(name) if !name.trim().is_empty() => {
                map.insert(
                    "completion_sound_name".to_string(),
                    serde_json::json!(name),
                );
            }
            _ => {
                map.remove("completion_sound_name");
            }
        }
    }
    if let Some(usage_enabled) = settings.usage_guard_enabled {
        map.insert(
            "usage_guard_enabled".to_string(),
            serde_json::json!(usage_enabled),
        );
    }
    let mut body = serde_json::to_string_pretty(&serde_json::Value::Object(map))
        .map_err(std::io::Error::other)?;
    body.push('\n');

    let tmp_name = format!("{SETTINGS_FILENAME}.{}.tmp", uuid::Uuid::new_v4());
    let tmp_path = path.with_file_name(tmp_name);
    std::fs::write(&tmp_path, body)?;
    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Writes default `config/settings.json` if it does not already exist on disk.
pub fn ensure_default_settings_file(config_dir: &Path) -> std::io::Result<()> {
    let path = config_dir.join(SETTINGS_FILENAME);
    if path.exists() {
        return Ok(());
    }
    write_settings_to_file(
        &path,
        DiskSettings {
            max_concurrent_subagents: Some(resolve_max_concurrent_subagents()),
            completion_notifications_enabled: Some(DEFAULT_COMPLETION_NOTIFICATIONS_ENABLED),
            completion_sound_enabled: Some(DEFAULT_COMPLETION_SOUND_ENABLED),
            completion_sound_volume: Some(DEFAULT_COMPLETION_SOUND_VOLUME),
            completion_sound_name: Some(None),
            usage_guard_enabled: Some(DEFAULT_USAGE_GUARD_ENABLED),
        },
    )
}

fn resolve_staged_exe_path() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var(STAGED_EXE_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let current = std::env::current_exe().ok()?;
    let parent = current.parent()?;
    Some(parent.join(STAGED_EXE_FILENAME))
}

fn file_modified_info(path: &Path) -> (bool, Option<u64>, Option<String>) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (false, None, None);
    };
    if !meta.is_file() {
        return (false, None, None);
    }
    let modified = meta.modified().ok();
    let unix_secs = modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    let rfc3339 = modified.map(|t| {
        let dt: chrono::DateTime<chrono::Utc> = t.into();
        dt.to_rfc3339()
    });
    (true, unix_secs, rfc3339)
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
            tool_call_id: None,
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

    #[tokio::test]
    async fn task_waiting_and_failure_tracker_lifecycle() {
        let state = test_state().await;

        assert_eq!(state.task_waiting_reason("chat-1"), None);
        state.set_task_waiting("chat-1", "Waiting on subagent".to_string());
        assert_eq!(
            state.task_waiting_reason("chat-1").as_deref(),
            Some("Waiting on subagent")
        );

        state.clear_pending_wakeups("chat-1");
        assert_eq!(state.task_waiting_reason("chat-1"), None);
        assert!(!state.clear_task_waiting("chat-1"));

        assert_eq!(state.chat_consecutive_failures("chat-1"), None);
        assert_eq!(state.record_chat_turn_failure("chat-1", "timeout"), 1);
        assert_eq!(state.record_chat_turn_failure("chat-1", "429"), 2);
        assert_eq!(
            state.chat_consecutive_failures("chat-1"),
            Some((2, "429".to_string()))
        );
        state.clear_chat_turn_failure("chat-1");
        assert_eq!(state.chat_consecutive_failures("chat-1"), None);
    }

    #[tokio::test]
    async fn scheduled_wakeup_list_and_cancel_by_exact_or_prefix() {
        let state = test_state().await;
        let t1 = state.schedule_wakeup("chat-1", 1, 120, "check build".to_string());
        let t2 = state.schedule_wakeup("chat-1", 2, 300, "".to_string());
        let t3 = state.schedule_wakeup("chat-2", 1, 60, "other chat".to_string());

        let list = state.list_scheduled_wakeups("chat-1");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, t1);
        assert_eq!(list[0].delay_secs, 120);
        assert_eq!(list[0].reason.as_deref(), Some("check build"));
        assert_eq!(list[1].id, t2);
        assert_eq!(list[1].reason, None);

        // Cannot cancel another chat's timer.
        assert!(!state.cancel_scheduled_wakeup("chat-1", &t3));
        // Cancel by short hex prefix (without tmr-).
        let short_hex = t1.strip_prefix("tmr-").expect("tmr prefix");
        assert!(state.cancel_scheduled_wakeup("chat-1", short_hex));
        assert_eq!(state.list_scheduled_wakeups("chat-1").len(), 1);

        // Cancel remaining timers on chat-1.
        assert_eq!(state.cancel_all_scheduled_wakeups("chat-1"), 1);
        assert!(state.list_scheduled_wakeups("chat-1").is_empty());
        assert_eq!(state.list_scheduled_wakeups("chat-2").len(), 1);
        assert_eq!(state.cancel_all_scheduled_wakeups("chat-2"), 1);
    }

    #[tokio::test]
    async fn turn_activity_throttles_broadcasts_and_clears_on_permit_drop() {
        let state = test_state().await;
        let mut rx = state.events_tx.subscribe();

        let permit = state.try_begin_turn("chat-act").expect("begin turn");
        assert!(state.turn_silent_secs("chat-act").is_some());

        // First touch on try_begin_turn emits one AgentActivity event.
        let first = rx.try_recv().expect("initial agent_activity event");
        assert!(matches!(
            first,
            GlobalEvent::AgentActivity {
                ref chat_id,
                queued: false,
                ..
            } if chat_id == "chat-act"
        ));

        // Immediate repeat touches within 5s should NOT spam SSE.
        state.touch_turn_activity("chat-act");
        state.touch_turn_activity("chat-act");
        assert!(rx.try_recv().is_err());

        let generating = state.list_generating_activity();
        assert_eq!(generating.len(), 1);
        assert_eq!(generating[0].chat_id, "chat-act");
        assert!(!generating[0].queued);

        drop(permit);
        assert!(state.turn_silent_secs("chat-act").is_none());
        assert!(state.list_generating_activity().is_empty());
    }

    #[tokio::test]
    async fn subagent_slot_queues_and_cancels_cleanly() {
        let state = test_state().await;
        // Saturate all concurrency slots.
        let mut held = Vec::new();
        while let Some(p) = state.try_acquire_subagent_slot() {
            held.push(p);
        }

        let waiter_state = state.clone();
        let handle = tokio::spawn(async move {
            waiter_state.acquire_subagent_slot("sub-q1").await
        });

        // Wait briefly until registered in queue.
        for _ in 0..40 {
            if state.is_subagent_queued("sub-q1") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(state.is_subagent_queued("sub-q1"));
        assert_eq!(state.active_generating_count(), 1);
        let activity = state.list_generating_activity();
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].chat_id, "sub-q1");
        assert!(activity[0].queued);

        // stop_turn cancels queued subagent immediately.
        assert!(state.stop_turn("sub-q1"));
        let res = handle.await.expect("join waiter");
        assert!(res.is_none());
        assert!(!state.is_subagent_queued("sub-q1"));
        assert_eq!(state.active_generating_count(), 0);

        drop(held);
        let slot = state.acquire_subagent_slot("sub-q2").await;
        assert!(slot.is_some());
        assert!(!state.is_subagent_queued("sub-q2"));
    }

    #[tokio::test]
    async fn subagent_slot_pool_is_fair_round_robin_across_root_chats() {
        let state = test_state().await;
        let mut held = Vec::new();
        while let Some(p) = state.try_acquire_subagent_slot() {
            held.push(p);
        }

        let granted_order: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();

        // Queue 3 subagents under root-A, then 1 subagent under root-B.
        for (cid, root) in [
            ("sub-a1", "root-a"),
            ("sub-a2", "root-a"),
            ("sub-a3", "root-a"),
            ("sub-b1", "root-b"),
        ] {
            let st = state.clone();
            let order = Arc::clone(&granted_order);
            handles.push(tokio::spawn(async move {
                let permit = st
                    .acquire_subagent_slot_for_root(cid, root, None, None)
                    .await
                    .expect("slot granted");
                order.lock().unwrap().push(cid.to_string());
                permit
            }));
            for _ in 0..40 {
                if state.is_subagent_queued(cid) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(state.is_subagent_queued(cid));
        }

        // Release 2 slots one by one: first goes to root-a (sub-a1), second must go to root-b (sub-b1)!
        drop(held.pop());
        for _ in 0..40 {
            if !granted_order.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(held.pop());
        for _ in 0..40 {
            if granted_order.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let first_two = granted_order.lock().unwrap().clone();
        assert_eq!(first_two, vec!["sub-a1".to_string(), "sub-b1".to_string()]);

        drop(held);
        for h in handles {
            let _ = h.await.expect("waiter finished");
        }
    }

    #[tokio::test]
    async fn subagent_slot_reports_queued_during_active_turn_and_exits_on_steer() {
        let state = test_state().await;
        let mut held = Vec::new();
        while let Some(p) = state.try_acquire_subagent_slot() {
            held.push(p);
        }

        let turn_permit = state.try_begin_turn("sub-active").expect("begin turn");
        let cancel_rx = turn_permit.subscribe();
        let steer_rx = turn_permit.subscribe_steer();

        let waiter_state = state.clone();
        let handle = tokio::spawn(async move {
            waiter_state
                .acquire_subagent_slot_for_root(
                    "sub-active",
                    "root-1",
                    Some(cancel_rx),
                    Some(steer_rx),
                )
                .await
        });

        for _ in 0..40 {
            if state.is_subagent_queued("sub-active") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Even while `sub-active` holds an active TurnPermit, activity API must report queued=true.
        let activity = state.list_generating_activity();
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].chat_id, "sub-active");
        assert!(activity[0].queued);

        // Steering `sub-active` must immediately break it out of the slot queue.
        let steer_state = state.clone();
        let steer_fut = tokio::spawn(async move {
            steer_state.acquire_turn_with_steer("sub-active").await
        });

        let slot_res = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("steer must wake queued subagent promptly")
            .expect("join waiter");
        assert!(slot_res.is_none());
        assert!(!state.is_subagent_queued("sub-active"));

        drop(turn_permit);
        let (handed_permit, steered) = steer_fut.await.expect("join steer").expect("steer ok");
        assert!(steered);
        drop(handed_permit);
        drop(held);

        // Verify zero slot leak: all slots can be re-acquired.
        let mut reacquired = Vec::new();
        while let Some(p) = state.try_acquire_subagent_slot() {
            reacquired.push(p);
        }
        assert_eq!(reacquired.len(), DEFAULT_MAX_CONCURRENT_SUBAGENTS);
    }

    #[tokio::test]
    async fn pending_restart_triggers_only_after_last_turn_finishes() {
        let state = test_state().await;
        let mut rx = state.events_tx.subscribe();
        let permit = state.try_begin_turn("chat-busy").expect("begin turn");

        let status = state.request_restart("when_idle");
        assert!(status.restart_pending);
        assert!(!status.restarting);
        assert_eq!(status.active_generating_chats, 1);
        assert!(!state.should_exit_for_restart());

        let notified = state.restart_notify.notified();
        tokio::pin!(notified);

        drop(permit);
        assert!(state.should_exit_for_restart());
        assert!(state.system_update_status().restarting);

        let mut saw_restarting_event = false;
        while let Ok(ev) = rx.try_recv() {
            if let GlobalEvent::SystemUpdateChanged { status } = ev {
                if status.restarting && status.active_generating_chats == 0 {
                    saw_restarting_event = true;
                }
            }
        }
        assert!(
            saw_restarting_event,
            "dropping last turn should immediately broadcast SystemUpdateChanged with restarting=true"
        );

        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("restart_notify should fire when last turn drops");
    }

    #[tokio::test]
    async fn when_idle_while_already_idle_commits_restarting_immediately() {
        let state = test_state().await;
        let mut rx = state.events_tx.subscribe();
        let notified = state.restart_notify.notified();
        tokio::pin!(notified);

        let status = state.request_restart("when_idle");
        assert!(status.restart_pending);
        assert!(status.restarting);
        assert_eq!(status.active_generating_chats, 0);
        assert!(state.should_exit_for_restart());

        let mut saw_restarting = false;
        while let Ok(ev) = rx.try_recv() {
            if let GlobalEvent::SystemUpdateChanged { status } = ev {
                if status.restarting {
                    saw_restarting = true;
                }
            }
        }
        assert!(saw_restarting);

        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("restart_notify should fire for immediate when_idle restart");
    }

    #[tokio::test]
    async fn pending_restart_broadcasts_live_active_count_on_turn_drop() {
        let state = test_state().await;
        let p1 = state.try_begin_turn("chat-1").expect("p1");
        let _p2 = state.try_begin_turn("chat-2").expect("p2");

        let status = state.request_restart("when_idle");
        assert!(status.restart_pending);
        assert!(!status.restarting);
        assert_eq!(status.active_generating_chats, 2);

        let mut rx = state.events_tx.subscribe();
        drop(p1);

        let ev = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("live update event timeout")
            .expect("live update event");
        match ev {
            GlobalEvent::SystemUpdateChanged { status } => {
                assert!(status.restart_pending);
                assert!(!status.restarting);
                assert_eq!(status.active_generating_chats, 1);
            }
            other => panic!("expected SystemUpdateChanged, got {other:?}"),
        }
        assert!(!state.should_exit_for_restart());
    }

    #[tokio::test]
    async fn subagent_slot_dynamic_resize_wakes_waiters_and_drains_on_shrink() {
        let state = test_state().await;
        assert_eq!(state.apply_max_concurrent_subagents(2), 2);

        let p1 = state.try_acquire_subagent_slot().expect("slot 1");
        let p2 = state.try_acquire_subagent_slot().expect("slot 2");
        assert!(state.try_acquire_subagent_slot().is_none());

        let (done_tx, mut done_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut handles = Vec::new();
        for idx in 0..3 {
            let st = state.clone();
            let tx = done_tx.clone();
            handles.push(tokio::spawn(async move {
                let permit = st
                    .acquire_subagent_slot_for_root(
                        &format!("sub-{idx}"),
                        &format!("root-{idx}"),
                        None,
                        None,
                    )
                    .await
                    .expect("waiter should acquire slot");
                let _ = tx.send(idx);
                permit
            }));
        }

        tokio::time::timeout(Duration::from_secs(2), async {
            while !state.is_subagent_queued("sub-0")
                || !state.is_subagent_queued("sub-1")
                || !state.is_subagent_queued("sub-2")
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("all 3 waiters should queue while 2/2 slots are held");

        // Growing ceiling 2 -> 4 immediately wakes 2 waiters while keeping 3rd queued.
        assert_eq!(state.apply_max_concurrent_subagents(4), 4);
        let first = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("waiter 1 should wake on resize")
            .expect("channel open");
        let second = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("waiter 2 should wake on resize")
            .expect("channel open");
        assert_ne!(first, second);
        assert!(
            tokio::time::timeout(Duration::from_millis(60), done_rx.recv())
                .await
                .is_err(),
            "3rd waiter must stay queued at 4/4 capacity"
        );

        // Shrinking ceiling 4 -> 1 while 4 permits are held must drain excess before waking the 3rd waiter.
        assert_eq!(state.apply_max_concurrent_subagents(1), 1);
        drop(p1);
        drop(p2);
        assert!(
            tokio::time::timeout(Duration::from_millis(60), done_rx.recv())
                .await
                .is_err(),
            "dropping 2 of 4 permits while max_slots=1 must still leave 2 in_use > 1"
        );

        // Drop the 2 awakened permits so in_use drops 2 -> 1 -> wakes 3rd waiter.
        let mut active_waiters = Vec::new();
        for (i, h) in handles.into_iter().enumerate() {
            if i == first || i == second {
                let p = h.await.expect("join awakened waiter");
                drop(p);
            } else {
                active_waiters.push(h);
            }
        }
        let third = tokio::time::timeout(Duration::from_secs(1), done_rx.recv())
            .await
            .expect("3rd waiter should wake once in_use drops below shrunk max_slots")
            .expect("channel open");
        assert!(third != first && third != second);
        for h in active_waiters {
            let p = h.await.expect("join 3rd waiter");
            drop(p);
        }
        let final_p = state
            .try_acquire_subagent_slot()
            .expect("1 slot available after drain");
        assert!(
            state.try_acquire_subagent_slot().is_none(),
            "limit must remain 1"
        );
        drop(final_p);
    }

    #[tokio::test]
    async fn subagent_settings_hot_reloads_from_disk_and_persists_atomically() {
        let state = test_state().await;
        let path = state.settings_file_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();

        // Direct agent JSON edit on disk hot-reloads without restart.
        std::fs::write(
            &path,
            r#"{"max_concurrent_subagents": 14, "custom_note": "keep-me"}"#,
        )
        .unwrap();
        let synced = state.get_system_settings();
        assert_eq!(synced.max_concurrent_subagents, 14);
        assert_eq!(synced.default_max_concurrent_subagents, DEFAULT_MAX_CONCURRENT_SUBAGENTS);

        // Programmatic API update persists atomically and preserves unrelated keys.
        let updated = state
            .update_max_concurrent_subagents(24)
            .expect("valid update");
        assert_eq!(updated.max_concurrent_subagents, 24);
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(disk["max_concurrent_subagents"], 24);
        assert_eq!(disk["custom_note"], "keep-me");

        // Out-of-bounds values are rejected with 400 BadRequest.
        assert!(matches!(
            state.update_max_concurrent_subagents(0),
            Err(AppError::BadRequest(_))
        ));
        assert!(matches!(
            state.update_max_concurrent_subagents(MAX_CONCURRENT_SUBAGENTS + 1),
            Err(AppError::BadRequest(_))
        ));

        if let Some(parent) = state.config_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[tokio::test]
    async fn filter_wakeup_rate_limit_allows_three_per_minute_then_blocks_until_window_expires() {
        let state = test_state().await;
        let window = Duration::from_secs(60);
        let t0 = Instant::now();

        assert_eq!(state.try_record_filter_wakeup_at("c-flt", t0, window), Some(1));
        assert_eq!(
            state.try_record_filter_wakeup_at("c-flt", t0 + Duration::from_secs(10), window),
            Some(2)
        );
        assert_eq!(
            state.try_record_filter_wakeup_at("c-flt", t0 + Duration::from_secs(20), window),
            Some(3)
        );
        // 4th trigger inside the same 60s window must be suppressed to stop spamming.
        assert_eq!(
            state.try_record_filter_wakeup_at("c-flt", t0 + Duration::from_secs(30), window),
            None
        );
        assert_eq!(
            state.try_record_filter_wakeup_at("c-flt", t0 + Duration::from_secs(59), window),
            None
        );
        // Once the oldest timestamp ages past 60s, a new wakeup is allowed again.
        assert_eq!(
            state.try_record_filter_wakeup_at("c-flt", t0 + Duration::from_secs(60), window),
            Some(3)
        );
        // Separate chat has an independent window.
        assert_eq!(
            state.try_record_filter_wakeup_at("c-other", t0 + Duration::from_secs(30), window),
            Some(1)
        );

        if let Some(parent) = state.config_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
