use std::{collections::HashSet, convert::Infallible, sync::RwLock, time::Duration};

use axum::{
    extract::{Query, State},
    response::sse::{Event, KeepAlive, Sse},
    Json,
};
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::{
    error::AppError,
    models::{GlobalEvent, UpdateEventsWatchRequest, UpdateEventsWatchResponse},
    state::AppState,
};

const DELTA_COALESCE_WINDOW: Duration = Duration::from_millis(16);
const SELECTIVE_AGENT_MSG_THRESHOLD_BYTES: usize = 200;
const SELECTIVE_AGENT_MSG_PREVIEW_BYTES: usize = 160;
const TRUNCATE_ELLIPSIS: &str = "…";

#[derive(Debug, Default, Deserialize)]
pub struct EventsQuery {
    pub selective: Option<u8>,
    pub watch: Option<String>,
}

struct SelectiveSubscriberGuard {
    state: AppState,
    subscriber_id: String,
}

impl Drop for SelectiveSubscriberGuard {
    fn drop(&mut self) {
        self.state
            .unregister_selective_subscriber(&self.subscriber_id);
    }
}

fn parse_watch_ids(raw: Option<&str>) -> HashSet<String> {
    raw.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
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

/// Updates the watched chat IDs for an active selective `/api/events` SSE subscriber.
pub async fn update_events_watch(
    State(state): State<AppState>,
    Json(req): Json<UpdateEventsWatchRequest>,
) -> Result<Json<UpdateEventsWatchResponse>, AppError> {
    let chat_ids: HashSet<String> = req
        .chat_ids
        .into_iter()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .collect();

    match state.update_subscriber_watch(&req.subscriber_id, chat_ids) {
        Some(live_turns) => Ok(Json(UpdateEventsWatchResponse { live_turns })),
        None => Err(AppError::NotFound(format!(
            "Selective SSE subscriber '{}' not found",
            req.subscriber_id
        ))),
    }
}

/// Streams global backend events (terminal updates, project changes, live turn events) over SSE.
pub async fn stream_events(
    State(state): State<AppState>,
    Query(query): Query<EventsQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let is_selective = query.selective == Some(1);
    let (mut rx, initial_turns, selective_ctx) = if is_selective {
        let initial_watch = parse_watch_ids(query.watch.as_deref());
        let (sub_id, watch_arc, rx, turns) = state.register_selective_subscriber(initial_watch);
        let guard = SelectiveSubscriberGuard {
            state: state.clone(),
            subscriber_id: sub_id.clone(),
        };
        (rx, turns, Some((sub_id, watch_arc, guard)))
    } else {
        let (rx, turns) = state.subscribe_with_active_turns();
        (rx, turns, None)
    };

    let mut shutdown_rx = state.subscribe_shutdown();

    let stream = async_stream::stream! {
        let (subscriber_id, watched_set, _subscriber_guard) = match selective_ctx {
            Some((sub_id, watch_arc, guard)) => (Some(sub_id), Some(watch_arc), Some(guard)),
            None => (None, None, None),
        };

        if *shutdown_rx.borrow() {
            return;
        }

        let initial_usage_status = state.usage_guard.current_status();
        let filtered_initial_turns = match initial_usage_status.mode {
            crate::usage_guard::UsageGuardMode::Normal => initial_turns,
            crate::usage_guard::UsageGuardMode::Locked => Vec::new(),
            crate::usage_guard::UsageGuardMode::Urgent => {
                let allowed_chat = initial_usage_status
                    .urgent_session
                    .as_ref()
                    .map(|u| u.chat_id.as_str());
                initial_turns
                    .into_iter()
                    .filter(|t| Some(t.chat_id.as_str()) == allowed_chat)
                    .collect()
            }
        };

        let initial_sync_payload = match subscriber_id {
            Some(ref sub_id) => json!({
                "turns": filtered_initial_turns,
                "subscriber_id": sub_id,
            }),
            None => json!({
                "turns": filtered_initial_turns,
            }),
        };
        if let Some(sync_event) = build_sse_event("active_turns_sync", &initial_sync_payload) {
            yield Ok(sync_event);
        }

        let initial_update_status = state.system_update_status();
        if let Some(update_event) =
            build_sse_event("system_update_changed", &json!({ "status": initial_update_status }))
        {
            yield Ok(update_event);
        }

        if let Some(usage_event) = build_sse_event(
            "usage_guard_updated",
            &json!({ "status": initial_usage_status }),
        ) {
            yield Ok(usage_event);
        }

        let mut coalescer = DeltaCoalescer::default();
        let mut flush_deadline: Option<tokio::time::Instant> = None;

        loop {
            let recv_result = if let Some(deadline) = flush_deadline {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            for sse_event in coalescer.flush_sse_events() {
                                yield Ok(sse_event);
                            }
                            break;
                        }
                        continue;
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        flush_deadline = None;
                        for sse_event in coalescer.flush_sse_events() {
                            yield Ok(sse_event);
                        }
                        continue;
                    }
                    res = rx.recv() => res,
                }
            } else {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            for sse_event in coalescer.flush_sse_events() {
                                yield Ok(sse_event);
                            }
                            break;
                        }
                        continue;
                    }
                    res = rx.recv() => res,
                }
            };

            match recv_result {
                Ok(global_event) => {
                    let Some(guard_filtered) =
                        filter_event_for_usage_guard(&state.usage_guard, global_event)
                    else {
                        continue;
                    };
                    let filtered = match watched_set {
                        Some(ref watch_arc) => {
                            let Some(ev) = filter_selective_event(guard_filtered, watch_arc) else {
                                continue;
                            };
                            ev
                        }
                        None => guard_filtered,
                    };

                    match coalescer.ingest(filtered) {
                        IngestAction::Buffered { pre_flush } => {
                            if !pre_flush.is_empty() {
                                for sse_event in pre_flush {
                                    yield Ok(sse_event);
                                }
                                flush_deadline =
                                    Some(tokio::time::Instant::now() + DELTA_COALESCE_WINDOW);
                            } else if flush_deadline.is_none() {
                                flush_deadline =
                                    Some(tokio::time::Instant::now() + DELTA_COALESCE_WINDOW);
                            }
                        }
                        IngestAction::PassThrough { pre_flush, event } => {
                            flush_deadline = None;
                            for sse_event in pre_flush {
                                yield Ok(sse_event);
                            }
                            if let Some(sse_event) = event {
                                yield Ok(sse_event);
                            }
                        }
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "Global SSE subscriber lagged behind broadcast");
                    flush_deadline = None;
                    for sse_event in coalescer.flush_sse_events() {
                        yield Ok(sse_event);
                    }

                    let usage_status = state.usage_guard.current_status();
                    let filter_turns = |turns: Vec<crate::models::LiveTurnSnapshot>| match usage_status.mode {
                        crate::usage_guard::UsageGuardMode::Normal => turns,
                        crate::usage_guard::UsageGuardMode::Locked => Vec::new(),
                        crate::usage_guard::UsageGuardMode::Urgent => {
                            let allowed = usage_status
                                .urgent_session
                                .as_ref()
                                .map(|u| u.chat_id.as_str());
                            turns
                                .into_iter()
                                .filter(|t| Some(t.chat_id.as_str()) == allowed)
                                .collect()
                        }
                    };

                    let resync_payload = match (&subscriber_id, &watched_set) {
                        (Some(sub_id), Some(watch_arc)) => {
                            let watched_snapshot = watch_arc
                                .read()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .clone();
                            let latest_turns =
                                filter_turns(state.snapshot_selective_live_turns(&watched_snapshot));
                            json!({
                                "turns": latest_turns,
                                "resync_required": true,
                                "subscriber_id": sub_id,
                            })
                        }
                        _ => {
                            let latest_turns = filter_turns(state.snapshot_all_live_turns());
                            json!({
                                "turns": latest_turns,
                                "resync_required": true,
                            })
                        }
                    };

                    if let Some(sync_event) =
                        build_sse_event("active_turns_sync", &resync_payload)
                    {
                        yield Ok(sync_event);
                    }
                    continue;
                }
                Err(RecvError::Closed) => {
                    for sse_event in coalescer.flush_sse_events() {
                        yield Ok(sse_event);
                    }
                    break;
                }
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[derive(Debug, Clone)]
struct CoalescedDelta {
    chat_id: String,
    run_id: String,
    is_wakeup: bool,
    event: String,
    seq: u64,
    delta: String,
}

impl CoalescedDelta {
    fn into_global_event(self) -> GlobalEvent {
        let data = json!({ "delta": self.delta });
        if self.is_wakeup {
            GlobalEvent::WakeupTurnEvent {
                chat_id: self.chat_id,
                run_id: self.run_id,
                seq: self.seq,
                event: self.event,
                data,
            }
        } else {
            GlobalEvent::TurnEvent {
                chat_id: self.chat_id,
                run_id: self.run_id,
                seq: self.seq,
                event: self.event,
                data,
            }
        }
    }
}

enum IngestAction {
    Buffered {
        pre_flush: Vec<Event>,
    },
    PassThrough {
        pre_flush: Vec<Event>,
        event: Option<Event>,
    },
}

#[derive(Default)]
struct DeltaCoalescer {
    pending: Vec<CoalescedDelta>,
}

impl DeltaCoalescer {
    fn ingest(&mut self, global_event: GlobalEvent) -> IngestAction {
        match global_event {
            GlobalEvent::TurnEvent {
                chat_id,
                run_id,
                seq,
                event,
                data,
            } if (event == "thinking" || event == "content")
                && data.get("delta").and_then(|v| v.as_str()).is_some() =>
            {
                let delta_str = data
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                self.push_delta(chat_id, run_id, false, event, seq, delta_str)
            }
            GlobalEvent::WakeupTurnEvent {
                chat_id,
                run_id,
                seq,
                event,
                data,
            } if (event == "thinking" || event == "content")
                && data.get("delta").and_then(|v| v.as_str()).is_some() =>
            {
                let delta_str = data
                    .get("delta")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                self.push_delta(chat_id, run_id, true, event, seq, delta_str)
            }
            other => {
                let pre_flush = self.flush_sse_events();
                let event = map_global_event(other);
                IngestAction::PassThrough { pre_flush, event }
            }
        }
    }

    fn push_delta(
        &mut self,
        chat_id: String,
        run_id: String,
        is_wakeup: bool,
        event: String,
        seq: u64,
        delta_str: &str,
    ) -> IngestAction {
        if let Some(existing) = self.pending.iter_mut().rfind(|d| d.chat_id == chat_id) {
            if existing.run_id == run_id
                && existing.is_wakeup == is_wakeup
                && existing.event == event
            {
                existing.delta.push_str(delta_str);
                existing.seq = seq;
                return IngestAction::Buffered {
                    pre_flush: Vec::new(),
                };
            }
            let pre_flush = self.flush_sse_events();
            self.pending.push(CoalescedDelta {
                chat_id,
                run_id,
                is_wakeup,
                event,
                seq,
                delta: delta_str.to_string(),
            });
            return IngestAction::Buffered { pre_flush };
        }

        self.pending.push(CoalescedDelta {
            chat_id,
            run_id,
            is_wakeup,
            event,
            seq,
            delta: delta_str.to_string(),
        });
        IngestAction::Buffered {
            pre_flush: Vec::new(),
        }
    }

    fn flush_sse_events(&mut self) -> Vec<Event> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        self.pending
            .drain(..)
            .filter_map(|d| map_global_event(d.into_global_event()))
            .collect()
    }
}

fn filter_event_for_usage_guard(
    usage_guard: &crate::usage_guard::UsageGuardManager,
    global_event: GlobalEvent,
) -> Option<GlobalEvent> {
    if !usage_guard.is_enabled() {
        return Some(global_event);
    }

    let status = usage_guard.current_status();
    match status.mode {
        crate::usage_guard::UsageGuardMode::Normal => Some(global_event),
        crate::usage_guard::UsageGuardMode::Locked => match global_event {
            GlobalEvent::UsageGuardUpdated { .. }
            | GlobalEvent::UrgentOwnerAlert { .. }
            | GlobalEvent::ChatFocusRequested { .. }
            | GlobalEvent::SystemUpdateChanged { .. } => Some(global_event),
            _ => None,
        },
        crate::usage_guard::UsageGuardMode::Urgent => {
            let allowed_chat = status.urgent_session.as_ref().map(|u| u.chat_id.as_str())?;
            match &global_event {
                GlobalEvent::UsageGuardUpdated { .. }
                | GlobalEvent::UrgentOwnerAlert { .. }
                | GlobalEvent::ChatFocusRequested { .. }
                | GlobalEvent::SystemUpdateChanged { .. } => Some(global_event),
                GlobalEvent::TurnEvent { chat_id, .. }
                | GlobalEvent::WakeupTurnEvent { chat_id, .. }
                | GlobalEvent::TitleUpdated { chat_id, .. }
                | GlobalEvent::AgentActivity { chat_id, .. }
                | GlobalEvent::TurnFileChangesUpdated { chat_id, .. }
                | GlobalEvent::ChatTasksUpdated { chat_id, .. }
                | GlobalEvent::ToolApprovalRequired { chat_id, .. }
                | GlobalEvent::ToolApprovalResolved { chat_id, .. }
                    if chat_id == allowed_chat =>
                {
                    Some(global_event)
                }
                GlobalEvent::ChatUpdated(summary) if summary.id == allowed_chat => {
                    Some(global_event)
                }
                _ => None,
            }
        }
    }
}

fn filter_selective_event(
    global_event: GlobalEvent,
    watched: &RwLock<HashSet<String>>,
) -> Option<GlobalEvent> {
    match global_event {
        GlobalEvent::TurnEvent {
            chat_id,
            run_id,
            seq,
            event,
            data,
        } => {
            let is_watched = watched
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&chat_id);
            if is_watched {
                return Some(GlobalEvent::TurnEvent {
                    chat_id,
                    run_id,
                    seq,
                    event,
                    data,
                });
            }
            filter_unwatched_turn_data(event, data).map(|(ev, compact_data)| {
                GlobalEvent::TurnEvent {
                    chat_id,
                    run_id,
                    seq,
                    event: ev,
                    data: compact_data,
                }
            })
        }
        GlobalEvent::WakeupTurnEvent {
            chat_id,
            run_id,
            seq,
            event,
            data,
        } => {
            let is_watched = watched
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&chat_id);
            if is_watched {
                return Some(GlobalEvent::WakeupTurnEvent {
                    chat_id,
                    run_id,
                    seq,
                    event,
                    data,
                });
            }
            filter_unwatched_turn_data(event, data).map(|(ev, compact_data)| {
                GlobalEvent::WakeupTurnEvent {
                    chat_id,
                    run_id,
                    seq,
                    event: ev,
                    data: compact_data,
                }
            })
        }
        GlobalEvent::AgentMessageSent(mut dto) => {
            if dto.content.len() > SELECTIVE_AGENT_MSG_THRESHOLD_BYTES {
                dto.content = truncate_utf8(
                    &dto.content,
                    SELECTIVE_AGENT_MSG_PREVIEW_BYTES,
                    TRUNCATE_ELLIPSIS,
                );
            }
            Some(GlobalEvent::AgentMessageSent(dto))
        }
        other => Some(other),
    }
}

fn filter_unwatched_turn_data(
    event: String,
    data: serde_json::Value,
) -> Option<(String, serde_json::Value)> {
    match event.as_str() {
        "thinking" | "content" | "tool_call_start" | "tool_call_result" | "step_reset"
        | "wakeup_block" => None,
        "done" => {
            let timings = data.get("timings");
            let stopped = data
                .get("stopped")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            Some((
                event,
                json!({
                    "message": null,
                    "unwatched": true,
                    "timings": timings,
                    "stopped": stopped,
                }),
            ))
        }
        "user_saved" | "wakeup_saved" => Some((
            event,
            json!({
                "message": null,
                "unwatched": true,
            }),
        )),
        "error" => {
            let message = data.get("message");
            let timings = data.get("timings");
            Some((
                event,
                json!({
                    "message": message,
                    "saved_message": null,
                    "unwatched": true,
                    "timings": timings,
                }),
            ))
        }
        "stage" | "context_usage" | "title_updated" | "compacted" => Some((event, data)),
        _ => Some((event, data)),
    }
}

fn build_sse_event<T: Serialize>(event_name: &str, payload: &T) -> Option<Event> {
    match serde_json::to_string(payload) {
        Ok(data) => Some(Event::default().event(event_name).data(data)),
        Err(err) => {
            tracing::error!(
                event = event_name,
                error = %err,
                "Failed to serialize global SSE payload"
            );
            None
        }
    }
}

fn map_global_event(event: GlobalEvent) -> Option<Event> {
    match event {
        GlobalEvent::ChatCreated(summary) => build_sse_event("chat_created", &summary),
        GlobalEvent::ChatUpdated(summary) => build_sse_event("chat_updated", &summary),
        GlobalEvent::ChatDeleted { id } => build_sse_event("chat_deleted", &json!({ "id": id })),
        GlobalEvent::TerminalUpdated(summary) => build_sse_event("terminal_updated", &summary),
        GlobalEvent::TerminalRemoved { id } => {
            build_sse_event("terminal_removed", &json!({ "id": id }))
        }
        GlobalEvent::ProjectsChanged => build_sse_event("projects_changed", &json!({})),
        GlobalEvent::TitleUpdated { chat_id, title } => {
            build_sse_event("title_updated", &json!({ "chat_id": chat_id, "title": title }))
        }
        GlobalEvent::SubagentUpdated(summary) => build_sse_event("subagent_updated", &summary),
        GlobalEvent::SubagentsRemoved {
            root_chat_id,
            chat_ids,
        } => build_sse_event(
            "subagents_removed",
            &json!({ "root_chat_id": root_chat_id, "chat_ids": chat_ids }),
        ),
        GlobalEvent::SubagentMessagesRewound {
            root_chat_id,
            chat_id,
            from_seq,
        } => build_sse_event(
            "subagent_messages_rewound",
            &json!({
                "root_chat_id": root_chat_id,
                "chat_id": chat_id,
                "from_seq": from_seq,
            }),
        ),
        GlobalEvent::AgentMessageSent(edge) => build_sse_event("agent_message_sent", &edge),
        GlobalEvent::ChatTasksUpdated {
            chat_id,
            tasks,
            state,
        } => build_sse_event(
            "chat_tasks_updated",
            &json!({ "chat_id": chat_id, "tasks": tasks, "state": state }),
        ),
        GlobalEvent::TurnEvent {
            chat_id,
            run_id,
            seq,
            event,
            data,
        } => build_sse_event(
            "turn_event",
            &json!({
                "chat_id": chat_id,
                "run_id": run_id,
                "seq": seq,
                "event": event,
                "data": data,
            }),
        ),
        GlobalEvent::WakeupTurnEvent {
            chat_id,
            run_id,
            seq,
            event,
            data,
        } => build_sse_event(
            "wakeup_turn_event",
            &json!({
                "chat_id": chat_id,
                "run_id": run_id,
                "seq": seq,
                "event": event,
                "data": data,
            }),
        ),
        GlobalEvent::SystemUpdateChanged { status } => {
            build_sse_event("system_update_changed", &json!({ "status": status }))
        }
        GlobalEvent::AgentActivity {
            chat_id,
            last_activity_at_ms,
            queued,
        } => build_sse_event(
            "agent_activity",
            &json!({
                "chat_id": chat_id,
                "last_activity_at_ms": last_activity_at_ms,
                "queued": queued,
            }),
        ),
        GlobalEvent::TurnFileChangesUpdated {
            chat_id,
            turn_seq,
            file_changes,
            touched_paths,
        } => build_sse_event(
            "turn_file_changes_updated",
            &json!({
                "chat_id": chat_id,
                "turn_seq": turn_seq,
                "file_changes": file_changes,
                "touched_paths": touched_paths,
            }),
        ),
        GlobalEvent::FilesChanged { paths } => {
            build_sse_event("files_changed", &json!({ "paths": paths }))
        }
        GlobalEvent::ChatWorkCompleted {
            chat_id,
            root_chat_id,
            is_side_chat,
            title,
            preview,
            is_error,
            notify,
            play_sound,
            sound_volume,
        } => build_sse_event(
            "chat_work_completed",
            &json!({
                "chat_id": chat_id,
                "root_chat_id": root_chat_id,
                "is_side_chat": is_side_chat,
                "title": title,
                "preview": preview,
                "is_error": is_error,
                "notify": notify,
                "play_sound": play_sound,
                "sound_volume": sound_volume,
            }),
        ),
        GlobalEvent::ChatFocusRequested {
            chat_id,
            root_chat_id,
            is_side_chat,
            urgent_alert_id,
        } => build_sse_event(
            "chat_focus_requested",
            &json!({
                "chat_id": chat_id,
                "root_chat_id": root_chat_id,
                "is_side_chat": is_side_chat,
                "urgent_alert_id": urgent_alert_id,
            }),
        ),
        GlobalEvent::UsageGuardUpdated { status } => build_sse_event(
            "usage_guard_updated",
            &json!({
                "status": status,
            }),
        ),
        GlobalEvent::UrgentOwnerAlert {
            alert_id,
            chat_id,
            root_chat_id,
            is_side_chat,
            chat_title,
            reason,
            duration_secs,
            sound_volume,
            created_at,
        } => build_sse_event(
            "urgent_owner_alert",
            &json!({
                "alert_id": alert_id,
                "chat_id": chat_id,
                "root_chat_id": root_chat_id,
                "is_side_chat": is_side_chat,
                "chat_title": chat_title,
                "reason": reason,
                "duration_secs": duration_secs,
                "sound_volume": sound_volume,
                "created_at": created_at,
            }),
        ),
        GlobalEvent::ToolApprovalRequired {
            chat_id: _,
            approval,
        } => build_sse_event("tool_approval_required", &approval),
        GlobalEvent::ToolApprovalResolved {
            chat_id,
            tool_call_id,
            decision,
        } => build_sse_event(
            "tool_approval_resolved",
            &json!({
                "chat_id": chat_id,
                "tool_call_id": tool_call_id,
                "decision": decision,
            }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        AccessMode, AgentMessageDto, ChatSummary, PendingApprovalInfo, ReasoningLevel,
    };

    #[test]
    fn maps_global_events_without_error() {
        let sample_chat = ChatSummary {
            id: "chat-1".to_string(),
            title: "Demo".to_string(),
            project_id: None,
            provider_id: None,
            model: "model-1".to_string(),
            reasoning: ReasoningLevel::Off,
            access_mode: AccessMode::default(),
            status: "idle".to_string(),
            root_chat_id: None,
            parent_chat_id: None,
            agent_name: None,
            agent_role: String::new(),
            read_only: false,
            can_spawn: true,
            can_create_chat: true,
            include_rules: true,
            rule_profile: None,
            rule_overrides: None,
            allowed_tools: None,
            denied_tools: None,
            enabled_mcp_servers: Vec::new(),
            spawned_on_root_seq: None,
            spawned_on_tool_call_id: None,
            is_side_chat: false,
            auto_delete_on_finish: false,
            no_tools: false,
            context_tokens: 0,
            pinned_at: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        assert!(map_global_event(GlobalEvent::ChatCreated(sample_chat.clone())).is_some());
        assert!(map_global_event(GlobalEvent::ChatUpdated(sample_chat)).is_some());
        assert!(map_global_event(GlobalEvent::ChatDeleted {
            id: "chat-1".to_string(),
        })
        .is_some());
        assert!(map_global_event(GlobalEvent::ProjectsChanged).is_some());
        assert!(map_global_event(GlobalEvent::TerminalRemoved {
            id: "term-123".to_string(),
        })
        .is_some());
        assert!(map_global_event(GlobalEvent::TitleUpdated {
            chat_id: "chat-1".to_string(),
            title: "Demo".to_string(),
        })
        .is_some());
        assert!(map_global_event(GlobalEvent::TurnEvent {
            chat_id: "chat-1".to_string(),
            run_id: "run-1".to_string(),
            seq: 2,
            event: "content".to_string(),
            data: json!({ "delta": "hi" }),
        })
        .is_some());
        assert!(map_global_event(GlobalEvent::WakeupTurnEvent {
            chat_id: "chat-1".to_string(),
            run_id: "run-1".to_string(),
            seq: 1,
            event: "done".to_string(),
            data: json!({ "stopped": false }),
        })
        .is_some());
        let sample_approval = PendingApprovalInfo {
            chat_id: "chat-1".to_string(),
            tool_call_id: "call-1".to_string(),
            tool_name: "Powershell".to_string(),
            action: "run".to_string(),
            command: "echo hi".to_string(),
            cwd: None,
            terminal_id: None,
            input: None,
            detached: false,
            wake_on_exit: false,
        };
        assert!(map_global_event(GlobalEvent::ToolApprovalRequired {
            chat_id: "chat-1".to_string(),
            approval: sample_approval,
        })
        .is_some());
        assert!(map_global_event(GlobalEvent::ToolApprovalResolved {
            chat_id: "chat-1".to_string(),
            tool_call_id: "call-1".to_string(),
            decision: "approved".to_string(),
        })
        .is_some());
    }

    #[test]
    fn delta_coalescer_merges_adjacent_deltas_and_flushes_strictly_in_order() {
        let mut coalescer = DeltaCoalescer::default();

        assert!(matches!(
            coalescer.ingest(GlobalEvent::TurnEvent {
                chat_id: "c1".to_string(),
                run_id: "r1".to_string(),
                seq: 1,
                event: "thinking".to_string(),
                data: json!({ "delta": "hel" }),
            }),
            IngestAction::Buffered { ref pre_flush } if pre_flush.is_empty()
        ));
        assert!(matches!(
            coalescer.ingest(GlobalEvent::TurnEvent {
                chat_id: "c1".to_string(),
                run_id: "r1".to_string(),
                seq: 2,
                event: "thinking".to_string(),
                data: json!({ "delta": "lo" }),
            }),
            IngestAction::Buffered { ref pre_flush } if pre_flush.is_empty()
        ));

        assert_eq!(coalescer.pending.len(), 1);
        assert_eq!(coalescer.pending[0].delta, "hello");
        assert_eq!(coalescer.pending[0].seq, 2);

        // Switching from thinking -> content on the same chat flushes thinking first.
        match coalescer.ingest(GlobalEvent::TurnEvent {
            chat_id: "c1".to_string(),
            run_id: "r1".to_string(),
            seq: 3,
            event: "content".to_string(),
            data: json!({ "delta": "out" }),
        }) {
            IngestAction::Buffered { pre_flush } => assert_eq!(pre_flush.len(), 1),
            IngestAction::PassThrough { .. } => panic!("expected Buffered"),
        }

        // Non-delta event flushes buffered content before emitting tool_call_start.
        match coalescer.ingest(GlobalEvent::TurnEvent {
            chat_id: "c1".to_string(),
            run_id: "r1".to_string(),
            seq: 4,
            event: "tool_call_start".to_string(),
            data: json!({ "id": "call_1" }),
        }) {
            IngestAction::PassThrough { pre_flush, event } => {
                assert_eq!(pre_flush.len(), 1);
                assert!(event.is_some());
                assert!(coalescer.pending.is_empty());
            }
            IngestAction::Buffered { .. } => panic!("expected PassThrough"),
        }
    }

    #[test]
    fn selective_filter_strips_unwatched_heavy_payloads_and_truncates_utf8_agent_messages() {
        let watched = RwLock::new(HashSet::from(["watched-chat".to_string()]));

        // Watched chat content delta passes intact.
        let watched_ev = filter_selective_event(
            GlobalEvent::TurnEvent {
                chat_id: "watched-chat".to_string(),
                run_id: "r1".to_string(),
                seq: 1,
                event: "content".to_string(),
                data: json!({ "delta": "hello" }),
            },
            &watched,
        );
        assert!(watched_ev.is_some());

        // Unwatched heavy events are dropped.
        for heavy in [
            "thinking",
            "content",
            "tool_call_start",
            "tool_call_result",
            "step_reset",
            "wakeup_block",
        ] {
            let dropped = filter_selective_event(
                GlobalEvent::TurnEvent {
                    chat_id: "other-chat".to_string(),
                    run_id: "r2".to_string(),
                    seq: 2,
                    event: heavy.to_string(),
                    data: json!({ "delta": "secret" }),
                },
                &watched,
            );
            assert!(dropped.is_none(), "expected {heavy} to be dropped");
        }

        // Unwatched done strips full message and marks unwatched: true.
        let done_ev = filter_selective_event(
            GlobalEvent::TurnEvent {
                chat_id: "other-chat".to_string(),
                run_id: "r2".to_string(),
                seq: 9,
                event: "done".to_string(),
                data: json!({
                    "message": { "id": "m1", "content": "huge" },
                    "timings": { "total_ms": 500 },
                    "stopped": true
                }),
            },
            &watched,
        )
        .expect("done should pass with stripped message");
        if let GlobalEvent::TurnEvent { data, .. } = done_ev {
            assert!(data["message"].is_null());
            assert_eq!(data["unwatched"], true);
            assert_eq!(data["timings"]["total_ms"], 500);
            assert_eq!(data["stopped"], true);
        } else {
            panic!("unexpected variant");
        }

        // Unwatched error strips heavy saved_message and marks unwatched: true.
        let err_ev = filter_selective_event(
            GlobalEvent::TurnEvent {
                chat_id: "other-chat".to_string(),
                run_id: "r2".to_string(),
                seq: 10,
                event: "error".to_string(),
                data: json!({
                    "message": "Upstream error",
                    "saved_message": { "id": "m2", "content": "huge partial" },
                    "timings": { "total_ms": 250 }
                }),
            },
            &watched,
        )
        .expect("error should pass with stripped saved_message");
        if let GlobalEvent::TurnEvent { data, .. } = err_ev {
            assert_eq!(data["message"], "Upstream error");
            assert!(data["saved_message"].is_null());
            assert_eq!(data["unwatched"], true);
            assert_eq!(data["timings"]["total_ms"], 250);
        } else {
            panic!("unexpected variant");
        }

        // AgentMessageSent > 200 bytes truncates cleanly on multi-byte Cyrillic boundary.
        let cyrillic = "Привет мир! ".repeat(30);
        let msg_ev = filter_selective_event(
            GlobalEvent::AgentMessageSent(AgentMessageDto {
                id: "am-1".to_string(),
                root_chat_id: "root-1".to_string(),
                sender_chat_id: "s1".to_string(),
                sender_name: "@worker".to_string(),
                recipient_chat_id: "root-1".to_string(),
                recipient_name: "main".to_string(),
                content: cyrillic,
                origin_root_seq: None,
                created_at: "2026-01-01T00:00:00Z".to_string(),
            }),
            &watched,
        )
        .expect("agent message should pass");
        if let GlobalEvent::AgentMessageSent(dto) = msg_ev {
            assert!(dto.content.ends_with('…'));
            assert!(dto.content.len() <= SELECTIVE_AGENT_MSG_PREVIEW_BYTES + TRUNCATE_ELLIPSIS.len());
        } else {
            panic!("unexpected variant");
        }

        // ToolApprovalRequired / ToolApprovalResolved pass through unfiltered even for unwatched chats.
        let approval_req = filter_selective_event(
            GlobalEvent::ToolApprovalRequired {
                chat_id: "other-chat".to_string(),
                approval: PendingApprovalInfo {
                    chat_id: "other-chat".to_string(),
                    tool_call_id: "call-9".to_string(),
                    tool_name: "Powershell".to_string(),
                    action: "run".to_string(),
                    command: "dir".to_string(),
                    cwd: None,
                    terminal_id: None,
                    input: None,
                    detached: false,
                    wake_on_exit: false,
                },
            },
            &watched,
        );
        assert!(matches!(
            approval_req,
            Some(GlobalEvent::ToolApprovalRequired { .. })
        ));
        let approval_res = filter_selective_event(
            GlobalEvent::ToolApprovalResolved {
                chat_id: "other-chat".to_string(),
                tool_call_id: "call-9".to_string(),
                decision: "rejected".to_string(),
            },
            &watched,
        );
        assert!(matches!(
            approval_res,
            Some(GlobalEvent::ToolApprovalResolved { .. })
        ));
    }

    #[tokio::test]
    async fn stream_events_closes_cleanly_on_shutdown_signal() {
        use axum::response::IntoResponse;
        use futures::StreamExt;
        use sqlx::sqlite::SqlitePoolOptions;

        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("sqlite memory pool");
        let tmp = std::env::temp_dir().join(format!("h2k-events-{}", uuid::Uuid::new_v4()));
        let state = AppState::new(
            pool,
            tmp.join("snaps"),
            tmp.join("att"),
            tmp.join("cfg"),
        );

        let resp = stream_events(
            State(state.clone()),
            Query(EventsQuery {
                selective: Some(1),
                watch: Some("chat-1".to_string()),
            }),
        )
        .await
        .into_response();

        let mut body_stream = resp.into_body().into_data_stream();

        let first = tokio::time::timeout(Duration::from_secs(2), body_stream.next())
            .await
            .expect("initial SSE frame should arrive promptly")
            .expect("SSE stream should yield initial sync")
            .expect("initial SSE chunk should be valid");
        let first_text = String::from_utf8_lossy(&first);
        assert!(first_text.contains("active_turns_sync"));
        assert!(first_text.contains("subscriber_id"));

        let second = tokio::time::timeout(Duration::from_secs(2), body_stream.next())
            .await
            .expect("initial system_update_changed frame should arrive promptly")
            .expect("SSE stream should yield initial update status")
            .expect("second SSE chunk should be valid");
        let second_text = String::from_utf8_lossy(&second);
        assert!(second_text.contains("system_update_changed"));

        let third = tokio::time::timeout(Duration::from_secs(2), body_stream.next())
            .await
            .expect("initial usage_guard_updated frame should arrive promptly")
            .expect("SSE stream should yield initial usage guard status")
            .expect("third SSE chunk should be valid");
        let third_text = String::from_utf8_lossy(&third);
        assert!(third_text.contains("usage_guard_updated"));

        assert_eq!(
            state
                .event_subscribers
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .len(),
            1
        );

        state.signal_shutdown();

        let next = tokio::time::timeout(Duration::from_secs(2), body_stream.next())
            .await
            .expect("SSE stream should terminate promptly after shutdown signal");
        assert!(
            next.is_none(),
            "expected clean EOF after shutdown signal, got {next:?}"
        );

        drop(body_stream);
        assert!(state
            .event_subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_empty());
    }
}
