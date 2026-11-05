use axum::{
    extract::{Path, State},
    response::sse::{Event, KeepAlive, Sse},
    Json,
};
use futures::Stream;
use serde::Deserialize;
use std::convert::Infallible;

use crate::db::CreateMessage;
use crate::events::HarnessEvent;
use crate::llm::streaming::{stream_completion, StreamEvent};
use crate::plugins::HookEvent;

use super::agents::AgentState;

#[derive(Deserialize)]
pub struct SendMessage {
    pub content: String,
}

/// POST /api/agents/:id/send — send a user message, stream the LLM reply via SSE.
/// SSE events: `thinking` (token chunks), `content` (token chunks), `done`, `error`.
pub async fn send_message(
    Path(agent_id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<SendMessage>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let events = run_completion(state, agent_id, data.content).await;
    Sse::new(futures::stream::iter(events)).keep_alive(KeepAlive::default())
}

type EventStream = Vec<Result<Event, Infallible>>;

async fn run_completion(
    state: AgentState,
    agent_id: String,
    user_content: String,
) -> EventStream {
    let first_user_message = user_content.clone();
    let fail = |msg: String| -> EventStream {
        vec![Ok(Event::default().event("error").data(msg))]
    };

    // Resolve agent config + build context.
    let active = match state.orchestrator.resolve(&agent_id).await {
        Ok(a) => a,
        Err(e) => return fail(e.to_string()),
    };

    let messages = match state.orchestrator.build_context(&agent_id, &user_content).await {
        Ok(m) => m,
        Err(e) => return fail(e.to_string()),
    };

    // Persist user message.
    let user_msg = CreateMessage {
        agent_id: agent_id.clone(),
        role: "user".into(),
        content: user_content,
        thinking: None,
    };
    let user_saved = state.repo.create_message(user_msg).await;

    match user_saved {
        Ok(saved) => state.orchestrator.publish_event(HarnessEvent::MessageSaved {
            agent_id: agent_id.clone(),
            role: saved.role,
            message_id: saved.id,
        }),
        Err(e) => return fail(e.to_string()),
    }

    state.orchestrator.set_status(&agent_id, "thinking").await.ok();

    // Auto-name new chats BEFORE the main reply: unnamed agents (empty name = "needs
    // auto-title") get an LLM-generated title first, so the panel is named before
    // tokens arrive.
    if let Some(agent) = state.repo.get_agent(&agent_id).await.ok().flatten() {
        if agent.name.trim().is_empty() {
            let title = state
                .orchestrator
                .generate_chat_title(&agent_id, &first_user_message)
                .await
                .unwrap_or_else(|_| "New chat".to_string());
            state.orchestrator.rename_agent(&agent_id, &title).await.ok();
        }
    }

    state
        .orchestrator
        .dispatch_plugin_event(HookEvent::BeforeLlmRequest {
            agent_id: agent_id.clone(),
            model: active.model.clone(),
        })
        .await;

    // Kick off the upstream stream.
    let mut upstream = match stream_completion(
        state.orchestrator.llm(),
        &active.provider,
        &active.model,
        messages,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            state.orchestrator.set_status(&agent_id, "error").await.ok();
            return fail(e.to_string());
        }
    };

    // Consume upstream, forwarding tokens and assembling the full reply.
    let mut content_buf = String::new();
    let mut thinking_buf = String::new();
    let mut events: EventStream = Vec::new();

    while let Some(event) = futures::StreamExt::next(&mut upstream).await {
        match event {
            StreamEvent::Thinking(chunk) => {
                thinking_buf.push_str(&chunk);
                events.push(Ok(Event::default().event("thinking").data(json_str(&chunk))));
            }
            StreamEvent::Content(chunk) => {
                if chunk.is_empty() {
                    continue;
                }
                content_buf.push_str(&chunk);
                events.push(Ok(Event::default().event("content").data(json_str(&chunk))));
            }
            StreamEvent::Done(_, _) => break,
            StreamEvent::Error(e) => {
                state.orchestrator.set_status(&agent_id, "error").await.ok();
                events.push(Ok(Event::default().event("error").data(e)));
                return events;
            }
        }
    }

    // Persist assistant reply.
    let thinking_opt = if thinking_buf.is_empty() { None } else { Some(thinking_buf.clone()) };
    let assistant_msg = CreateMessage {
        agent_id: agent_id.clone(),
        role: "assistant".into(),
        content: content_buf.clone(),
        thinking: thinking_opt,
    };
    let persist_ok = state.repo.create_message(assistant_msg).await;

    let persist_ok = match persist_ok {
        Ok(saved) => {
            state.orchestrator.publish_event(HarnessEvent::MessageSaved {
                agent_id: agent_id.clone(),
                role: saved.role,
                message_id: saved.id,
            });
            true
        }
        Err(e) => {
            tracing::error!("Failed to persist reply: {}", e);
            false
        }
    };

    state.orchestrator.set_status(&agent_id, "idle").await.ok();

    state
        .orchestrator
        .dispatch_plugin_event(HookEvent::AfterLlmResponse {
            agent_id: agent_id.clone(),
            content: content_buf.clone(),
            thinking: if thinking_buf.is_empty() { None } else { Some(thinking_buf.clone()) },
        })
        .await;

    if persist_ok {
        events.push(Ok(Event::default().event("done").data("ok")));
    } else {
        events.push(Ok(Event::default().event("error").data("Failed to persist reply")));
    }

    events
}

/// SSE data lines cannot contain raw newlines; encode chunks as JSON strings.
fn json_str(chunk: &str) -> String {
    serde_json::to_string(chunk).unwrap_or_default()
}
