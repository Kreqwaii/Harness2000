use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio::sync::watch;

use crate::error::AppError;

const HTTP_CONNECT_TIMEOUT_SECS: u64 = 15;
const HTTP_POOL_IDLE_TIMEOUT_SECS: u64 = 90;

/// Shared application state injected into Axum route handlers.
#[derive(Clone)]
pub struct AppState {
    pub db: sqlx::SqlitePool,
    pub http: reqwest::Client,
    pub active_turns: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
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
