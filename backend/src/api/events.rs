use std::convert::Infallible;

use axum::{
    extract::State,
    response::sse::{Event, KeepAlive, Sse},
};
use futures::Stream;
use serde::Serialize;
use serde_json::json;
use tokio::sync::broadcast::error::RecvError;

use crate::{models::GlobalEvent, state::AppState};

/// Streams global backend events (terminal updates, project changes, live turn events) over SSE.
pub async fn stream_events(
    State(state): State<AppState>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (mut rx, initial_turns) = state.subscribe_with_active_turns();

    let stream = async_stream::stream! {
        if let Some(sync_event) =
            build_sse_event("active_turns_sync", &json!({ "turns": initial_turns }))
        {
            yield Ok(sync_event);
        }

        loop {
            match rx.recv().await {
                Ok(global_event) => {
                    if let Some(sse_event) = map_global_event(global_event) {
                        yield Ok(sse_event);
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "Global SSE subscriber lagged behind broadcast");
                    let latest_turns = state.snapshot_all_live_turns();
                    if let Some(sync_event) =
                        build_sse_event("active_turns_sync", &json!({ "turns": latest_turns }))
                    {
                        yield Ok(sync_event);
                    }
                    continue;
                }
                Err(RecvError::Closed) => {
                    break;
                }
            }
        }
    };

    Sse::new(stream).keep_alive(KeepAlive::default())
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
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_global_events_without_error() {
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
    }
}
