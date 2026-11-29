use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;

use crate::{
    error::AppError,
    models::{
        SystemActivityResponse, SystemRestartRequest, SystemSettings, SystemUpdateStatus,
        TestNotificationResponse, UpdateSystemSettingsRequest,
    },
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

/// `GET /api/system/settings` — returns runtime settings (hot-reloaded from `config/settings.json`).
pub async fn get_settings(State(state): State<AppState>) -> Json<SystemSettings> {
    Json(state.get_system_settings())
}

/// `PUT /api/system/settings` — validates, saves to `config/settings.json`, and applies live.
pub async fn put_settings(
    State(state): State<AppState>,
    Json(req): Json<UpdateSystemSettingsRequest>,
) -> Result<Json<SystemSettings>, AppError> {
    Ok(Json(state.update_system_settings(req)?))
}

/// `POST /api/system/notifications/test` — sends a test completion notification and/or sound.
pub async fn post_test_notification(
    State(state): State<AppState>,
) -> Json<TestNotificationResponse> {
    Json(state.trigger_test_notification())
}

#[derive(Debug, Deserialize)]
pub struct SoundQuery {
    #[serde(default)]
    pub kind: Option<String>,
}

/// `GET /api/system/notifications/sound` — returns the active completion sound (or `?kind=urgent` alert sound) as a PCM WAV stream.
pub async fn get_notification_sound(
    State(state): State<AppState>,
    Query(query): Query<SoundQuery>,
) -> impl IntoResponse {
    let wav = if query.kind.as_deref() == Some("urgent") {
        crate::notifications::urgent_alert_wav().to_vec()
    } else {
        crate::notifications::load_notification_sound_wav(&state.config_dir)
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "audio/wav"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        wav,
    )
}

/// `POST /api/system/notifications/sound` — converts an uploaded audio/video file (MP4/MP3/WAV/etc.)
/// to `config/notification_sound.wav` via `ffmpeg` and updates `config/settings.json`.
pub async fn upload_notification_sound(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<SystemSettings>, AppError> {
    let raw_name = headers
        .get("x-filename")
        .and_then(|v| v.to_str().ok())
        .map(percent_decode_filename)
        .unwrap_or_else(|| "custom_sound.mp4".to_string());

    let display_name =
        crate::notifications::import_custom_sound(&state.config_dir, &raw_name, &body).await?;
    let updated = state.set_custom_notification_sound_name(Some(display_name))?;
    Ok(Json(updated))
}

/// `DELETE /api/system/notifications/sound` — removes any custom sound and restores the default chime.
pub async fn delete_notification_sound(
    State(state): State<AppState>,
) -> Result<Json<SystemSettings>, AppError> {
    crate::notifications::remove_custom_sound(&state.config_dir).map_err(|err| {
        AppError::Internal(format!("Failed to delete custom notification sound: {err}"))
    })?;
    let updated = state.set_custom_notification_sound_name(None)?;
    Ok(Json(updated))
}

fn percent_decode_filename(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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

    #[tokio::test]
    async fn get_and_put_settings_persist_validate_and_hot_reload() {
        let state = test_state().await;

        let Json(initial) = get_settings(State(state.clone())).await;
        assert_eq!(
            initial.max_concurrent_subagents,
            crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS
        );
        assert!(initial.completion_notifications_enabled);
        assert!(initial.completion_sound_enabled);
        assert_eq!(
            initial.completion_sound_volume,
            crate::state::DEFAULT_COMPLETION_SOUND_VOLUME
        );
        assert!(initial.completion_sound_name.is_none());
        assert!(!initial.usage_guard_enabled);
        assert!(!state.usage_guard.is_enabled());

        let err_zero = put_settings(
            State(state.clone()),
            Json(UpdateSystemSettingsRequest {
                max_concurrent_subagents: Some(0),
                ..Default::default()
            }),
        )
        .await
        .expect_err("0 should fail with 400");
        assert!(matches!(err_zero, AppError::BadRequest(_)));

        let err_vol = put_settings(
            State(state.clone()),
            Json(UpdateSystemSettingsRequest {
                completion_sound_volume: Some(101),
                ..Default::default()
            }),
        )
        .await
        .expect_err("101 volume should fail with 400");
        assert!(matches!(err_vol, AppError::BadRequest(_)));

        let Json(saved) = put_settings(
            State(state.clone()),
            Json(UpdateSystemSettingsRequest {
                max_concurrent_subagents: Some(20),
                completion_sound_volume: Some(95),
                ..Default::default()
            }),
        )
        .await
        .expect("valid save");
        assert_eq!(saved.max_concurrent_subagents, 20);
        assert!(saved.completion_notifications_enabled);
        assert!(saved.completion_sound_enabled);
        assert_eq!(saved.completion_sound_volume, 95);
        assert!(std::path::Path::new(&saved.settings_path).is_file());

        // Partial update for notifications preserves max_concurrent_subagents and volume.
        let Json(toggled) = put_settings(
            State(state.clone()),
            Json(UpdateSystemSettingsRequest {
                completion_notifications_enabled: Some(false),
                completion_sound_enabled: Some(false),
                usage_guard_enabled: Some(true),
                ..Default::default()
            }),
        )
        .await
        .expect("valid notification toggle");
        assert_eq!(toggled.max_concurrent_subagents, 20);
        assert!(!toggled.completion_notifications_enabled);
        assert!(!toggled.completion_sound_enabled);
        assert_eq!(toggled.completion_sound_volume, 95);
        assert!(toggled.usage_guard_enabled);
        assert!(state.usage_guard.is_enabled());

        let Json(test_when_off) = post_test_notification(State(state.clone())).await;
        assert!(!test_when_off.notified);
        assert!(!test_when_off.sound_played);
        assert!(!test_when_off.suppressed);

        // Upload valid WAV as custom notification sound and reset back to default.
        let mut headers = HeaderMap::new();
        headers.insert("x-filename", "alert%20chime.wav".parse().unwrap());
        let sample_wav = Bytes::from(crate::notifications::build_completion_chime_wav());
        let Json(uploaded) = upload_notification_sound(State(state.clone()), headers, sample_wav)
            .await
            .expect("valid wav upload");
        assert_eq!(
            uploaded.completion_sound_name.as_deref(),
            Some("alert chime.wav")
        );
        assert!(crate::notifications::custom_sound_wav_path(&state.config_dir).is_file());

        let Json(reset_sound) = delete_notification_sound(State(state.clone()))
            .await
            .expect("delete custom sound");
        assert!(reset_sound.completion_sound_name.is_none());
        assert!(!crate::notifications::custom_sound_wav_path(&state.config_dir).is_file());

        // Editing settings.json directly on disk is reflected immediately by GET.
        std::fs::write(
            &saved.settings_path,
            "{\n  \"max_concurrent_subagents\": 12,\n  \"completion_notifications_enabled\": true,\n  \"completion_sound_enabled\": false,\n  \"completion_sound_volume\": 40,\n  \"usage_guard_enabled\": false\n}\n",
        )
        .unwrap();
        let Json(reloaded) = get_settings(State(state.clone())).await;
        assert_eq!(reloaded.max_concurrent_subagents, 12);
        assert!(reloaded.completion_notifications_enabled);
        assert!(!reloaded.completion_sound_enabled);
        assert_eq!(reloaded.completion_sound_volume, 40);
        assert!(!reloaded.usage_guard_enabled);
        assert!(!state.usage_guard.is_enabled());

        let Json(test_when_on_in_cfg_test) = post_test_notification(State(state.clone())).await;
        assert!(test_when_on_in_cfg_test.suppressed);

        if let Some(parent) = state.config_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
