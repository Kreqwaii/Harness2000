use axum::{
    extract::{Path, Query, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    error::AppError,
    models::{GlobalEvent, TerminalStdinRequest, TerminalSummaryDto},
    state::AppState,
};

/// Optional query parameters for filtering background terminals by owning chat.
#[derive(Debug, Deserialize)]
pub struct ListTerminalsQuery {
    pub chat_id: Option<String>,
}

/// Lists tracked background terminals, optionally filtered by `chat_id`.
pub async fn list_terminals(
    State(state): State<AppState>,
    Query(query): Query<ListTerminalsQuery>,
) -> Json<Vec<TerminalSummaryDto>> {
    let chat_id = query
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    Json(state.terminals.list_summaries(chat_id))
}

/// Kills a running background terminal (suppressing wakeup) or dismisses a finished entry from the UI.
pub async fn delete_terminal(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let outcome = state
        .terminals
        .kill_or_dismiss_from_ui(&id)
        .map_err(AppError::NotFound)?;

    match outcome {
        Some(updated) => {
            tracing::info!(terminal_id = %id, "Killed background terminal from UI");
            state.broadcast_event(GlobalEvent::TerminalUpdated(updated));
        }
        None => {
            tracing::info!(terminal_id = %id, "Dismissed finished terminal from UI");
            state.broadcast_event(GlobalEvent::TerminalRemoved { id });
        }
    }

    Ok(Json(json!({ "ok": true })))
}

/// Writes input text to a running background terminal's standard input.
pub async fn send_terminal_stdin(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<TerminalStdinRequest>,
) -> Result<Json<Value>, AppError> {
    state
        .terminals
        .write_stdin_from_ui(&id, &req.input)
        .map_err(AppError::BadRequest)?;
    Ok(Json(json!({ "ok": true })))
}
