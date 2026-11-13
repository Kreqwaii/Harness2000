use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures::Stream;
use serde::Deserialize;
use std::convert::Infallible;

use crate::db::{CreateMessage, Message};
use crate::events::HarnessEvent;
use crate::llm::client::{ChatMessage, ToolCallRequest};
use crate::llm::streaming::{stream_completion, StreamEvent};
use crate::plugins::HookEvent;
use crate::tools::{ToolContext, ToolMode, ToolRegistry};

use super::agents::AgentState;

/// Guard against runaway tool loops: max LLM round-trips per user message.
const MAX_TOOL_ITERATIONS: usize = 40;
/// Preview length of a tool result kept in the UI event stream.
const TOOL_SUMMARY_MAX_CHARS: usize = 500;

#[derive(Deserialize)]
pub struct SendMessage {
    pub content: String,
}

/// One chronological block of an assistant reply: a reasoning segment between
/// tool rounds, a tool call, or the answer text of one LLM round.
struct TurnBlock {
    kind: BlockKind,
    text: String,
}

enum BlockKind {
    Thinking,
    Text,
    Tool { call_id: String, tool: String, arguments: String, result: Option<ToolBlockResult> },
}

#[derive(Clone)]
struct ToolBlockResult {
    is_error: bool,
    /// Full output fed back to the model; replaying a shortened copy made it re-run the call.
    summary: String,
}

impl TurnBlock {
    fn thinking(text: String) -> Self {
        Self { kind: BlockKind::Thinking, text }
    }

    fn text(text: String) -> Self {
        Self { kind: BlockKind::Text, text }
    }

    /// Appends a streamed chunk to the trailing block when it has the same kind.
    fn push_chunk(blocks: &mut Vec<TurnBlock>, kind: BlockKindMatch, chunk: &str) {
        let matches = blocks.last().is_some_and(|b| b.kind.matches(kind));
        if matches {
            if let Some(last) = blocks.last_mut() {
                last.text.push_str(chunk);
            }
            return;
        }
        let block = match kind {
            BlockKindMatch::Thinking => TurnBlock::thinking(chunk.to_string()),
            BlockKindMatch::Text => TurnBlock::text(chunk.to_string()),
        };
        blocks.push(block);
    }

}

#[derive(Clone, Copy)]
enum BlockKindMatch {
    Thinking,
    Text,
}

impl BlockKind {
    fn matches(&self, kind: BlockKindMatch) -> bool {
        matches!(
            (self, kind),
            (BlockKind::Thinking, BlockKindMatch::Thinking) | (BlockKind::Text, BlockKindMatch::Text)
        )
    }
}

/// POST /api/agents/:id/send — send a user message, stream the LLM reply via SSE.
/// SSE events: `thinking` (token chunks), `content` (token chunks), `tool_call`,
/// `tool_result`, `done`, `error`.
/// Events are forwarded to the client incrementally, as they arrive from upstream.
pub async fn send_message(
    Path(agent_id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<SendMessage>,
) -> Response {
    let Some(signal) = state.orchestrator.try_begin_generation(&agent_id).await else {
        return (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "This chat is already generating a reply; stop it first"
            })),
        )
            .into_response();
    };
    let stream = run_completion(state, agent_id, data.content, signal).await;
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

struct ActiveTurnState {
    agent_id: String,
    blocks: Vec<TurnBlock>,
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
        // Free the generation slot before the async cleanup: an awaited release kept
        // the chat looking busy, so the next turn was refused as "already generating".
        let stopped = orch.is_stop_requested(&id);
        orch.end_generation(&id);
        tokio::spawn(async move {
            if stopped {
                orch.set_status(&id, "idle").await.ok();
            }
            let mut guard = turn.lock().await;
            if !guard.saved && !guard.blocks.is_empty() {
                persist_turn(&repo, &orch, &guard.agent_id, &guard.blocks).await;
                guard.saved = true;
            }
        });
    }
}

/// Saves the assistant turn with its blocks in chronological order.
async fn persist_turn(
    repo: &crate::db::Repository,
    orchestrator: &crate::orchestrator::Orchestrator,
    agent_id: &str,
    blocks: &[TurnBlock],
) -> Option<Message> {
    let message = build_message(agent_id, blocks);
    let saved = match repo.create_message(message).await {
        Ok(saved) => saved,
        Err(e) => {
            tracing::error!("Failed to persist reply for agent {}: {}", agent_id, e);
            return None;
        }
    };
    orchestrator.publish_event(HarnessEvent::MessageSaved {
        agent_id: agent_id.to_string(),
        role: saved.role.clone(),
        message_id: saved.id.clone(),
    });
    Some(saved)
}

/// Flattens chronological blocks into the stored message: plain text goes to
/// `content`, the full ordered block list to `tool_calls`.
fn build_message(agent_id: &str, blocks: &[TurnBlock]) -> CreateMessage {
    let thinking = blocks
        .iter()
        .filter(|b| matches!(b.kind, BlockKind::Thinking))
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let content = stored_reply_blocks(blocks);
    let blocks_json: Vec<serde_json::Value> = blocks.iter().map(block_to_json).collect();

    CreateMessage {
        agent_id: agent_id.to_string(),
        role: "assistant".into(),
        content,
        thinking: if thinking.is_empty() { None } else { Some(thinking) },
        tool_calls: if blocks_json.is_empty() {
            None
        } else {
            serde_json::to_string(&blocks_json).ok()
        },
    }
}

/// The reply the user sees: the prose of each LLM round that ended without a
/// tool call. A round that only promised a tool call contributes nothing;
/// rounds are separated, otherwise the text reads as `посмотрю.Привет!`.
fn stored_reply_blocks(blocks: &[TurnBlock]) -> String {
    let mut rounds: Vec<String> = Vec::new();
    let mut current = String::new();
    for block in blocks {
        match &block.kind {
            BlockKind::Text => current.push_str(&block.text),
            BlockKind::Tool { .. } => current.clear(),
            BlockKind::Thinking => {}
        }
    }
    if !current.trim().is_empty() {
        rounds.push(current.trim().to_string());
    }
    rounds.join("\n\n")
}

#[cfg(test)]
pub(crate) fn stored_reply(blocks: &[crate::llm::AssistantBlock]) -> String {
    let mut current = String::new();
    for block in blocks {
        match block {
            crate::llm::AssistantBlock::Text { text } => current.push_str(text),
            crate::llm::AssistantBlock::Tool { .. } => current.clear(),
            crate::llm::AssistantBlock::Thinking { .. } => {}
        }
    }
    current.trim().to_string()
}

fn block_to_json(block: &TurnBlock) -> serde_json::Value {
    match &block.kind {
        BlockKind::Thinking => serde_json::json!({ "type": "thinking", "text": block.text }),
        BlockKind::Text => serde_json::json!({ "type": "text", "text": block.text }),
        BlockKind::Tool { call_id, tool, arguments, result } => {
            let mut value = serde_json::json!({
                "type": "tool",
                "call_id": call_id,
                "tool": tool,
                "arguments": arguments,
            });
            if let Some(result) = result {
                value["result"] =
                    serde_json::json!({ "is_error": result.is_error, "summary": result.summary });
            }
            value
        }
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
            blocks: Vec::new(),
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
        let stop_check = || state.orchestrator.is_stop_requested(&agent_id);
        // Accumulated reply blocks, kept in emission order for persistence.
        let mut turn_blocks: Vec<TurnBlock> = Vec::new();
        let mut answer_text = String::new();
        let mut finished = false;
        let mut stopped = false;

        for _iteration in 0..MAX_TOOL_ITERATIONS {
            if stop_check() {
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
            let first_block_index = turn_blocks.len();

            while let Some(event) =
                tokio::select! {
                    // Instant stop: race the next upstream chunk against the stop signal.
                    _ = signal.notify.notified() => None,
                    event = futures::StreamExt::next(&mut upstream) => event,
                }
            {
                match event {
                    StreamEvent::Thinking(chunk) => {
                        {
                            let mut t = turn.lock().await;
                            TurnBlock::push_chunk(&mut t.blocks, BlockKindMatch::Thinking, &chunk);
                        }
                        TurnBlock::push_chunk(&mut turn_blocks, BlockKindMatch::Thinking, &chunk);
                        yield Ok(Event::default().event("thinking").data(json_str(&chunk)));
                    }
                    StreamEvent::Content(chunk) => {
                        if chunk.is_empty() {
                            continue;
                        }
                        {
                            let mut t = turn.lock().await;
                            TurnBlock::push_chunk(&mut t.blocks, BlockKindMatch::Text, &chunk);
                        }
                        TurnBlock::push_chunk(&mut turn_blocks, BlockKindMatch::Text, &chunk);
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

            if stop_check() {
                stopped = true;
                break;
            }

            let Some(calls) = tool_calls else {
                finished = true;
                break;
            };

            if !upstream_done && turn_blocks.is_empty() {
                // Stream ended without Done and without any token: silent upstream failure.
                let msg = "stream ended without any content (upstream closed or [DONE] was lost)".to_string();
                tracing::error!("Chat stream for agent {} produced nothing: {}", agent_id, msg);
                state.orchestrator.set_status(&agent_id, "error").await.ok();
                yield fail(msg);
                return;
            }

            // Keep this round's prose (the text block preceding its tool calls) in the context.
            let round_text = turn_blocks
                .get(first_block_index..)
                .and_then(|blocks| blocks.iter().rev().find(|b| matches!(b.kind, BlockKind::Text)))
                .map(|b| b.text.as_str())
                .unwrap_or("");
            messages.push(ChatMessage::assistant_tool_calls_with_content(round_text, calls.clone()));
            answer_text.push_str(round_text);

            // Execute each call and feed results back.
            for call in calls {
                if stop_check() {
                    stopped = true;
                    break;
                }
                let arguments = call.arguments.to_string();
                let tool_block_call_id = call.id.clone();
                let tool_block_tool = call.name.clone();
                let tool_block_arguments = arguments.clone();
                turn_blocks.push(TurnBlock {
                    kind: BlockKind::Tool {
                        call_id: call.id.clone(),
                        tool: call.name.clone(),
                        arguments: arguments.clone(),
                        result: None,
                    },
                    text: String::new(),
                });
                {
                    turn.lock().await.blocks.push(TurnBlock {
                        kind: BlockKind::Tool {
                            call_id: tool_block_call_id,
                            tool: tool_block_tool,
                            arguments: tool_block_arguments,
                            result: None,
                        },
                        text: String::new(),
                    });
                }

                state.orchestrator.publish_event(HarnessEvent::ToolCall {
                    agent_id: agent_id.clone(),
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    arguments: arguments.clone(),
                });
                yield Ok(Event::default().event("tool_call").data(serde_json::json!({
                    "call_id": call.id,
                    "tool": call.name,
                    "arguments": arguments
                }).to_string()));

                let result = tools.execute(&call.name, call.arguments.clone(), &tool_ctx).await;
                // The UI gets a preview, the stored block gets the full output: replaying a
                // shortened copy made the model call the tool again to see the rest.
                let preview = truncate_summary(&result.content);
                let stored = ToolBlockResult { is_error: result.is_error, summary: result.content.clone() };

                if let Some(TurnBlock { kind: BlockKind::Tool { result, .. }, .. }) = turn_blocks.last_mut() {
                    *result = Some(stored.clone());
                }
                {
                    let mut t = turn.lock().await;
                    if let Some(TurnBlock { kind: BlockKind::Tool { result, .. }, .. }) = t.blocks.last_mut() {
                        *result = Some(stored.clone());
                    }
                }

                state.orchestrator.publish_event(HarnessEvent::ToolResult {
                    agent_id: agent_id.clone(),
                    call_id: call.id.clone(),
                    tool: call.name.clone(),
                    is_error: stored.is_error,
                    result_summary: preview.clone(),
                });
                yield Ok(Event::default().event("tool_result").data(serde_json::json!({
                    "call_id": call.id,
                    "tool": call.name,
                    "is_error": stored.is_error,
                    "result_summary": preview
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
            if !t.saved && !t.blocks.is_empty() {
                persist_turn(&state.repo, &state.orchestrator, &agent_id, &t.blocks).await;
                t.saved = true;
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

        // Persist assistant reply in its original chronological order.
        let mut t = turn.lock().await;
        if t.blocks.is_empty() {
            let msg = "model returned an empty reply".to_string();
            tracing::error!("Chat stream for agent {} produced nothing: {}", agent_id, msg);
            state.orchestrator.set_status(&agent_id, "error").await.ok();
            yield fail(msg);
            return;
        }
        t.saved = true;
        let saved = persist_turn(&state.repo, &state.orchestrator, &agent_id, &t.blocks).await;
        let thinking_log = t
            .blocks
            .iter()
            .filter(|b| matches!(b.kind, BlockKind::Thinking))
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        drop(t);

        state.orchestrator.set_status(&agent_id, "idle").await.ok();

        state
            .orchestrator
            .dispatch_plugin_event(HookEvent::AfterLlmResponse {
                agent_id: agent_id.clone(),
                content: answer_text,
                thinking: if thinking_log.is_empty() { None } else { Some(thinking_log) },
            })
            .await;

        if saved.is_some() {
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
    const MAX_CHARS: usize = TOOL_SUMMARY_MAX_CHARS;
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
