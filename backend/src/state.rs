use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use tokio::{
    sync::{broadcast, watch},
    task::AbortHandle,
};

use crate::{
    attachments::AttachmentStore,
    error::AppError,
    models::GlobalEvent,
    snapshots::SnapshotManager,
    tools::terminal::{
        EventCallback, ExitCallback, TerminalExitNotice, TerminalManager, WakeupCallback,
    },
};

const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
const HTTP_POOL_IDLE_TIMEOUT_SECS: u64 = 90;
const GLOBAL_EVENTS_CAPACITY: usize = 512;

/// Tracks an in-flight background chat title generation task.
pub struct TitleTaskEntry {
    task_id: tokio::task::Id,
    rx: watch::Receiver<Option<String>>,
    abort_handle: AbortHandle,
}

/// Shared application state injected into Axum route handlers.
#[derive(Clone)]
pub struct AppState {
    pub db: sqlx::SqlitePool,
    pub http: reqwest::Client,
    pub active_turns: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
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
                        saved_title = title;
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
}
