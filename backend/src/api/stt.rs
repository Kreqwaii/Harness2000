use axum::{extract::State, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    error::AppError,
    state::AppState,
    stt::{
        decode_wav_base64_to_16k_mono_f32, SttStatusResponse, SttTranscriptionResult,
    },
};

#[derive(Debug, Default, Deserialize)]
pub struct StartRecordingRequest {
    #[serde(default)]
    pub owner_key: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TranscribeRequest {
    #[serde(default)]
    pub wav_base64: Option<String>,
    #[serde(default)]
    pub samples_16k_f32: Option<Vec<f32>>,
}

/// `GET /api/stt/status`
pub async fn get_status(State(state): State<AppState>) -> Json<SttStatusResponse> {
    let was_busy = state.stt.is_recording_or_transcribing();
    let status = state.stt.status();
    if was_busy != state.stt.is_recording_or_transcribing() {
        let _ = state.poll_and_broadcast_update_status();
    }
    Json(status)
}

/// `POST /api/stt/start`
pub async fn start_recording(
    State(state): State<AppState>,
    req: Option<Json<StartRecordingRequest>>,
) -> Result<Json<Value>, AppError> {
    let owner_key = req.and_then(|Json(body)| body.owner_key);
    state.stt.start_recording(owner_key).await?;
    let _ = state.poll_and_broadcast_update_status();
    Ok(Json(json!({ "recording": true })))
}

/// `POST /api/stt/stop`
pub async fn stop_recording(
    State(state): State<AppState>,
) -> Result<Json<SttTranscriptionResult>, AppError> {
    let res = state.stt.stop_and_transcribe().await;
    let _ = state.poll_and_broadcast_update_status();
    Ok(Json(res?))
}

/// `POST /api/stt/cancel`
pub async fn cancel_recording(State(state): State<AppState>) -> Result<Json<Value>, AppError> {
    let res = state.stt.cancel_recording().await;
    let _ = state.poll_and_broadcast_update_status();
    res?;
    Ok(Json(json!({ "cancelled": true })))
}

/// `POST /api/stt/transcribe`
pub async fn transcribe_audio(
    State(state): State<AppState>,
    Json(req): Json<TranscribeRequest>,
) -> Result<Json<SttTranscriptionResult>, AppError> {
    let samples = if let Some(ref b64) = req.wav_base64 {
        decode_wav_base64_to_16k_mono_f32(b64).map_err(AppError::BadRequest)?
    } else if let Some(samples) = req.samples_16k_f32 {
        samples
    } else {
        return Err(AppError::BadRequest(
            "Either 'wav_base64' or 'samples_16k_f32' must be provided".to_string(),
        ));
    };

    let result = state.stt.transcribe_samples(samples).await?;
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stt::SttService;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn test_state_with_missing_stt() -> AppState {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        let base = std::env::temp_dir().join(format!("h2k_api_stt_{}", uuid::Uuid::new_v4()));
        let stt = SttService::new(
            base.join("stt"),
            base.join("stt").join("models").join("ggml-large-v3-turbo-q8_0.bin"),
            base.join("dump"),
        );
        AppState::new(
            pool,
            base.join("snaps"),
            base.join("att"),
            base.join("cfg"),
        )
        .with_stt(stt)
    }

    #[tokio::test]
    async fn status_and_cancel_handlers_succeed_and_transcribe_validates_payload() {
        let state = test_state_with_missing_stt().await;

        let Json(status) = get_status(State(state.clone())).await;
        assert!(!status.available);
        assert!(!status.recording);

        let Json(cancelled) = cancel_recording(State(state.clone()))
            .await
            .expect("cancel recording should succeed");
        assert_eq!(cancelled["cancelled"], json!(true));

        let empty_err = transcribe_audio(
            State(state.clone()),
            Json(TranscribeRequest {
                wav_base64: None,
                samples_16k_f32: None,
            }),
        )
        .await
        .expect_err("empty transcribe payload must be rejected");
        assert!(matches!(empty_err, AppError::BadRequest(_)));

        let bad_b64_err = transcribe_audio(
            State(state),
            Json(TranscribeRequest {
                wav_base64: Some("%%%not-base64%%%".to_string()),
                samples_16k_f32: None,
            }),
        )
        .await
        .expect_err("invalid base64 must be rejected");
        assert!(matches!(bad_b64_err, AppError::BadRequest(_)));
    }
}

