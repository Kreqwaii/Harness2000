use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use tokio::{sync::watch, task::AbortHandle};

use crate::error::AppError;

const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
const HTTP_POOL_IDLE_TIMEOUT_SECS: u64 = 90;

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
}

/// RAII guard representing an active generation turn for a single chat.
pub struct TurnPermit {
    chat_id: String,
    active_turns: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    rx: watch::Receiver<bool>,
}

impl AppState {
    /// Creates application state with a configured HTTP client and empty turn registry.
    pub fn new(db: sqlx::SqlitePool) -> Self {
        let http = reqwest::Client::builder()
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
            .pool_idle_timeout(Duration::from_secs(HTTP_POOL_IDLE_TIMEOUT_SECS))
            .build()
            .expect("Failed to construct reqwest HTTP client");

        Self {
            db,
            http,
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            active_titles: Arc::new(Mutex::new(HashMap::new())),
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
            let mut generated =
                crate::llm::client::generate_title(&http, &base_url, &api_key, &model, &user_prompt)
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
        AppState::new(pool)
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
}
