use axum::{extract::State, Json};

use crate::{
    error::AppError,
    models::{SystemActivityResponse, SystemRestartRequest, SystemUpdateStatus},
    state::AppState,
};

/// `GET /api/system/update-status` — returns staged binary status and graceful restart flags.
pub async fn get_update_status(State(state): State<AppState>) -> Json<SystemUpdateStatus> {
    Json(state.system_update_status())
}

/// `POST /api/system/restart` — updates `auto_restart_when_idle` and/or schedules/cancels restart.
pub async fn post_restart(
    State(state): State<AppState>,
    Json(req): Json<SystemRestartRequest>,
) -> Result<Json<SystemUpdateStatus>, AppError> {
    let mode = req.mode.as_deref().map(str::trim).filter(|m| !m.is_empty());
    if let Some(m) = mode {
        if !matches!(m, "now" | "when_idle" | "cancel") {
            return Err(AppError::BadRequest(format!(
                "Invalid restart mode '{m}'; expected 'now', 'when_idle', or 'cancel'"
            )));
        }
    }

    let mut status = None;
    if let Some(auto_enabled) = req.auto_restart_when_idle {
        status = Some(state.set_auto_restart_when_idle(auto_enabled));
    }
    if let Some(m) = mode {
        status = Some(state.request_restart(m));
    }

    Ok(Json(status.unwrap_or_else(|| state.system_update_status())))
}

/// `GET /api/system/activity` — returns silence/activity info for active and queued chats.
pub async fn get_activity(State(state): State<AppState>) -> Json<SystemActivityResponse> {
    Json(SystemActivityResponse {
        generating: state.list_generating_activity(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_state() -> AppState {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("sqlite memory pool");
        let tmp = std::env::temp_dir().join(format!("h2k-sys-api-{}", uuid::Uuid::new_v4()));
        AppState::new(
            pool,
            tmp.join("snaps"),
            tmp.join("att"),
            tmp.join("cfg"),
        )
    }

    #[tokio::test]
    async fn post_restart_validates_mode_and_toggles_flags() {
        let state = test_state().await;

        let err = post_restart(
            State(state.clone()),
            Json(SystemRestartRequest {
                mode: Some("bogus".to_string()),
                auto_restart_when_idle: None,
            }),
        )
        .await
        .expect_err("invalid mode should return 400");
        assert!(matches!(err, AppError::BadRequest(_)));

        let Json(status) = post_restart(
            State(state.clone()),
            Json(SystemRestartRequest {
                mode: None,
                auto_restart_when_idle: Some(true),
            }),
        )
        .await
        .expect("toggle auto restart");
        assert!(status.auto_restart_when_idle);

        let _permit = state.try_begin_turn("chat-busy").expect("begin turn");
        let Json(pending) = post_restart(
            State(state.clone()),
            Json(SystemRestartRequest {
                mode: Some("when_idle".to_string()),
                auto_restart_when_idle: None,
            }),
        )
        .await
        .expect("schedule when_idle");
        assert!(pending.restart_pending);
        assert_eq!(pending.active_generating_chats, 1);

        let Json(cancelled) = post_restart(
            State(state.clone()),
            Json(SystemRestartRequest {
                mode: Some("cancel".to_string()),
                auto_restart_when_idle: Some(false),
            }),
        )
        .await
        .expect("cancel restart");
        assert!(!cancelled.restart_pending);
        assert!(!cancelled.auto_restart_when_idle);
    }

    #[tokio::test]
    async fn get_activity_lists_active_turns() {
        let state = test_state().await;
        let _permit = state.try_begin_turn("chat-active").expect("begin turn");
        let Json(resp) = get_activity(State(state.clone())).await;
        assert_eq!(resp.generating.len(), 1);
        assert_eq!(resp.generating[0].chat_id, "chat-active");
        assert!(!resp.generating[0].queued);
    }

    #[tokio::test]
    async fn active_stt_recording_blocks_idle_restart_until_finished() {
        let state = test_state().await;
        state.stt.set_test_recording_active(true);

        let Json(pending) = post_restart(
            State(state.clone()),
            Json(SystemRestartRequest {
                mode: Some("when_idle".to_string()),
                auto_restart_when_idle: None,
            }),
        )
        .await
        .expect("schedule when_idle while mic active");
        assert!(pending.restart_pending);
        assert!(!pending.restarting);
        assert!(pending.stt_recording);
        assert_eq!(pending.active_generating_chats, 0);
        assert!(
            !state.maybe_trigger_pending_restart(),
            "idle restart must wait while microphone is recording"
        );
        assert!(!state.should_exit_for_restart());

        state.stt.set_test_recording_active(false);
        assert!(
            state.maybe_trigger_pending_restart(),
            "idle restart should trigger once microphone recording ends"
        );
        assert!(state.should_exit_for_restart());
        assert!(state.system_update_status().restarting);
    }
}
