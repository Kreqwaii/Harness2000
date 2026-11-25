use std::{collections::HashSet, time::Duration};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    db,
    error::AppError,
    models::{
        AccessMode, ChatDetailResponse, ChatSummary, CreateChatRequest, CreateSideChatRequest,
        GlobalEvent, MessageDto, ReasoningLevel, RewindRequest, RewindResponse,
        SubagentSwarmResponse, SubmitChoiceRequest, SubmitToolApprovalRequest,
        ToolCallDetailResponse, TurnBlock, UpdateChatRequest,
    },
    state::AppState,
};

const WAIT_TITLE_TIMEOUT_SECS: u64 = 30;
const COMPACT_TOOL_THRESHOLD_BYTES: usize = 4096;
const COMPACT_TOOL_PREVIEW_BYTES: usize = 1024;
const COMPACT_TOOL_SUFFIX: &str = "\n… [truncated]";
const COMPACT_AGENT_MSG_BYTES: usize = 160;
const COMPACT_ELLIPSIS_SUFFIX: &str = "…";

#[derive(Debug, Default, Deserialize)]
pub struct GetChatQuery {
    pub compact_tools: Option<u8>,
}

#[derive(Debug, Default, Deserialize)]
pub struct GetSubagentsQuery {
    pub compact: Option<u8>,
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchChatsQuery {
    pub q: Option<String>,
    pub limit: Option<usize>,
}

fn truncate_utf8(s: &str, max_bytes: usize, suffix: &str) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&s[..end]);
    out.push_str(suffix);
    out
}

fn compact_message_tool_blocks(messages: &mut [MessageDto]) {
    for msg in messages {
        for block in &mut msg.blocks {
            if let TurnBlock::ToolCall {
                arguments,
                result,
                truncated,
                ..
            } = block
            {
                let mut was_truncated = false;
                if arguments.len() > COMPACT_TOOL_THRESHOLD_BYTES {
                    *arguments =
                        truncate_utf8(arguments, COMPACT_TOOL_PREVIEW_BYTES, COMPACT_TOOL_SUFFIX);
                    was_truncated = true;
                }
                if let Some(ref mut res) = result {
                    if res.len() > COMPACT_TOOL_THRESHOLD_BYTES {
                        *res = truncate_utf8(res, COMPACT_TOOL_PREVIEW_BYTES, COMPACT_TOOL_SUFFIX);
                        was_truncated = true;
                    }
                }
                if was_truncated {
                    *truncated = Some(true);
                }
            }
        }
    }
}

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

/// Lists all `/btw` side chats across all root sessions with live generation status.
pub async fn list_all_side_chats(
    State(state): State<AppState>,
) -> Result<Json<Vec<ChatSummary>>, AppError> {
    let side_chats = db::subagents::list_all_side_chats(&state.db).await?;
    let overlaid = side_chats
        .into_iter()
        .map(|chat| overlay_status(&state, chat))
        .collect();
    Ok(Json(overlaid))
}

/// Searches main chats and `/btw` side chats by title and (for queries >= 3 chars) user prompts.
pub async fn search_chats(
    State(state): State<AppState>,
    Query(query): Query<SearchChatsQuery>,
) -> Result<Json<Vec<db::chats::ChatSearchResult>>, AppError> {
    let q = query.q.as_deref().unwrap_or("");
    let mut results = db::chats::search_chats(&state.db, q, query.limit).await?;
    for item in &mut results {
        item.status = if state.is_generating(&item.id) {
            "generating".to_string()
        } else {
            "idle".to_string()
        };
    }
    Ok(Json(results))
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
    let rule_profile = req.as_ref().and_then(|r| r.rule_profile.clone());
    let rule_overrides = req.as_ref().and_then(|r| r.rule_overrides.clone());
    let access_mode = req
        .as_ref()
        .and_then(|r| r.access_mode)
        .unwrap_or(AccessMode::All);

    let (provider_id, model) = match requested_provider {
        Some(pid) => (Some(pid), requested_model.unwrap_or_default()),
        None => {
            let (default_pid, default_model) =
                db::providers::pick_default_provider_model(&state.db).await?;
            (default_pid, requested_model.unwrap_or(default_model))
        }
    };

    let chat = db::chats::create_chat_with_access_mode(
        &state.db,
        "",
        provider_id,
        model,
        reasoning,
        project_id,
        rule_profile,
        rule_overrides,
        access_mode,
    )
    .await?;
    let overlaid = overlay_status(&state, chat);
    state.broadcast_event(GlobalEvent::ChatCreated(overlaid.clone()));
    tracing::info!(chat_id = %overlaid.id, "Created chat");
    Ok((StatusCode::CREATED, Json(overlaid)))
}

/// Returns chat metadata with live status, ordered message history, and any active live turn snapshot.
pub async fn get_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<GetChatQuery>,
) -> Result<Json<ChatDetailResponse>, AppError> {
    let mut live_turn = state.get_live_turn(&id);
    let mut chat = db::chats::get_chat(&state.db, &id).await?;
    let mut messages = db::chats::list_messages(&state.db, &id).await?;

    if let Some(ref snap) = live_turn {
        let finished_now = !state.has_live_turn_run(&id, &snap.run_id);
        let finalized_in_db = snap.after_seq.is_some_and(|after| {
            messages
                .iter()
                .any(|m| m.seq > after && m.role == "assistant" && m.timings.is_some())
        });
        if finished_now || finalized_in_db {
            live_turn = None;
            if finished_now {
                chat = db::chats::get_chat(&state.db, &id).await?;
                messages = db::chats::list_messages(&state.db, &id).await?;
            }
            chat = overlay_status(&state, chat);
        } else {
            chat.status = "generating".to_string();
            if let Some(ref cp_id) = snap.checkpoint_message_id {
                messages.retain(|m| &m.id != cp_id);
            }
            if let Some(after) = snap.after_seq {
                messages.retain(|m| {
                    !(m.seq > after && m.role == "assistant" && m.timings.is_none())
                });
            }
        }
    } else {
        chat = overlay_status(&state, chat);
    }

    if let Some(ref mut snap) = live_turn {
        if snap.file_changes.is_empty() {
            if let Some(after_seq) = snap.after_seq {
                if let Ok(changes) =
                    db::file_changes::list_for_turn(&state.db, &id, after_seq).await
                {
                    if !changes.is_empty() {
                        snap.file_changes = changes;
                    }
                }
            }
        }
    }

    let compactions = db::chats::list_compactions(&state.db, &id).await?;

    if chat.context_tokens == 0
        && (!messages.is_empty() || !compactions.is_empty() || chat.is_side_chat)
    {
        let snapshot_messages = if chat.is_side_chat && compactions.is_empty() {
            db::chats::get_chat_snapshot_messages(&state.db, &id)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let estimated = db::chats::estimate_persisted_chat_tokens_with_snapshot(
            &snapshot_messages,
            &messages,
            &compactions,
        );
        if estimated > 0 {
            chat.context_tokens = estimated;
            let _ = db::chats::update_chat_context_tokens(&state.db, &id, estimated).await;
        }
    }

    if query.compact_tools == Some(1) {
        compact_message_tool_blocks(&mut messages);
    }

    Ok(Json(ChatDetailResponse {
        chat,
        messages,
        compactions,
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
    let overlaid = overlay_status(&state, chat);
    if overlaid.is_root_chat() {
        state.broadcast_event(GlobalEvent::ChatUpdated(overlaid.clone()));
    } else {
        state.broadcast_event(GlobalEvent::SubagentUpdated(overlaid.clone()));
    }
    Ok(Json(overlaid))
}

/// Branches a new `/btw` side chat off `id` with a frozen snapshot of its current context.
pub async fn create_side_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
    req: Option<Json<CreateSideChatRequest>>,
) -> Result<(StatusCode, Json<ChatSummary>), AppError> {
    let payload = req.map(|Json(r)| r).unwrap_or_default();
    let side_chat = db::subagents::create_side_chat(&state.db, &id, &payload).await?;
    let overlaid = overlay_status(&state, side_chat);
    state.broadcast_event(GlobalEvent::SubagentUpdated(overlaid.clone()));
    tracing::info!(
        side_chat_id = %overlaid.id,
        source_chat_id = %id,
        handle = ?overlaid.agent_name,
        "Created /btw side chat"
    );
    Ok((StatusCode::CREATED, Json(overlaid)))
}

/// Returns the full subagent graph, `/btw` side chats, and communication history for the root session containing `id`.
pub async fn get_chat_subagents(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<GetSubagentsQuery>,
) -> Result<Json<SubagentSwarmResponse>, AppError> {
    let chat = db::chats::get_chat(&state.db, &id).await?;
    let root_chat_id = db::subagents::root_id_of(&chat).to_string();
    let subagents = db::subagents::list_swarm_subagents(&state.db, &root_chat_id)
        .await?
        .into_iter()
        .map(|sub| overlay_status(&state, sub))
        .collect();
    let side_chats = db::subagents::list_side_chats(&state.db, &root_chat_id)
        .await?
        .into_iter()
        .map(|sc| overlay_status(&state, sc))
        .collect();
    let mut messages = db::subagents::list_agent_messages(&state.db, &root_chat_id).await?;
    if query.compact == Some(1) {
        for msg in &mut messages {
            if msg.content.len() > COMPACT_AGENT_MSG_BYTES {
                msg.content =
                    truncate_utf8(&msg.content, COMPACT_AGENT_MSG_BYTES, COMPACT_ELLIPSIS_SUFFIX);
            }
        }
    }

    Ok(Json(SubagentSwarmResponse {
        root_chat_id,
        subagents,
        side_chats,
        messages,
    }))
}

/// Stops active turns, kills background terminals, removes DB records, and cleans disk artifacts for `id` and its descendants.
pub async fn purge_chat_and_descendants(
    state: &AppState,
    id: &str,
    kill_terminals: bool,
) -> Result<Vec<String>, AppError> {
    let chat = db::chats::get_chat(&state.db, id).await?;
    let root_chat_id = db::subagents::root_id_of(&chat).to_string();
    let delete_ids = db::subagents::list_delete_chat_ids(&state.db, id).await?;

    for cid in &delete_ids {
        state.choices.cancel_chat(cid);
        state.clear_pending_wakeups(cid);
        state.cleanup_chat_task_runtime(cid);
        state.stop_turn(cid);
        state.cancel_title_generation(cid);
        if kill_terminals {
            let removed_terminals = state.terminals.kill_and_remove_from_seq(cid, i64::MIN).await;
            for (term_id, _) in removed_terminals {
                state.broadcast_event(GlobalEvent::TerminalRemoved { id: term_id });
            }
        }
    }

    db::chats::delete_chat(&state.db, id).await?;

    for cid in &delete_ids {
        state.file_changes.clear_chat(cid);
        state.snapshots.cleanup_chat_artifacts(cid).await;
        state.attachments.cleanup_chat_dir(cid).await;
    }

    if chat.is_root_chat() {
        state.broadcast_event(GlobalEvent::ChatDeleted { id: id.to_string() });
    } else {
        state.broadcast_event(GlobalEvent::SubagentsRemoved {
            root_chat_id,
            chat_ids: delete_ids.clone(),
        });
    }

    Ok(delete_ids)
}

/// Stops active turns across the chat's subtree and deletes it along with disk artifacts.
pub async fn delete_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    purge_chat_and_descendants(&state, &id, false).await?;
    tracing::info!(chat_id = %id, "Deleted chat");
    Ok(Json(json!({ "ok": true })))
}

/// Signals cascading cancellation for active turns on the target chat and all descendant subagents.
pub async fn stop_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    const STOP_SETTLE_TIMEOUT_MS: u64 = 1500;
    const STOP_SETTLE_POLL_MS: u64 = 10;

    let subtree_ids = match db::subagents::list_subtree_chat_ids(&state.db, &id).await {
        Ok(ids) => ids,
        Err(AppError::NotFound(_)) => vec![id.clone()],
        Err(err) => return Err(err),
    };

    let mut stopped_ids = Vec::new();
    for cid in &subtree_ids {
        state.mark_chat_manually_stopped(cid);
        state.reset_task_wakeup_streak(cid);
        state.clear_pending_wakeups(cid);
        if state.stop_turn(cid) {
            stopped_ids.push(cid.clone());
            state.cancel_title_generation(cid);
        }
    }

    let stopped_count = stopped_ids.len();
    let stopped = stopped_count > 0;
    if stopped {
        let deadline =
            tokio::time::Instant::now() + std::time::Duration::from_millis(STOP_SETTLE_TIMEOUT_MS);
        while stopped_ids.iter().any(|cid| state.is_generating(cid))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(STOP_SETTLE_POLL_MS)).await;
        }
        tracing::info!(
            chat_id = %id,
            stopped_count,
            subtree_len = subtree_ids.len(),
            "Requested cascading stop for chat subtree"
        );
    }
    for cid in &subtree_ids {
        crate::api::tasks::mark_tasks_stopped_on_manual_stop(&state, cid).await;
    }
    Ok(Json(json!({ "stopped": stopped, "stopped_count": stopped_count })))
}

/// Rewinds chat history, terminals, spawned subagent branches, and file changes back to `req.message_seq` if idle.
pub async fn rewind_chat(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RewindRequest>,
) -> Result<Json<RewindResponse>, AppError> {
    let chat = db::chats::get_chat(&state.db, &id).await?;
    let lock_ids = if chat.is_root_chat() {
        db::subagents::list_subtree_chat_ids(&state.db, &id).await?
    } else {
        vec![id.clone()]
    };

    let mut permits = Vec::with_capacity(lock_ids.len());
    for cid in &lock_ids {
        let permit = state.try_begin_turn(cid).map_err(|_| {
            AppError::Conflict("Cannot rewind while chat or subagents are generating".into())
        })?;
        permits.push((cid.clone(), permit));
    }
    for cid in &lock_ids {
        state.choices.cancel_chat(cid);
    }

    let is_root = chat.is_root_chat();

    if let Some(tool_call_id) = req
        .tool_call_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return rewind_chat_to_tool(
            state,
            id,
            is_root,
            lock_ids,
            permits,
            req.message_seq,
            tool_call_id,
        )
        .await;
    }

    db::chats::validate_rewind_target(&state.db, &id, req.message_seq).await?;

    let swarm_plan = if is_root {
        db::subagents::plan_swarm_rewind(&state.db, &id, req.message_seq).await?
    } else {
        db::subagents::SwarmRewindPlan::default()
    };

    let mut rewind_targets: Vec<(String, i64)> = vec![(id.clone(), req.message_seq)];
    for del_id in &swarm_plan.deleted_subagent_ids {
        rewind_targets.push((del_id.clone(), 1));
    }
    for (sub_id, min_seq) in &swarm_plan.partial_subagent_rewinds {
        rewind_targets.push((sub_id.clone(), *min_seq));
    }

    let mut total_killed_terminals = 0_usize;
    for (target_cid, min_seq) in &rewind_targets {
        let removed_terminals = state
            .terminals
            .kill_and_remove_from_seq(target_cid, *min_seq)
            .await;
        total_killed_terminals += removed_terminals.len();

        let mut refreshed_seqs = HashSet::new();
        for (term_id, turn_seq) in &removed_terminals {
            state.broadcast_event(GlobalEvent::TerminalRemoved {
                id: term_id.clone(),
            });
            if refreshed_seqs.insert(*turn_seq) {
                state
                    .snapshots
                    .finalize_or_refresh_turn_snapshot(target_cid, *turn_seq)
                    .await;
            }
        }
    }

    state.clear_pending_wakeups_from_seq(&id, req.message_seq, is_root.then_some(req.message_seq));
    if is_root {
        for cid in lock_ids.iter().skip(1) {
            if swarm_plan.deleted_subagent_ids.contains(cid) {
                state.clear_pending_wakeups(cid);
            } else if let Some((_, min_seq)) = swarm_plan
                .partial_subagent_rewinds
                .iter()
                .find(|(sid, _)| sid == cid)
            {
                state.clear_pending_wakeups_from_seq(cid, *min_seq, Some(req.message_seq));
            } else {
                state.clear_pending_wakeups_from_seq(cid, i64::MAX, Some(req.message_seq));
            }
        }
    }

    state
        .snapshots
        .restore_multi_chat_rewind(&rewind_targets)
        .await?;

    let backup_files = state
        .snapshots
        .collect_backup_files_from_seq(&id, req.message_seq)
        .await?;

    let mut partial_sub_backups: Vec<(String, Vec<String>)> = Vec::new();
    for (sub_id, min_seq) in &swarm_plan.partial_subagent_rewinds {
        let files = state
            .snapshots
            .collect_backup_files_from_seq(sub_id, *min_seq)
            .await?;
        if !files.is_empty() {
            partial_sub_backups.push((sub_id.clone(), files));
        }
    }

    let (target_att_entries, mut all_att_rel_paths) =
        db::chats::collect_rewind_attachments(&state.db, &id, req.message_seq).await?;
    all_att_rel_paths.extend(swarm_plan.attachment_rel_paths_to_delete.iter().cloned());

    let restored_images = state
        .attachments
        .load_restored_images(target_att_entries)
        .await;

    let mut touched_rewind_paths: HashSet<String> = HashSet::new();
    for (target_cid, min_seq) in &rewind_targets {
        if let Ok(paths) =
            db::file_changes::list_paths_from_seq(&state.db, target_cid, *min_seq).await
        {
            touched_rewind_paths.extend(paths);
        }
    }

    if is_root {
        db::subagents::apply_swarm_rewind_records(&state.db, &id, req.message_seq, &swarm_plan)
            .await?;
    }

    let mut response = db::chats::rewind_messages(&state.db, &id, req.message_seq).await?;
    response.restored_images = restored_images;

    for (target_cid, min_seq) in &rewind_targets {
        let _ = db::file_changes::delete_from_seq(&state.db, target_cid, *min_seq).await;
        state.file_changes.clear_from_seq(target_cid, *min_seq);
    }
    if !touched_rewind_paths.is_empty() {
        state.broadcast_event(GlobalEvent::FilesChanged {
            paths: touched_rewind_paths.into_iter().collect(),
        });
    }

    let mut rewound_task_chat_ids: Vec<String> = Vec::new();
    for (target_cid, min_seq) in &rewind_targets {
        if swarm_plan.deleted_subagent_ids.contains(target_cid) {
            state.cleanup_chat_task_runtime(target_cid);
            continue;
        }
        state.cancel_task_retry(target_cid);
        state.cancel_filter_recovery(target_cid);
        state.clear_chat_manually_stopped(target_cid);
        state.clear_task_waiting(target_cid);
        state.reset_task_wakeup_streak(target_cid);
        state.clear_task_progress_in_turn(target_cid);
        db::tasks::restore_chat_tasks_from_snapshot(&state.db, target_cid, *min_seq).await?;
        rewound_task_chat_ids.push(target_cid.clone());
    }

    state
        .snapshots
        .cleanup_backup_files(&id, &backup_files)
        .await;
    for (sub_id, files) in &partial_sub_backups {
        state.snapshots.cleanup_backup_files(sub_id, files).await;
    }
    for del_id in &swarm_plan.deleted_subagent_ids {
        state.snapshots.cleanup_chat_artifacts(del_id).await;
        state.attachments.cleanup_chat_dir(del_id).await;
    }
    state
        .attachments
        .delete_rel_paths(&all_att_rel_paths)
        .await;

    if is_root {
        if !swarm_plan.deleted_subagent_ids.is_empty() {
            state.broadcast_event(GlobalEvent::SubagentsRemoved {
                root_chat_id: id.clone(),
                chat_ids: swarm_plan.deleted_subagent_ids.clone(),
            });
        }
        for (sub_id, min_seq) in &swarm_plan.partial_subagent_rewinds {
            state.broadcast_event(GlobalEvent::SubagentMessagesRewound {
                root_chat_id: id.clone(),
                chat_id: sub_id.clone(),
                from_seq: *min_seq,
            });
        }
    }

    if response.messages.is_empty() && is_root {
        state.cancel_title_generation(&id);
    }
    tracing::info!(
        chat_id = %id,
        message_seq = req.message_seq,
        killed_terminals = total_killed_terminals,
        deleted_subagents = swarm_plan.deleted_subagent_ids.len(),
        partial_rewound_subagents = swarm_plan.partial_subagent_rewinds.len(),
        remaining = response.messages.len(),
        "Rewound chat messages, subagent branches, and files"
    );

    drop(permits);
    for target_cid in &rewound_task_chat_ids {
        let _ = crate::api::tasks::broadcast_tasks_snapshot(&state, target_cid).await;
    }
    if let Ok(fresh) = db::chats::get_chat(&state.db, &id).await {
        let overlaid = overlay_status(&state, fresh);
        if is_root {
            state.broadcast_event(GlobalEvent::ChatUpdated(overlaid));
        } else {
            state.broadcast_event(GlobalEvent::SubagentUpdated(overlaid));
        }
    }
    let earlier_wakeups = state.take_pending_wakeups(&id);
    if !earlier_wakeups.is_empty() {
        tokio::spawn(crate::api::chat_stream::handle_wakeup_batch(
            state.clone(),
            id,
            earlier_wakeups,
        ));
    }

    Ok(Json(response))
}

async fn rewind_chat_to_tool<P>(
    state: AppState,
    id: String,
    is_root: bool,
    lock_ids: Vec<String>,
    permits: P,
    message_seq: i64,
    tool_call_id: &str,
) -> Result<Json<RewindResponse>, AppError> {
    let plan = db::chats::plan_tool_rewind(&state.db, &id, message_seq, tool_call_id).await?;
    let after_seq = if plan.keep_target_message {
        message_seq.saturating_add(1)
    } else {
        message_seq
    };
    let origin_cutoff_seq = after_seq;
    // `restore_for_tool_rewind`, `collect_tool_rewind_backup_files`, and `kill_and_remove_for_tool_rewind`
    // all match subsequent turns strictly with `seq > after_seq_exclusive`, i.e. `seq >= after_seq`.
    let after_seq_exclusive = after_seq.saturating_sub(1);
    let removed_tool_ids_set: HashSet<String> = plan.removed_tool_ids.iter().cloned().collect();

    let swarm_plan = if is_root {
        db::subagents::plan_swarm_tool_rewind(
            &state.db,
            &id,
            message_seq,
            plan.keep_target_message,
            &removed_tool_ids_set,
        )
        .await?
    } else {
        db::subagents::SwarmRewindPlan::default()
    };

    let mut other_chat_targets: Vec<(String, i64)> = Vec::new();
    for del_id in &swarm_plan.deleted_subagent_ids {
        other_chat_targets.push((del_id.clone(), 1));
    }
    for (sub_id, min_seq) in &swarm_plan.partial_subagent_rewinds {
        other_chat_targets.push((sub_id.clone(), *min_seq));
    }

    let mut total_killed_terminals = 0_usize;
    let removed_main_terminals = state
        .terminals
        .kill_and_remove_for_tool_rewind(&id, after_seq_exclusive, &removed_tool_ids_set)
        .await;
    total_killed_terminals += removed_main_terminals.len();
    let mut refreshed_main_seqs = HashSet::new();
    for (term_id, turn_seq) in &removed_main_terminals {
        state.broadcast_event(GlobalEvent::TerminalRemoved {
            id: term_id.clone(),
        });
        if refreshed_main_seqs.insert(*turn_seq) {
            state
                .snapshots
                .finalize_or_refresh_turn_snapshot(&id, *turn_seq)
                .await;
        }
    }

    for (target_cid, min_seq) in &other_chat_targets {
        let removed_terminals = state
            .terminals
            .kill_and_remove_from_seq(target_cid, *min_seq)
            .await;
        total_killed_terminals += removed_terminals.len();

        let mut refreshed_seqs = HashSet::new();
        for (term_id, turn_seq) in &removed_terminals {
            state.broadcast_event(GlobalEvent::TerminalRemoved {
                id: term_id.clone(),
            });
            if refreshed_seqs.insert(*turn_seq) {
                state
                    .snapshots
                    .finalize_or_refresh_turn_snapshot(target_cid, *turn_seq)
                    .await;
            }
        }
    }

    // Clear all pending wakeups on target chat (and do not re-trigger handle_wakeup_batch)
    // so the agent stays idle awaiting user input after a tool-level rewind.
    state.clear_pending_wakeups(&id);
    if is_root {
        for cid in lock_ids.iter().skip(1) {
            if swarm_plan.deleted_subagent_ids.contains(cid) {
                state.clear_pending_wakeups(cid);
            } else if let Some((_, min_seq)) = swarm_plan
                .partial_subagent_rewinds
                .iter()
                .find(|(sid, _)| sid == cid)
            {
                state.clear_pending_wakeups_from_seq(cid, *min_seq, Some(origin_cutoff_seq));
            } else {
                state.clear_pending_wakeups_from_seq(cid, i64::MAX, Some(origin_cutoff_seq));
            }
        }
    }

    state
        .snapshots
        .restore_for_tool_rewind(
            &id,
            after_seq_exclusive,
            &plan.removed_tool_ids,
            &other_chat_targets,
        )
        .await?;

    if plan.keep_target_message {
        state
            .snapshots
            .finalize_or_refresh_turn_snapshot(&id, message_seq)
            .await;
    }

    let backup_files_by_chat = state
        .snapshots
        .collect_tool_rewind_backup_files(
            &id,
            after_seq_exclusive,
            &plan.removed_tool_ids,
            &other_chat_targets,
        )
        .await?;

    let (_, mut all_att_rel_paths) =
        db::chats::collect_rewind_attachments(&state.db, &id, after_seq).await?;
    all_att_rel_paths.extend(swarm_plan.attachment_rel_paths_to_delete.iter().cloned());

    let mut touched_rewind_paths: HashSet<String> = HashSet::new();
    if let Ok(paths) = db::file_changes::list_paths_from_seq(&state.db, &id, message_seq).await {
        touched_rewind_paths.extend(paths);
    }
    for (target_cid, min_seq) in &other_chat_targets {
        if let Ok(paths) =
            db::file_changes::list_paths_from_seq(&state.db, target_cid, *min_seq).await
        {
            touched_rewind_paths.extend(paths);
        }
    }

    if is_root {
        db::subagents::apply_swarm_rewind_records(
            &state.db,
            &id,
            origin_cutoff_seq,
            &swarm_plan,
        )
        .await?;
    }

    let response = db::chats::rewind_to_tool(&state.db, &id, message_seq, tool_call_id).await?;

    let _ = db::file_changes::delete_from_seq(&state.db, &id, message_seq).await;
    state.file_changes.clear_from_seq(&id, message_seq);
    for (target_cid, min_seq) in &other_chat_targets {
        let _ = db::file_changes::delete_from_seq(&state.db, target_cid, *min_seq).await;
        state.file_changes.clear_from_seq(target_cid, *min_seq);
    }
    if !touched_rewind_paths.is_empty() {
        state.broadcast_event(GlobalEvent::FilesChanged {
            paths: touched_rewind_paths.into_iter().collect(),
        });
    }

    let mut rewound_task_chat_ids: Vec<String> = Vec::new();
    let task_targets = std::iter::once((id.clone(), after_seq)).chain(other_chat_targets.iter().cloned());
    for (target_cid, min_seq) in task_targets {
        if swarm_plan.deleted_subagent_ids.contains(&target_cid) {
            state.cleanup_chat_task_runtime(&target_cid);
            continue;
        }
        state.cancel_task_retry(&target_cid);
        state.cancel_filter_recovery(&target_cid);
        state.clear_chat_manually_stopped(&target_cid);
        state.clear_task_waiting(&target_cid);
        state.reset_task_wakeup_streak(&target_cid);
        state.clear_task_progress_in_turn(&target_cid);
        db::tasks::restore_chat_tasks_from_snapshot(&state.db, &target_cid, min_seq).await?;
        rewound_task_chat_ids.push(target_cid);
    }

    state
        .snapshots
        .cleanup_backup_files_by_chat(&backup_files_by_chat)
        .await;
    for del_id in &swarm_plan.deleted_subagent_ids {
        state.snapshots.cleanup_chat_artifacts(del_id).await;
        state.attachments.cleanup_chat_dir(del_id).await;
    }
    state
        .attachments
        .delete_rel_paths(&all_att_rel_paths)
        .await;

    if is_root {
        if !swarm_plan.deleted_subagent_ids.is_empty() {
            state.broadcast_event(GlobalEvent::SubagentsRemoved {
                root_chat_id: id.clone(),
                chat_ids: swarm_plan.deleted_subagent_ids.clone(),
            });
        }
        for (sub_id, min_seq) in &swarm_plan.partial_subagent_rewinds {
            state.broadcast_event(GlobalEvent::SubagentMessagesRewound {
                root_chat_id: id.clone(),
                chat_id: sub_id.clone(),
                from_seq: *min_seq,
            });
        }
    }

    if response.messages.is_empty() && is_root {
        state.cancel_title_generation(&id);
    }
    tracing::info!(
        chat_id = %id,
        message_seq,
        tool_call_id = %tool_call_id,
        keep_target_message = plan.keep_target_message,
        killed_terminals = total_killed_terminals,
        deleted_subagents = swarm_plan.deleted_subagent_ids.len(),
        partial_rewound_subagents = swarm_plan.partial_subagent_rewinds.len(),
        remaining = response.messages.len(),
        "Rewound chat to tool call, subagent branches, and files"
    );

    drop(permits);
    for target_cid in &rewound_task_chat_ids {
        let _ = crate::api::tasks::broadcast_tasks_snapshot(&state, target_cid).await;
    }
    if let Ok(fresh) = db::chats::get_chat(&state.db, &id).await {
        let overlaid = overlay_status(&state, fresh);
        if is_root {
            state.broadcast_event(GlobalEvent::ChatUpdated(overlaid));
        } else {
            state.broadcast_event(GlobalEvent::SubagentUpdated(overlaid));
        }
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

/// Submits a user selection for a pending `Ask_Choice` prompt on the target chat.
pub async fn submit_choice(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<SubmitChoiceRequest>,
) -> Result<Json<Value>, AppError> {
    match state
        .choices
        .submit_choice(&id, &req.tool_call_id, &req.selection)
    {
        Ok(selected) => Ok(Json(json!({ "ok": true, "selection": selected }))),
        Err(msg) if msg.contains("empty") => Err(AppError::BadRequest(msg)),
        Err(msg) => Err(AppError::Conflict(msg)),
    }
}

/// Approves or denies a pending terminal command approval request in Read Only mode.
pub async fn submit_tool_approval(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<SubmitToolApprovalRequest>,
) -> Result<Json<Value>, AppError> {
    let tool_call_id = req.tool_call_id.trim();
    if tool_call_id.is_empty() {
        return Err(AppError::BadRequest(
            "tool_call_id must not be empty".to_string(),
        ));
    }
    match state.approvals.resolve(&id, tool_call_id, req.decision) {
        Ok(_) => Ok(Json(json!({
            "ok": true,
            "decision": req.decision.as_str(),
        }))),
        Err(msg) => Err(AppError::Conflict(msg)),
    }
}

/// Fetches full untrimmed `arguments` and `result` for a single persisted `ToolCall` block.
pub async fn get_message_tool_call(
    State(state): State<AppState>,
    Path((id, message_id, tool_call_id)): Path<(String, String, String)>,
) -> Result<Json<ToolCallDetailResponse>, AppError> {
    let detail = db::chats::get_message_tool_call(&state.db, &id, &message_id, &tool_call_id)
        .await?
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "Tool call '{tool_call_id}' not found in message '{message_id}'"
            ))
        })?;
    Ok(Json(detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_message_tool_blocks_truncates_oversized_utf8_fields_and_sets_flag() {
        let big_cyrillic = "Ж".repeat(3000); // 6000 UTF-8 bytes (> 4096)
        let mut messages = vec![MessageDto {
            id: "m1".to_string(),
            chat_id: "c1".to_string(),
            seq: 1,
            role: "assistant".to_string(),
            thinking: String::new(),
            content: String::new(),
            segments: Vec::new(),
            images: Vec::new(),
            blocks: vec![
                TurnBlock::ToolCall {
                    id: "small".to_string(),
                    name: "Read_File".to_string(),
                    summary: "small.rs".to_string(),
                    arguments: "{\"path\":\"small.rs\"}".to_string(),
                    extra_content: None,
                    result: Some("short result".to_string()),
                    is_error: false,
                    duration_ms: Some(1),
                    image: None,
                    images: Vec::new(),
                    truncated: None,
                },
                TurnBlock::ToolCall {
                    id: "large".to_string(),
                    name: "Read_File".to_string(),
                    summary: "big.rs".to_string(),
                    arguments: "{\"path\":\"big.rs\"}".to_string(),
                    extra_content: None,
                    result: Some(big_cyrillic),
                    is_error: false,
                    duration_ms: Some(5),
                    image: None,
                    images: Vec::new(),
                    truncated: None,
                },
            ],
            wakeup_source: None,
            origin_root_seq: None,
            timings: None,
            stopped: false,
            file_changes: Vec::new(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }];

        compact_message_tool_blocks(&mut messages);

        if let TurnBlock::ToolCall {
            arguments,
            result,
            truncated,
            ..
        } = &messages[0].blocks[0]
        {
            assert_eq!(arguments, "{\"path\":\"small.rs\"}");
            assert_eq!(result.as_deref(), Some("short result"));
            assert_eq!(*truncated, None);
        } else {
            panic!("expected ToolCall");
        }

        if let TurnBlock::ToolCall {
            arguments,
            result,
            truncated,
            ..
        } = &messages[0].blocks[1]
        {
            assert_eq!(arguments, "{\"path\":\"big.rs\"}");
            let res = result.as_deref().expect("result present");
            assert!(res.ends_with(COMPACT_TOOL_SUFFIX));
            assert!(res.len() <= COMPACT_TOOL_PREVIEW_BYTES + COMPACT_TOOL_SUFFIX.len());
            assert_eq!(*truncated, Some(true));
        } else {
            panic!("expected ToolCall");
        }
    }
}
