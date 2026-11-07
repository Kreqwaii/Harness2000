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
use crate::llm::client::{ChatMessage, ToolCallRequest};
use crate::llm::streaming::{stream_completion, StreamEvent};
use crate::plugins::HookEvent;
use crate::tools::{ToolContext, ToolMode, ToolRegistry};

use super::agents::AgentState;

/// Guard against runaway tool loops: max LLM round-trips per user message.
const MAX_TOOL_ITERATIONS: usize = 40;

#[derive(Deserialize)]
pub struct SendMessage {
    pub content: String,
}

/// POST /api/agents/:id/send — send a user message, stream the LLM reply via SSE.
/// SSE events: `thinking` (token chunks), `content` (token chunks), `tool_call`,
/// `tool_result`, `done`, `error`.
/// Events are forwarded to the client incrementally, as they arrive from upstream.
pub async fn send_message(
    Path(agent_id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<SendMessage>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let signal = state.orchestrator.begin_generation(&agent_id).await;
    let stream = run_completion(state, agent_id, data.content, signal).await;
    Sse::new(stream).keep_alive(KeepAlive::default())
}

struct ActiveTurnState {
    agent_id: String,
    content_buf: String,
    thinking_buf: String,
    chrono_blocks: Vec<serde_json::Value>,
    saved: bool,
}

/// Releases the stop slot when the generation stream ends (including client
/// disconnect mid-stream); resets the status to idle if a stop was requested.
/// Ensures accumulated content and tool calls are persisted even on early drop.
struct GenerationGuard {
    orchestrator: crate::orchestrator::Orchestrator,
    repo: crate::db::Repository,
    agent_id: String,
    turn: std::sync::Arc<tokio::sync::Mutex<ActiveTurnState>>,
}
impl Drop for GenerationGuard {
    fn drop(&mut self) {
        let orch = self.orchestrator.clone();
        let repo = self.repo.clone();
        let id = self.agent_id.clone();
        let turn = self.turn.clone();
        tokio::spawn(async move {
            let stopped = orch.is_stop_requested(&id).await;
            orch.end_generation(&id).await;
            if stopped {
                orch.set_status(&id, "idle").await.ok();
            }
            let mut guard = turn.lock().await;
            if !guard.saved
                && (!guard.content_buf.is_empty()
                    || !guard.thinking_buf.is_empty()
                    || !guard.chrono_blocks.is_empty())
            {
                guard.saved = true;
                let thinking_opt = if guard.thinking_buf.is_empty() {
                    None
                } else {
                    Some(guard.thinking_buf.clone())
                };
                let tool_calls_json = if guard.chrono_blocks.is_empty() {
                    None
                } else {
                    serde_json::to_string(&guard.chrono_blocks).ok()
                };
                let assistant_msg = CreateMessage {
                    agent_id: guard.agent_id.clone(),
                    role: "assistant".into(),
                    content: guard.content_buf.clone(),
                    thinking: thinking_opt,
                    tool_calls: tool_calls_json,
                };
                if let Ok(saved) = repo.create_message(assistant_msg).await {
                    orch.publish_event(HarnessEvent::MessageSaved {
                        agent_id: guard.agent_id.clone(),
                        role: saved.role,
                        message_id: saved.id,
                    });
                }
            }
        });
    }
}

async fn run_completion(
    state: AgentState,
    agent_id: String,
    user_content: String,
    signal: std::sync::Arc<crate::orchestrator::StopSignal>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    async_stream::stream! {
        let turn = std::sync::Arc::new(tokio::sync::Mutex::new(ActiveTurnState {
            agent_id: agent_id.clone(),
            content_buf: String::new(),
            thinking_buf: String::new(),
            chrono_blocks: Vec::new(),
            saved: false,
        }));
        let _guard = GenerationGuard {
            orchestrator: state.orchestrator.clone(),
            repo: state.repo.clone(),
            agent_id: agent_id.clone(),
            turn: turn.clone(),
        };
        let first_user_message = user_content.clone();
        let fail = |msg: String| -> Result<Event, Infallible> {
            Ok(Event::default().event("error").data(msg))
        };

        // Resolve agent config + build context.
        let active = match state.orchestrator.resolve(&agent_id).await {
            Ok(a) => a,
            Err(e) => {
                yield fail(e.to_string());
                return;
            }
        };

        let mut messages = match state.orchestrator.build_context(&agent_id, &user_content).await {
            Ok(m) => m,
            Err(e) => {
                yield fail(e.to_string());
                return;
            }
        };

        // Persist user message.
        let user_msg = CreateMessage {
            agent_id: agent_id.clone(),
            role: "user".into(),
            content: user_content,
            thinking: None,
            tool_calls: None,
        };
        let user_saved = state.repo.create_message(user_msg).await;

        match user_saved {
            Ok(saved) => state.orchestrator.publish_event(HarnessEvent::MessageSaved {
                agent_id: agent_id.clone(),
                role: saved.role,
                message_id: saved.id,
            }),
            Err(e) => {
                yield fail(e.to_string());
                return;
            }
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

        // Tool layer: definitions depend on the agent's access mode + workspace.
        let tools = ToolRegistry::new();
        let tool_defs = tools.definitions();
        let tool_ctx = ToolContext {
            mode: ToolMode::from_str(&active.tools_mode),
            workspace_root: agent_workspace(&state, &agent_id).await,
        };

        // Tool-calling loop: LLM may respond with tool calls repeatedly; each
        // result is fed back until a text answer or the iteration guard trips.
        let stop_check = || async { state.orchestrator.is_stop_requested(&agent_id).await };
        let mut content_buf = String::new();
        let mut thinking_buf = String::new();
        let mut finished = false;
        let mut stopped = false;

        for _iteration in 0..MAX_TOOL_ITERATIONS {
            if stop_check().await {
                stopped = true;
                break;
            }
            let mut upstream = match stream_completion(
                state.orchestrator.llm(),
                &active.provider,
                &active.model,
                Some(&active.reasoning),
                messages.clone(),
                Some(tool_defs.clone()),
            )
            .await
            {
                Ok(s) => s,
                Err(e) => {
                    state.orchestrator.set_status(&agent_id, "error").await.ok();
                    yield fail(e.to_string());
                    return;
                }
            };

            let mut tool_calls: Option<Vec<ToolCallRequest>> = None;
            let mut upstream_done = false;
            let mut iter_content = String::new();

            while let Some(event) =
                tokio::select! {
                    // Instant stop: race the next upstream chunk against the stop signal.
                    _ = signal.notify.notified() => None,
                    event = futures::StreamExt::next(&mut upstream) => event,
                }
            {
                match event {
                    StreamEvent::Thinking(chunk) => {
                        thinking_buf.push_str(&chunk);
                        {
                            let mut t = turn.lock().await;
                            t.thinking_buf.push_str(&chunk);
                            if let Some(last) = t.chrono_blocks.last_mut() {
                                if last.get("type").and_then(|x| x.as_str()) == Some("thinking") {
                                    if let Some(txt) = last.get_mut("text") {
                                        let mut s = txt.as_str().unwrap_or("").to_string();
                                        s.push_str(&chunk);
                                        *txt = serde_json::Value::String(s);
                                    }
                                } else {
                                    t.chrono_blocks.push(serde_json::json!({ "type": "thinking", "text": chunk }));
                                }
                            } else {
                                t.chrono_blocks.push(serde_json::json!({ "type": "thinking", "text": chunk }));
                            }
                        }
                        yield Ok(Event::default().event("thinking").data(json_str(&chunk)));
                    }
                    StreamEvent::Content(chunk) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        iter_content.push_str(&chunk);
                        {
                            let mut t = turn.lock().await;
                            let is_new_block = match t.chrono_blocks.last() {
                                Some(last) => last.get("type").and_then(|x| x.as_str()) != Some("text"),
                                None => true,
                            };
                            if is_new_block && !t.content_buf.is_empty() && !t.content_buf.ends_with('\n') {
                                t.content_buf.push_str("\n\n");
                                content_buf.push_str("\n\n");
                            }
                            content_buf.push_str(&chunk);
                            t.content_buf.push_str(&chunk);
                            if let Some(last) = t.chrono_blocks.last_mut() {
                                if last.get("type").and_then(|x| x.as_str()) == Some("text") {
                                    if let Some(txt) = last.get_mut("text") {
                                        let mut s = txt.as_str().unwrap_or("").to_string();
                                        s.push_str(&chunk);
                                        *txt = serde_json::Value::String(s);
                                    }
                                } else {
                                    t.chrono_blocks.push(serde_json::json!({ "type": "text", "text": chunk }));
                                }
                            } else {
                                t.chrono_blocks.push(serde_json::json!({ "type": "text", "text": chunk }));
                            }
                        }
                        yield Ok(Event::default().event("content").data(json_str(&chunk)));
                    }
                    StreamEvent::ToolCalls(calls) => {
                        tool_calls = Some(calls);
                    }
                    StreamEvent::Done(_, _) => {
                        upstream_done = true;
                        break;
                    }
                    StreamEvent::Error(e) => {
                        state.orchestrator.set_status(&agent_id, "error").await.ok();
                        yield Ok(Event::default().event("error").data(e));
                        return;
                    }
                }
            }

            if stop_check().await {
                stopped = true;
                break;
            }

            let Some(calls) = tool_calls else {
                finished = true;
                break;
            };

            if !upstream_done && content_buf.is_empty() && thinking_buf.is_empty() {
                // Stream ended without Done and without any token: silent upstream failure.
                let msg = "stream ended without any content (upstream closed or [DONE] was lost)".to_string();
                tracing::error!("Chat stream for agent {} produced nothing: {}", agent_id, msg);
                state.orchestrator.set_status(&agent_id, "error").await.ok();
                yield fail(msg);
                return;
            }

            // Keep the assistant turn (with its content and tool_calls) in the context.
            messages.push(ChatMessage::assistant_tool_calls_with_content(
                &iter_content,
                calls.clone(),
            ));

            // Execute each call and feed results back.
            for call in calls {
                if stop_check().await {
                    stopped = true;
                    break;
                }
                let tool_obj = serde_json::json!({
                    "type": "tool",
                    "call_id": call.id,
                    "tool": call.name,
                    "arguments": call.arguments.to_string()
                });
                {
                    let mut t = turn.lock().await;
                    t.chrono_blocks.push(tool_obj);
                }

                state.orchestrator.publish_event(HarnessEvent::ToolCall {
                    agent_id: agent_id.clone(),
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    arguments: call.arguments.to_string(),
                });
                yield Ok(Event::default().event("tool_call").data(serde_json::json!({
                    "call_id": call.id,
                    "tool": call.name,
                    "arguments": call.arguments.to_string()
                }).to_string()));

                let result = tools.execute(&call.name, call.arguments.clone(), &tool_ctx).await;
                let summary = truncate_summary(&result.content);

                {
                    let mut t = turn.lock().await;
                    if let Some(tool_item) = t.chrono_blocks.iter_mut().rev().find(|b| {
                        b.get("call_id").and_then(|id| id.as_str()) == Some(&call.id)
                    }) {
                        if let Some(obj) = tool_item.as_object_mut() {
                            obj.insert("result".into(), serde_json::json!({
                                "is_error": result.is_error,
                                "summary": summary.clone()
                            }));
                        }
                    }
                }

                state.orchestrator.publish_event(HarnessEvent::ToolResult {
                    agent_id: agent_id.clone(),
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    is_error: result.is_error,
                    result_summary: summary.clone(),
                });
                yield Ok(Event::default().event("tool_result").data(serde_json::json!({
                    "call_id": call.id,
                    "tool": call.name,
                    "is_error": result.is_error,
                    "result_summary": summary.clone()
                }).to_string()));

                messages.push(ChatMessage::tool_result(&call.id, &result.content, result.is_error));
            }

            // Propagate the mid-tool-loop stop out of the iteration loop.
            if stopped {
                break;
            }
        }

        if stopped {
            let mut t = turn.lock().await;
            if !t.saved && (!t.content_buf.is_empty() || !t.thinking_buf.is_empty() || !t.chrono_blocks.is_empty()) {
                t.saved = true;
                let thinking_opt = if t.thinking_buf.is_empty() { None } else { Some(t.thinking_buf.clone()) };
                let tool_calls_json = if t.chrono_blocks.is_empty() {
                    None
                } else {
                    serde_json::to_string(&t.chrono_blocks).ok()
                };
                let assistant_msg = CreateMessage {
                    agent_id: agent_id.clone(),
                    role: "assistant".into(),
                    content: t.content_buf.clone(),
                    thinking: thinking_opt,
                    tool_calls: tool_calls_json,
                };
                if let Ok(saved) = state.repo.create_message(assistant_msg).await {
                    state.orchestrator.publish_event(HarnessEvent::MessageSaved {
                        agent_id: agent_id.clone(),
                        role: saved.role,
                        message_id: saved.id,
                    });
                }
            }
            state.orchestrator.set_status(&agent_id, "idle").await.ok();
            yield Ok(Event::default().event("stopped").data("ok"));
            return;
        }

        if !finished {
            let msg = format!("tool loop hit the {} iteration limit", MAX_TOOL_ITERATIONS);
            state.orchestrator.set_status(&agent_id, "error").await.ok();
            yield fail(msg);
            return;
        }

        // Persist assistant reply.
        let mut t = turn.lock().await;
        if t.content_buf.is_empty() && t.thinking_buf.is_empty() && t.chrono_blocks.is_empty() {
            let msg = "model returned an empty reply".to_string();
            tracing::error!("Chat stream for agent {} produced nothing: {}", agent_id, msg);
            state.orchestrator.set_status(&agent_id, "error").await.ok();
            yield fail(msg);
            return;
        }
        t.saved = true;
        let thinking_opt = if t.thinking_buf.is_empty() { None } else { Some(t.thinking_buf.clone()) };
        let tool_calls_json = if t.chrono_blocks.is_empty() {
            None
        } else {
            serde_json::to_string(&t.chrono_blocks).ok()
        };
        let assistant_msg = CreateMessage {
            agent_id: agent_id.clone(),
            role: "assistant".into(),
            content: t.content_buf.clone(),
            thinking: thinking_opt,
            tool_calls: tool_calls_json,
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
            yield Ok(Event::default().event("done").data("ok"));
        } else {
            yield fail("Failed to persist reply".to_string());
        }
    }
}

/// Workspace root for the agent's bound project (None = unbound).
async fn agent_workspace(state: &AgentState, agent_id: &str) -> Option<std::path::PathBuf> {
    let agent = state.repo.get_agent(agent_id).await.ok().flatten()?;
    let project = state.repo.get_project(agent.project_id.as_deref()?).await.ok().flatten()?;
    let path = project.memory_path?;
    if path.trim().is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(path))
    }
}

/// Short preview of a tool result for the UI event stream.
fn truncate_summary(content: &str) -> String {
    const MAX_CHARS: usize = 500;
    if content.chars().count() <= MAX_CHARS {
        content.to_string()
    } else {
        let head: String = content.chars().take(MAX_CHARS).collect();
        format!("{}…", head)
    }
}

/// SSE data lines cannot contain raw newlines; encode chunks as JSON strings.
fn json_str(chunk: &str) -> String {
    serde_json::to_string(chunk).unwrap_or_default()
}
