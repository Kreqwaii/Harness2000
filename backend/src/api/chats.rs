use std::{collections::HashSet, time::Duration};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::{
    db,
    error::AppError,
    models::{
        ChatDetailResponse, ChatSummary, CreateChatRequest, GlobalEvent, ReasoningLevel,
        RewindRequest, RewindResponse, UpdateChatRequest,
    },
    state::AppState,
};

const WAIT_TITLE_TIMEOUT_SECS: u64 = 30;

fn overlay_status(state: &AppState, mut chat: ChatSummary) -> ChatSummary {
    chat.status = if state.is_generating(&chat.id) {
        "generating".to_string()
    } else {
        "idle".to_string()
    };
    chat
}

/// Lists all chats ordered by recent activity with live generation status.
pub async fn list_chats(State(state): State<AppState>) -> Result<Json<Vec<ChatSummary>>, AppError> {
    let chats = db::chats::list_chats(&state.db).await?;
    let overlaid = chats
        .into_iter()
        .map(|chat| overlay_status(&state, chat))
        .collect();
    Ok(Json(overlaid))
}

/// Creates a new chat using provided settings or the default provider and model.
pub async fn create_chat(
    State(state): State<AppState>,
    body: Option<Json<CreateChatRequest>>,
) -> Result<(StatusCode, Json<ChatSummary>), AppError> {
    let req = body.map(|Json(payload)| payload);
    let requested_provider = req
        .as_ref()
        .and_then(|r| r.provider_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let requested_model = req
        .as_ref()
        .and_then(|r| r.model.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let project_id = req
        .as_ref()
        .and_then(|r| r.project_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let reasoning = req
        .as_ref()
        .and_then(|r| r.reasoning)
        .unwrap_or(ReasoningLevel::Off);

    let (provider_id, model) = match requested_provider {
        Some(pid) => (Some(pid), requested_model.unwrap_or_default()),
        None => {
            let (default_pid, default_model) =
                db::providers::pick_default_provider_model(&state.db).await?;
            (default_pid, requested_model.unwrap_or(default_model))
        }
    };

    let chat = db::chats::create_chat(&state.db, provider_id, model, reasoning, project_id).await?;
    tracing::info!(chat_id = %chat.id, "Created chat");
    Ok((StatusCode::CREATED, Json(overlay_status(&state, chat))))
}

/// Returns chat metadata with live status, ordered message history, and any active live turn snapshot.
pub async fn get_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ChatDetailResponse>, AppError> {
    let mut live_turn = state.get_live_turn(&id);
    let mut chat = db::chats::get_chat(&state.db, &id).await?;
    let mut messages = db::chats::list_messages(&state.db, &id).await?;

    if let Some(ref snap) = live_turn {
        let finished_now = !state.has_live_turn_run(&id, &snap.run_id);
        let already_in_db = snap
            .after_seq
            .is_some_and(|after| messages.iter().any(|m| m.seq > after && m.role == "assistant"));
        if finished_now || already_in_db {
            live_turn = None;
            if finished_now {
                chat = db::chats::get_chat(&state.db, &id).await?;
                messages = db::chats::list_messages(&state.db, &id).await?;
            }
            chat = overlay_status(&state, chat);
        } else {
            chat.status = "generating".to_string();
        }
    } else {
        chat = overlay_status(&state, chat);
    }

    Ok(Json(ChatDetailResponse {
        chat,
        messages,
        live_turn,
    }))
}

/// Updates chat title, provider, model, or reasoning level.
pub async fn update_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateChatRequest>,
) -> Result<Json<ChatSummary>, AppError> {
    if req.title.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        state.cancel_title_generation(&id);
    }
    let chat = db::chats::update_chat(&state.db, &id, &req).await?;
    Ok(Json(overlay_status(&state, chat)))
}

/// Stops any active turn on the chat and deletes it without killing background terminals.
pub async fn delete_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    state.clear_pending_wakeups(&id);
    state.stop_turn(&id);
    state.cancel_title_generation(&id);
    db::chats::delete_chat(&state.db, &id).await?;
    state.snapshots.cleanup_chat_artifacts(&id).await;
    state.attachments.cleanup_chat_dir(&id).await;
    tracing::info!(chat_id = %id, "Deleted chat");
    Ok(Json(json!({ "ok": true })))
}

/// Signals cancellation for an active generation turn on the chat.
pub async fn stop_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let stopped = state.stop_turn(&id);
    if stopped {
        state.cancel_title_generation(&id);
        tracing::info!(chat_id = %id, "Requested stop for active chat turn");
    }
    Ok(Json(json!({ "stopped": stopped })))
}

/// Rewinds chat history, active turn terminals, and file changes back to a user message sequence number if idle.
pub async fn rewind_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RewindRequest>,
) -> Result<Json<RewindResponse>, AppError> {
    let _permit = state.try_begin_turn(&id).map_err(|_| {
        AppError::Conflict("Cannot rewind while chat is generating".into())
    })?;

    db::chats::validate_rewind_target(&state.db, &id, req.message_seq).await?;

    let removed_terminals = state
        .terminals
        .kill_and_remove_from_seq(&id, req.message_seq)
        .await;
    state.clear_pending_wakeups_from_seq(&id, req.message_seq);

    let mut refreshed_seqs = HashSet::new();
    for (term_id, turn_seq) in &removed_terminals {
        state.broadcast_event(GlobalEvent::TerminalRemoved {
            id: term_id.clone(),
        });
        if refreshed_seqs.insert(*turn_seq) {
            state
                .snapshots
                .finalize_or_refresh_turn_snapshot(&id, *turn_seq)
                .await;
        }
    }

    state
        .snapshots
        .restore_for_rewind(&id, req.message_seq)
        .await?;

    let backup_files = state
        .snapshots
        .collect_backup_files_from_seq(&id, req.message_seq)
        .await?;

    let (target_att_entries, all_att_rel_paths) =
        db::chats::collect_rewind_attachments(&state.db, &id, req.message_seq).await?;
    let restored_images = state
        .attachments
        .load_restored_images(target_att_entries)
        .await;

    let mut response = db::chats::rewind_messages(&state.db, &id, req.message_seq).await?;
    response.restored_images = restored_images;
    state
        .snapshots
        .cleanup_backup_files(&id, &backup_files)
        .await;
    state
        .attachments
        .delete_rel_paths(&all_att_rel_paths)
        .await;

    if response.messages.is_empty() {
        state.cancel_title_generation(&id);
    }
    tracing::info!(
        chat_id = %id,
        message_seq = req.message_seq,
        killed_terminals = removed_terminals.len(),
        remaining = response.messages.len(),
        "Rewound chat messages and files"
    );

    drop(_permit);
    let earlier_wakeups = state.take_pending_wakeups(&id);
    if !earlier_wakeups.is_empty() {
        tokio::spawn(crate::api::chat_stream::handle_terminal_wakeup_batch(
            state.clone(),
            id,
            earlier_wakeups,
        ));
    }

    Ok(Json(response))
}

/// Awaits an in-flight background title generation task (if any) and returns the chat title.
pub async fn wait_chat_title(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let maybe_rx = state.subscribe_active_title(&id);
    let chat = db::chats::get_chat(&state.db, &id).await?;
    if !chat.title.trim().is_empty() {
        return Ok(Json(json!({ "chat_id": id, "title": chat.title })));
    }

    if let Some(mut rx) = maybe_rx {
        if rx.borrow().is_none() {
            let _ = tokio::time::timeout(
                Duration::from_secs(WAIT_TITLE_TIMEOUT_SECS),
                rx.changed(),
            )
            .await;
        }
        let updated = db::chats::get_chat(&state.db, &id).await?;
        return Ok(Json(json!({ "chat_id": id, "title": updated.title })));
    }

    Ok(Json(json!({ "chat_id": id, "title": chat.title })))
}
