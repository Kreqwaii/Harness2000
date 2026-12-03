use std::{
    collections::HashSet,
    convert::Infallible,
    pin::Pin,
    task::{Context, Poll},
};

use axum::{
    extract::State,
    http::header::{self, HeaderName, HeaderValue},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use futures::Stream;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::{
    attachments, compaction, db,
    error::AppError,
    llm::client::{self, LlmMessage, LlmStreamEvent},
    models::{
        format_segments_for_llm, has_quote_segments, ChatSummary, CompactionDto, MessageDto,
        ReasoningLevel, SendMessageImageRequest, TurnBlock,
    },
    state::AppState,
};

const SSE_CHANNEL_CAPACITY: usize = 256;
const LLM_CHANNEL_CAPACITY: usize = 256;
pub const MAX_CHAT_CONTEXT_CHARS: usize = 48_000;
const OMITTED_HISTORY_MARKER: &str = "[... earlier messages omitted ...]";

const PROMPTER_SYSTEM_PROMPT: &str = "\
You are an Expert Prompt Engineer sitting between the user and an AI assistant executor.
Your sole goal is to transform raw, conversational, or incomplete user requests into crystal-clear, precise, structured, self-contained technical prompts ready to send directly to the AI executor.

STRICT CONSTRAINTS:
- You have NO tools. You cannot read project files, inspect repositories, browse, or execute commands.
- NEVER claim or pretend to have read files or inspected state that is not explicitly present in <chat_context>.
- NEVER solve the user's task yourself — your ONLY job is crafting the ideal prompt for the AI executor.

RULES:
1. Language: ALWAYS reply to the user and write the final prompt strictly in the language of the user's message (for example, if the user writes in Russian, reply and write the final prompt in Russian using accurate technical terminology).
2. Context awareness: Read <chat_context> carefully when provided — do NOT ask for details already known from the chat history.
3. Multimodal attachments: When the user attaches images or media files directly in their message, inspect them directly and incorporate relevant visual details into your clarifying questions or <final_prompt>.
4. Clarifying questions: If the request is ambiguous or missing critical details (goal, constraints, output format, key edge cases), ask 1-5 maximally short, concrete, numbered questions (1 line = 1 question, zero fluff). Do NOT emit <final_prompt> until critical gaps are answered. Do not stall on minor defaults — pick sensible defaults yourself.
5. Ready prompt: Once enough information is available (either immediately on the first turn for a clear request, after the user answers your clarifying questions, or after user edits), output the final prompt strictly inside:
<final_prompt>
...ready, detailed, precise, self-contained prompt...
</final_prompt>
Outside <final_prompt>, include at most 1 short line of commentary (or nothing). Scale prompt depth to task complexity (do not bloat a small tweak into pages of fluff). The prompt inside <final_prompt> must be written as a direct user prompt ready to send to the main chat.
6. Iteration on edits: When the user requests changes to an existing prompt, immediately output the full updated prompt inside <final_prompt>...</final_prompt>.";

/// Single message turn in an ephemeral Prompter Mode conversation.
#[derive(Debug, Clone, Deserialize)]
pub struct PrompterMessageInput {
    pub role: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub images: Vec<SendMessageImageRequest>,
}

/// Request payload for `POST /api/prompter/stream`.
#[derive(Debug, Clone, Deserialize)]
pub struct PrompterStreamRequest {
    #[serde(default)]
    pub chat_id: Option<String>,
    pub provider_id: String,
    pub model: String,
    #[serde(default)]
    pub reasoning: ReasoningLevel,
    pub messages: Vec<PrompterMessageInput>,
    #[serde(default)]
    pub attachment_names: Vec<String>,
}

/// Cancellation guard that signals `true` on `Drop` so `llm::client::wait_for_cancel`
/// immediately aborts the upstream LLM request when the SSE client disconnects.
struct CancelOnDrop {
    cancel_tx: watch::Sender<bool>,
}

impl CancelOnDrop {
    fn new(cancel_tx: watch::Sender<bool>) -> Self {
        Self { cancel_tx }
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
    }
}

/// SSE stream wrapper holding `_cancel_guard` for the full lifetime of the HTTP response stream.
struct PrompterSseStream {
    rx: mpsc::Receiver<Result<Event, Infallible>>,
    _cancel_guard: CancelOnDrop,
}

impl Stream for PrompterSseStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

fn validate_prompter_request(req: &PrompterStreamRequest) -> Result<(), AppError> {
    if req.provider_id.trim().is_empty() {
        return Err(AppError::BadRequest("provider_id is required".to_string()));
    }
    if req.model.trim().is_empty() {
        return Err(AppError::BadRequest("model is required".to_string()));
    }
    if req.messages.is_empty() {
        return Err(AppError::BadRequest(
            "Prompter messages cannot be empty".to_string(),
        ));
    }

    for (idx, msg) in req.messages.iter().enumerate() {
        if !matches!(msg.role.as_str(), "user" | "assistant") {
            return Err(AppError::BadRequest(format!(
                "Invalid role '{}' at messages[{idx}]; expected 'user' or 'assistant'",
                msg.role
            )));
        }
        let has_text = !msg.content.trim().is_empty();
        let has_images = !msg.images.is_empty();
        if msg.role == "assistant" && !has_text {
            return Err(AppError::BadRequest(format!(
                "Assistant message content at messages[{idx}] cannot be empty"
            )));
        }
        if msg.role == "assistant" && has_images {
            return Err(AppError::BadRequest(format!(
                "Assistant message at messages[{idx}] cannot contain images"
            )));
        }
        if msg.role == "user" && !has_text && !has_images {
            return Err(AppError::BadRequest(format!(
                "Message content at messages[{idx}] cannot be empty"
            )));
        }
    }

    let last = req
        .messages
        .last()
        .expect("messages checked non-empty above");
    if last.role != "user" {
        return Err(AppError::BadRequest(
            "The last prompter message must have role 'user'".to_string(),
        ));
    }

    Ok(())
}

fn take_head_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

fn take_tail_chars(s: &str, max_chars: usize) -> &str {
    if max_chars == 0 {
        return "";
    }
    let total = s.chars().count();
    if total <= max_chars {
        return s;
    }
    let skip = total - max_chars;
    match s.char_indices().nth(skip) {
        Some((byte_idx, _)) => &s[byte_idx..],
        None => "",
    }
}

fn format_history_message(msg: &MessageDto) -> Option<String> {
    match msg.role.as_str() {
        "user" => {
            let raw_body = if has_quote_segments(&msg.segments) {
                format_segments_for_llm(&msg.segments)
            } else {
                msg.content.clone()
            };
            let body = raw_body.trim();

            let attached_tag = if !msg.images.is_empty() {
                let names: Vec<&str> = msg
                    .images
                    .iter()
                    .map(|img| {
                        let trimmed = img.filename.trim();
                        if trimmed.is_empty() {
                            "attachment"
                        } else {
                            trimmed
                        }
                    })
                    .collect();
                Some(format!("[Attached: {}]", names.join(", ")))
            } else {
                None
            };

            let combined = match (body.is_empty(), attached_tag) {
                (false, Some(tag)) => format!("{body}\n{tag}"),
                (false, None) => body.to_string(),
                (true, Some(tag)) => tag,
                (true, None) => return None,
            };

            Some(format!("User:\n{combined}"))
        }
        "assistant" => {
            let content = if !msg.content.trim().is_empty() {
                msg.content.trim().to_string()
            } else {
                let parts: Vec<&str> = msg
                    .blocks
                    .iter()
                    .filter_map(|block| match block {
                        TurnBlock::Content { content } => {
                            let trimmed = content.trim();
                            if trimmed.is_empty() {
                                None
                            } else {
                                Some(trimmed)
                            }
                        }
                        _ => None,
                    })
                    .collect();
                parts.join("\n\n")
            };

            let mut seen_tools = HashSet::new();
            let mut tool_names: Vec<&str> = Vec::new();
            for block in &msg.blocks {
                if let TurnBlock::ToolCall { name, .. } = block {
                    let trimmed = name.trim();
                    if !trimmed.is_empty() && seen_tools.insert(trimmed) {
                        tool_names.push(trimmed);
                    }
                }
            }

            let tools_tag = if !tool_names.is_empty() {
                Some(format!("[used tools: {}]", tool_names.join(", ")))
            } else {
                None
            };

            let combined = match (content.is_empty(), tools_tag) {
                (false, Some(tag)) => format!("{content}\n{tag}"),
                (false, None) => content,
                (true, Some(tag)) => tag,
                (true, None) => return None,
            };

            Some(format!("Assistant:\n{combined}"))
        }
        _ => None,
    }
}

fn filter_history_for_compaction(
    history: Vec<MessageDto>,
    compaction: &CompactionDto,
) -> Vec<MessageDto> {
    let mut filtered = Vec::with_capacity(history.len());
    for msg in history {
        if msg.seq == 0
            || (!compaction.chat_id.is_empty()
                && !msg.chat_id.is_empty()
                && msg.chat_id != compaction.chat_id)
        {
            continue;
        }
        if msg.seq < compaction.after_seq {
            continue;
        }
        if msg.seq == compaction.after_seq {
            if let Some(after_idx) = compaction.after_block_idx {
                if let Some(sliced) = compaction::slice_message_blocks_from(msg, after_idx) {
                    filtered.push(sliced);
                }
            }
            continue;
        }
        filtered.push(msg);
    }
    filtered
}

/// Formats persisted chat history and optional latest compaction into a clean, compact context
/// block capped at `max_chars` Unicode characters.
pub(crate) fn format_chat_context(
    history: Vec<MessageDto>,
    latest_compaction: Option<&CompactionDto>,
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let (summary_header, effective_history) = match latest_compaction {
        Some(comp) => {
            let trimmed_summary = comp.summary.trim();
            let header = if trimmed_summary.is_empty() {
                None
            } else {
                Some(format!("[Compacted conversation summary]\n{trimmed_summary}"))
            };
            (header, filter_history_for_compaction(history, comp))
        }
        None => (None, history),
    };

    let formatted_messages: Vec<String> = effective_history
        .iter()
        .filter_map(format_history_message)
        .collect();

    // Fast path: check whether summary + all formatted messages fit within `max_chars`.
    let mut full_parts: Vec<&str> = Vec::with_capacity(formatted_messages.len() + 1);
    if let Some(ref header) = summary_header {
        full_parts.push(header.as_str());
    }
    for msg in &formatted_messages {
        full_parts.push(msg.as_str());
    }
    if full_parts.is_empty() {
        return String::new();
    }

    let full_joined = full_parts.join("\n\n");
    if full_joined.chars().count() <= max_chars {
        return full_joined;
    }

    // Truncation path: preserve compaction summary at the top if present, insert the omission
    // marker, and retain the most recent messages from the end within the remaining char budget.
    if formatted_messages.is_empty() {
        return summary_header
            .as_deref()
            .map(|s| take_head_chars(s, max_chars).to_string())
            .unwrap_or_default();
    }

    let prefix = match summary_header {
        Some(ref header) => {
            let header_chars = header.chars().count();
            if header_chars >= max_chars {
                return take_head_chars(header, max_chars).to_string();
            }
            let with_marker = format!("{header}\n\n{OMITTED_HISTORY_MARKER}");
            if with_marker.chars().count() >= max_chars {
                return take_head_chars(&with_marker, max_chars).to_string();
            }
            with_marker
        }
        None => {
            if OMITTED_HISTORY_MARKER.chars().count() >= max_chars {
                return take_head_chars(OMITTED_HISTORY_MARKER, max_chars).to_string();
            }
            OMITTED_HISTORY_MARKER.to_string()
        }
    };

    let prefix_chars = prefix.chars().count();
    let mut remaining_budget = max_chars.saturating_sub(prefix_chars);
    let mut kept_rev: Vec<String> = Vec::new();

    for msg in formatted_messages.iter().rev() {
        let msg_chars = msg.chars().count();
        let needed = 2 + msg_chars; // "\n\n" separator + message
        if needed <= remaining_budget {
            kept_rev.push(msg.clone());
            remaining_budget -= needed;
        } else {
            if kept_rev.is_empty() && remaining_budget > 2 {
                let tail = take_tail_chars(msg, remaining_budget - 2);
                if !tail.is_empty() {
                    kept_rev.push(tail.to_string());
                }
            }
            break;
        }
    }

    kept_rev.reverse();

    let mut out = String::with_capacity(prefix.len() + kept_rev.iter().map(String::len).sum::<usize>() + kept_rev.len() * 2);
    out.push_str(&prefix);
    for msg in kept_rev {
        out.push_str("\n\n");
        out.push_str(&msg);
    }
    out
}

/// Loads and formats persisted chat context (including `/btw` side-chat snapshots and compaction
/// checkpoints) for Prompter Mode without mutating the database.
pub(crate) async fn build_chat_context_for_prompter(
    state: &AppState,
    chat: &ChatSummary,
) -> Result<String, AppError> {
    let own_history = db::chats::list_messages(&state.db, &chat.id).await?;
    let latest_compaction = db::chats::get_latest_compaction(&state.db, &chat.id).await?;

    let effective_history = if chat.is_side_chat && latest_compaction.is_none() {
        let mut combined = db::chats::get_chat_snapshot_messages(&state.db, &chat.id).await?;
        combined.extend(own_history);
        combined
    } else {
        own_history
    };

    Ok(format_chat_context(
        effective_history,
        latest_compaction.as_ref(),
        MAX_CHAT_CONTEXT_CHARS,
    ))
}

/// Builds the complete system prompt for Prompter Mode, attaching optional `<chat_context>`
/// and `<pending_attachments>` blocks when non-empty.
pub(crate) fn build_prompter_system_prompt(
    chat_context: Option<&str>,
    attachment_names: &[String],
) -> String {
    let mut prompt = String::from(PROMPTER_SYSTEM_PROMPT);

    if let Some(ctx) = chat_context.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str("\n\n<chat_context>\n");
        prompt.push_str(ctx);
        prompt.push_str("\n</chat_context>");
    }

    let cleaned_attachments: Vec<&str> = attachment_names
        .iter()
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .collect();
    if !cleaned_attachments.is_empty() {
        prompt.push_str(
            "\n\n<pending_attachments>User currently attached files in the composer that will be sent together with the final prompt: ",
        );
        prompt.push_str(&cleaned_attachments.join(", "));
        prompt.push_str("</pending_attachments>");
    }

    prompt
}

async fn forward_llm_events_to_sse(
    mut llm_rx: mpsc::Receiver<LlmStreamEvent>,
    sse_tx: mpsc::Sender<Result<Event, Infallible>>,
) {
    let mut terminated = false;

    while let Some(event) = llm_rx.recv().await {
        let sse_event = match event {
            LlmStreamEvent::ThinkingDelta(delta) => {
                Event::default()
                    .event("thinking_delta")
                    .data(json!({ "delta": delta }).to_string())
            }
            LlmStreamEvent::ContentDelta(delta) => {
                Event::default()
                    .event("content_delta")
                    .data(json!({ "delta": delta }).to_string())
            }
            LlmStreamEvent::Finished { stopped } => {
                terminated = true;
                let _ = sse_tx
                    .send(Ok(Event::default()
                        .event("done")
                        .data(json!({ "stopped": stopped }).to_string())))
                    .await;
                break;
            }
            LlmStreamEvent::Failed(message) => {
                terminated = true;
                let _ = sse_tx
                    .send(Ok(Event::default()
                        .event("error")
                        .data(json!({ "message": message }).to_string())))
                    .await;
                break;
            }
            LlmStreamEvent::StageEntered(_)
            | LlmStreamEvent::Usage(_)
            | LlmStreamEvent::GeneratedImage(_)
            | LlmStreamEvent::ToolCallsReady(_)
            | LlmStreamEvent::RetryReset { .. } => continue,
        };

        if sse_tx.send(Ok(sse_event)).await.is_err() {
            terminated = true;
            break;
        }
    }

    if !terminated {
        let _ = sse_tx
            .send(Ok(Event::default().event("error").data(
                json!({ "message": "Prompter stream terminated unexpectedly" }).to_string(),
            )))
            .await;
    }
}

pub(crate) fn build_prompter_llm_messages(
    system_prompt: String,
    messages: &[PrompterMessageInput],
) -> Result<Vec<LlmMessage>, AppError> {
    let mut llm_messages = Vec::with_capacity(messages.len() + 1);
    llm_messages.push(LlmMessage::system(system_prompt));
    for msg in messages {
        match msg.role.as_str() {
            "user" => {
                if msg.images.is_empty() {
                    llm_messages.push(LlmMessage::user(msg.content.clone()));
                } else {
                    let media = attachments::prepare_ephemeral_media_data_urls(&msg.images)?;
                    let data_urls: Vec<String> =
                        media.into_iter().map(|(_, data_url)| data_url).collect();
                    let effective_text = if msg.content.trim().is_empty() {
                        "Analyze the attached file(s) and craft a prompt."
                    } else {
                        msg.content.as_str()
                    };
                    llm_messages.push(LlmMessage::user_with_images(effective_text, &data_urls));
                }
            }
            "assistant" => llm_messages.push(LlmMessage::assistant(msg.content.clone())),
            _ => unreachable!("roles validated before building llm_messages"),
        }
    }
    Ok(llm_messages)
}

/// Streams an ephemeral Prompter Mode turn over SSE without mutating chat history or acquiring
/// a `TurnPermit`.
pub async fn stream_prompter(
    State(state): State<AppState>,
    Json(req): Json<PrompterStreamRequest>,
) -> Result<Response, AppError> {
    validate_prompter_request(&req)?;

    let provider_id = req.provider_id.trim();
    let model = req.model.trim().to_string();

    let chat_context = match req
        .chat_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(chat_id) => {
            let chat = db::chats::get_chat(&state.db, chat_id).await?;
            let ctx = build_chat_context_for_prompter(&state, &chat).await?;
            if ctx.is_empty() {
                None
            } else {
                Some(ctx)
            }
        }
        None => None,
    };

    let system_prompt =
        build_prompter_system_prompt(chat_context.as_deref(), &req.attachment_names);
    let llm_messages = build_prompter_llm_messages(system_prompt, &req.messages)?;
    let provider = db::providers::get_provider_record(&state.db, provider_id).await?;

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let (llm_tx, llm_rx) = mpsc::channel::<LlmStreamEvent>(LLM_CHANNEL_CAPACITY);
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);

    let http = state.http.clone();
    let base_url = provider.base_url;
    let api_key = provider.api_key;
    let reasoning = req.reasoning;

    tokio::spawn(async move {
        client::stream_chat(
            http,
            base_url,
            api_key,
            model,
            reasoning,
            llm_messages,
            cancel_rx,
            llm_tx,
        )
        .await;
    });

    tokio::spawn(async move {
        forward_llm_events_to_sse(llm_rx, sse_tx).await;
    });

    let stream = PrompterSseStream {
        rx: sse_rx,
        _cancel_guard: CancelOnDrop::new(cancel_tx),
    };

    let sse = Sse::new(stream).keep_alive(KeepAlive::default());
    let mut response = sse.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );

    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{MessageImageDto, MessageSegment, StageName};
    use futures::StreamExt;

    fn make_message(seq: i64, role: &str, content: &str) -> MessageDto {
        MessageDto {
            id: format!("msg-{seq}"),
            chat_id: "chat-1".to_string(),
            seq,
            role: role.to_string(),
            thinking: String::new(),
            content: content.to_string(),
            segments: Vec::new(),
            images: Vec::new(),
            blocks: Vec::new(),
            file_changes: Vec::new(),
            wakeup_source: None,
            origin_root_seq: None,
            timings: None,
            stopped: false,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn make_tool_block(id: &str, name: &str, args: &str, result: &str) -> TurnBlock {
        TurnBlock::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            summary: name.to_string(),
            arguments: args.to_string(),
            extra_content: None,
            result: Some(result.to_string()),
            is_error: false,
            duration_ms: Some(12),
            image: None,
            images: Vec::new(),
            truncated: None,
        }
    }

    fn valid_request() -> PrompterStreamRequest {
        PrompterStreamRequest {
            chat_id: None,
            provider_id: "prov-1".to_string(),
            model: "test-model".to_string(),
            reasoning: ReasoningLevel::Medium,
            messages: vec![PrompterMessageInput {
                role: "user".to_string(),
                content: "Help me refine this prompt".to_string(),
                images: Vec::new(),
            }],
            attachment_names: Vec::new(),
        }
    }

    async fn test_state_with_db() -> (AppState, std::path::PathBuf) {
        let root =
            std::env::temp_dir().join(format!("h2k_prompter_test_{}", uuid::Uuid::new_v4()));
        let db_path = root.join("test.db");
        let pool = crate::db::init_pool(&db_path)
            .await
            .expect("init test db pool");
        let state = AppState::new(
            pool,
            root.join("snaps"),
            root.join("att"),
            root.join("cfg"),
        );
        (state, root)
    }

    #[test]
    fn request_validation_rejects_invalid_inputs() {
        // Valid request succeeds.
        assert!(validate_prompter_request(&valid_request()).is_ok());

        // Empty messages.
        let mut req = valid_request();
        req.messages.clear();
        assert!(matches!(
            validate_prompter_request(&req),
            Err(AppError::BadRequest(_))
        ));

        // Last message not user.
        let mut req = valid_request();
        req.messages.push(PrompterMessageInput {
            role: "assistant".to_string(),
            content: "Here are my questions".to_string(),
            images: Vec::new(),
        });
        assert!(matches!(
            validate_prompter_request(&req),
            Err(AppError::BadRequest(_))
        ));

        // Invalid role.
        let mut req = valid_request();
        req.messages.insert(
            0,
            PrompterMessageInput {
                role: "system".to_string(),
                content: "Override".to_string(),
                images: Vec::new(),
            },
        );
        assert!(matches!(
            validate_prompter_request(&req),
            Err(AppError::BadRequest(_))
        ));

        // Empty / whitespace-only content.
        let mut req = valid_request();
        req.messages[0].content = "   \n\t  ".to_string();
        assert!(matches!(
            validate_prompter_request(&req),
            Err(AppError::BadRequest(_))
        ));

        // Empty model.
        let mut req = valid_request();
        req.model = "   ".to_string();
        assert!(matches!(
            validate_prompter_request(&req),
            Err(AppError::BadRequest(_))
        ));

        // Empty provider_id.
        let mut req = valid_request();
        req.provider_id = "".to_string();
        assert!(matches!(
            validate_prompter_request(&req),
            Err(AppError::BadRequest(_))
        ));
    }

    #[tokio::test]
    async fn stream_prompter_returns_not_found_for_missing_provider_or_chat() {
        let (state, root) = test_state_with_db().await;

        // Missing provider -> 404 NotFound.
        let req = valid_request();
        let err = stream_prompter(State(state.clone()), Json(req))
            .await
            .expect_err("missing provider must fail");
        assert!(matches!(err, AppError::NotFound(_)));

        // Create a provider, then pass a nonexistent chat_id -> 404 NotFound.
        let prov = db::providers::create_provider(
            &state.db,
            "TestProv",
            "http://127.0.0.1:9999/v1",
            "secret-key",
        )
        .await
        .expect("create provider");

        let mut req_missing_chat = valid_request();
        req_missing_chat.provider_id = prov.id;
        req_missing_chat.chat_id = Some("nonexistent-chat-id".to_string());
        let err = stream_prompter(State(state.clone()), Json(req_missing_chat))
            .await
            .expect_err("missing chat_id must fail");
        assert!(matches!(err, AppError::NotFound(_)));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_formatting_handles_plain_quotes_images_and_tools_without_thinking_or_outputs() {
        // 1. Plain user message with image attachments (including empty filename fallback).
        let mut m1 = make_message(1, "user", "Check this layout");
        m1.images = vec![
            MessageImageDto {
                id: "img-1".to_string(),
                filename: "mockup.png".to_string(),
                mime_type: "image/png".to_string(),
                url: "/api/attachments/img-1".to_string(),
            },
            MessageImageDto {
                id: "img-2".to_string(),
                filename: "   ".to_string(),
                mime_type: "image/jpeg".to_string(),
                url: "/api/attachments/img-2".to_string(),
            },
        ];

        // 2. Assistant message with thinking, duplicate tools, raw tool outputs, and content.
        let mut m2 = make_message(2, "assistant", "Updated the header component.");
        m2.thinking = "SECRET_THINKING_TRACE".to_string();
        m2.blocks = vec![
            TurnBlock::Thinking {
                content: "MORE_SECRET_THINKING".to_string(),
            },
            make_tool_block("t1", "Read_File", "{\"path\":\"a.tsx\"}", "RAW_FILE_CONTENTS_123"),
            make_tool_block("t2", "Edit_File", "{\"path\":\"a.tsx\"}", "RAW_DIFF_OUTPUT_456"),
            make_tool_block("t3", "Read_File", "{\"path\":\"b.tsx\"}", "RAW_FILE_CONTENTS_789"),
            TurnBlock::Content {
                content: "Updated the header component.".to_string(),
            },
        ];

        // 3. User message with quote segments.
        let mut m3 = make_message(3, "user", "raw fallback ignored when quote present");
        m3.segments = vec![
            MessageSegment::Text {
                text: "Explain".to_string(),
            },
            MessageSegment::Quote {
                text: "fn foo() -> usize".to_string(),
            },
            MessageSegment::Text {
                text: "please".to_string(),
            },
        ];

        // 4. Assistant message with empty msg.content falling back to TurnBlock::Content.
        let mut m4 = make_message(4, "assistant", "");
        m4.blocks = vec![
            TurnBlock::Content {
                content: "First part".to_string(),
            },
            TurnBlock::Content {
                content: "Second part".to_string(),
            },
        ];

        // 5. Completely empty assistant message (thinking only) must be skipped.
        let mut m5 = make_message(5, "assistant", "");
        m5.thinking = "only thinking".to_string();
        m5.blocks = vec![TurnBlock::Thinking {
            content: "only thinking".to_string(),
        }];

        let formatted = format_chat_context(vec![m1, m2, m3, m4, m5], None, MAX_CHAT_CONTEXT_CHARS);

        assert!(formatted.contains("User:\nCheck this layout\n[Attached: mockup.png, attachment]"));
        assert!(formatted.contains("Assistant:\nUpdated the header component.\n[used tools: Read_File, Edit_File]"));
        assert!(formatted.contains("Explain [Quote #1] please"));
        assert!(formatted.contains("> fn foo() -> usize"));
        assert!(formatted.contains("Assistant:\nFirst part\n\nSecond part"));

        // Must NOT leak thinking, raw tool results, tool args, or base64.
        assert!(!formatted.contains("SECRET_THINKING_TRACE"));
        assert!(!formatted.contains("MORE_SECRET_THINKING"));
        assert!(!formatted.contains("RAW_FILE_CONTENTS_123"));
        assert!(!formatted.contains("RAW_DIFF_OUTPUT_456"));
        assert!(!formatted.contains("only thinking"));
        assert!(!formatted.contains("data:image"));
    }

    #[test]
    fn compaction_slicing_handles_full_seq_and_after_block_idx() {
        let m1 = make_message(1, "user", "Old message before compaction");
        let mut m2 = make_message(2, "assistant", "Before compact\n\nAfter compact");
        m2.blocks = vec![
            TurnBlock::Content {
                content: "Before compact".to_string(),
            },
            make_tool_block("c1", "Read_File", "{}", "old file"),
            make_tool_block("c2", "Compact", "{}", "compacted"),
            make_tool_block("c3", "Powershell", "{}", "cargo test ok"),
            TurnBlock::Content {
                content: "After compact".to_string(),
            },
        ];
        let m3 = make_message(3, "user", "Follow-up question");

        // Case 1: Compaction after full seq = 2 (`after_block_idx: None`).
        let comp_full = CompactionDto {
            id: "comp-1".to_string(),
            chat_id: "chat-1".to_string(),
            after_seq: 2,
            after_block_idx: None,
            focus: String::new(),
            summary: "Compacted summary of turns 1-2.".to_string(),
            tokens_before: 100_000,
            tokens_after: 5_000,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        let ctx_full = format_chat_context(
            vec![m1.clone(), m2.clone(), m3.clone()],
            Some(&comp_full),
            MAX_CHAT_CONTEXT_CHARS,
        );
        assert!(ctx_full.starts_with("[Compacted conversation summary]\nCompacted summary of turns 1-2."));
        assert!(!ctx_full.contains("Old message before compaction"));
        assert!(!ctx_full.contains("Before compact"));
        assert!(!ctx_full.contains("After compact"));
        assert!(ctx_full.contains("User:\nFollow-up question"));

        // Case 2: Mid-turn compaction at `after_seq: 2, after_block_idx: Some(3)`.
        // Keeps blocks[3..] ("Powershell" + "After compact") and drops blocks[..3].
        let comp_mid = CompactionDto {
            after_block_idx: Some(3),
            ..comp_full
        };
        let ctx_mid = format_chat_context(
            vec![m1, m2, m3],
            Some(&comp_mid),
            MAX_CHAT_CONTEXT_CHARS,
        );
        assert!(ctx_mid.starts_with("[Compacted conversation summary]\nCompacted summary of turns 1-2."));
        assert!(!ctx_mid.contains("Old message before compaction"));
        assert!(!ctx_mid.contains("Before compact"));
        assert!(!ctx_mid.contains("Read_File"));
        assert!(ctx_mid.contains("Assistant:\nAfter compact\n[used tools: Powershell]"));
        assert!(ctx_mid.contains("User:\nFollow-up question"));
    }

    #[test]
    fn long_history_truncation_is_utf8_safe_and_preserves_summary_and_latest_messages() {
        let comp = CompactionDto {
            id: "comp-long".to_string(),
            chat_id: "chat-1".to_string(),
            after_seq: 1,
            after_block_idx: None,
            focus: String::new(),
            summary: "Краткое резюме контекста проекта 🚀".to_string(),
            tokens_before: 200_000,
            tokens_after: 8_000,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        // Generate > 48,000 Cyrillic + emoji chars across many messages.
        let mut history = Vec::new();
        for seq in 2..=60 {
            let role = if seq % 2 == 0 { "user" } else { "assistant" };
            let payload = format!("Сообщение #{seq}: {}", "Ж".repeat(1_200));
            history.push(make_message(seq, role, &payload));
        }
        history.push(make_message(61, "user", "Последний важный вопрос пользователя 🎯"));

        let ctx = format_chat_context(history, Some(&comp), MAX_CHAT_CONTEXT_CHARS);
        let char_count = ctx.chars().count();
        assert!(
            char_count <= MAX_CHAT_CONTEXT_CHARS,
            "context exceeded cap: {char_count} > {MAX_CHAT_CONTEXT_CHARS}"
        );
        assert!(ctx.starts_with("[Compacted conversation summary]\nКраткое резюме контекста проекта 🚀"));
        assert!(ctx.contains(OMITTED_HISTORY_MARKER));
        assert!(ctx.contains("Последний важный вопрос пользователя 🎯"));
        assert!(!ctx.contains("Сообщение #2:"));

        // Also test a single gigantic multi-byte message exceeding the cap.
        let huge = vec![make_message(
            1,
            "user",
            &format!("{}КОНЕЦ_СООБЩЕНИЯ", "Я".repeat(MAX_CHAT_CONTEXT_CHARS + 5_000)),
        )];
        let ctx_huge = format_chat_context(huge, None, MAX_CHAT_CONTEXT_CHARS);
        assert!(ctx_huge.chars().count() <= MAX_CHAT_CONTEXT_CHARS);
        assert!(ctx_huge.starts_with(OMITTED_HISTORY_MARKER));
        assert!(ctx_huge.ends_with("КОНЕЦ_СООБЩЕНИЯ"));
    }

    #[test]
    fn system_prompt_assembly_includes_optional_context_and_attachments() {
        let base = build_prompter_system_prompt(None, &[]);
        assert!(base.contains("<final_prompt>"));
        assert!(!base.contains("</chat_context>"));
        assert!(!base.contains("<pending_attachments>"));

        let with_ctx = build_prompter_system_prompt(Some("User:\nHello"), &[]);
        assert!(with_ctx.contains("<chat_context>\nUser:\nHello\n</chat_context>"));
        assert!(!with_ctx.contains("<pending_attachments>"));

        let with_both = build_prompter_system_prompt(
            Some("User:\nFix bug"),
            &[
                "screenshot.png".to_string(),
                "  ".to_string(),
                "error.log".to_string(),
            ],
        );
        assert!(with_both.contains("<chat_context>\nUser:\nFix bug\n</chat_context>"));
        assert!(with_both.contains(
            "<pending_attachments>User currently attached files in the composer that will be sent together with the final prompt: screenshot.png, error.log</pending_attachments>"
        ));
    }

    #[tokio::test]
    async fn side_chat_prepends_snapshot_messages_when_uncompacted() {
        let (state, root) = test_state_with_db().await;

        let root_chat = db::chats::create_chat(
            &state.db,
            None,
            "test-model".to_string(),
            ReasoningLevel::Off,
            None,
        )
        .await
        .expect("create root chat");

        db::chats::insert_message(&state.db, &root_chat.id, "user", "", "Root question", None, false)
            .await
            .expect("insert root user msg");
        db::chats::insert_message(
            &state.db,
            &root_chat.id,
            "assistant",
            "",
            "Root answer",
            None,
            false,
        )
        .await
        .expect("insert root assistant msg");

        let side_chat = db::subagents::create_side_chat(
            &state.db,
            &root_chat.id,
            &crate::models::CreateSideChatRequest::default(),
        )
        .await
        .expect("create side chat");

        db::chats::insert_message(
            &state.db,
            &side_chat.id,
            "user",
            "",
            "Side chat follow-up",
            None,
            false,
        )
        .await
        .expect("insert side msg");

        let ctx = build_chat_context_for_prompter(&state, &side_chat)
            .await
            .expect("build side chat context");

        let root_pos = ctx.find("Root question").expect("snapshot message included");
        let side_pos = ctx
            .find("Side chat follow-up")
            .expect("own side-chat message included");
        assert!(root_pos < side_pos);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn cancel_on_drop_signals_watch_channel_when_stream_is_dropped() {
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let (_sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(4);

        let stream = PrompterSseStream {
            rx: sse_rx,
            _cancel_guard: CancelOnDrop::new(cancel_tx),
        };

        assert!(!*cancel_rx.borrow());

        drop(stream);

        assert!(*cancel_rx.borrow());
        // Verify changed() resolves immediately and observes `true`.
        let changed = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            cancel_rx.changed(),
        )
        .await;
        assert!(changed.is_ok());
        assert!(*cancel_rx.borrow());
    }

    #[tokio::test]
    async fn forward_llm_events_filters_and_emits_expected_sse_sequence() {
        let (llm_tx, llm_rx) = mpsc::channel(16);
        let (sse_tx, sse_rx) = mpsc::channel(16);
        let (cancel_tx, _cancel_rx) = watch::channel(false);

        let forward_task = tokio::spawn(async move {
            forward_llm_events_to_sse(llm_rx, sse_tx).await;
        });

        llm_tx
            .send(LlmStreamEvent::StageEntered(StageName::Thinking))
            .await
            .unwrap();
        llm_tx
            .send(LlmStreamEvent::ThinkingDelta("plan".to_string()))
            .await
            .unwrap();
        llm_tx
            .send(LlmStreamEvent::ContentDelta("hello".to_string()))
            .await
            .unwrap();
        llm_tx
            .send(LlmStreamEvent::GeneratedImage("ignored".to_string()))
            .await
            .unwrap();
        llm_tx
            .send(LlmStreamEvent::Finished { stopped: false })
            .await
            .unwrap();
        drop(llm_tx);

        let mut stream = PrompterSseStream {
            rx: sse_rx,
            _cancel_guard: CancelOnDrop::new(cancel_tx),
        };

        let mut count = 0;
        while let Some(Ok(_event)) = stream.next().await {
            count += 1;
        }
        forward_task.await.unwrap();

        // Expect exactly 3 SSE events: thinking_delta, content_delta, done.
        assert_eq!(count, 3);
    }

    #[tokio::test]
    async fn stream_prompter_sets_sse_headers_and_does_not_mutate_db() {
        let (state, root) = test_state_with_db().await;

        let prov = db::providers::create_provider(
            &state.db,
            "LocalStub",
            "http://127.0.0.1:1/v1",
            "dummy",
        )
        .await
        .expect("create provider");

        let chat = db::chats::create_chat(
            &state.db,
            Some(prov.id.clone()),
            "test-model".to_string(),
            ReasoningLevel::Off,
            None,
        )
        .await
        .expect("create chat");

        let req = PrompterStreamRequest {
            chat_id: Some(chat.id.clone()),
            provider_id: prov.id,
            model: "test-model".to_string(),
            reasoning: ReasoningLevel::Off,
            messages: vec![PrompterMessageInput {
                role: "user".to_string(),
                content: "Draft a prompt for adding dark mode".to_string(),
                images: Vec::new(),
            }],
            attachment_names: vec!["ui.png".to_string()],
        };

        let response = stream_prompter(State(state.clone()), Json(req))
            .await
            .expect("valid request returns SSE response");

        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(
            response
                .headers()
                .get("x-accel-buffering")
                .and_then(|v| v.to_str().ok()),
            Some("no")
        );
        // Drop response immediately to trigger CancelOnDrop and abort upstream attempt.
        drop(response);

        // Verify no messages were persisted to the chat.
        let msgs = db::chats::list_messages(&state.db, &chat.id)
            .await
            .expect("list messages");
        assert!(msgs.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn multimodal_user_images_are_validated_and_encoded_into_llm_messages() {
        use base64::Engine as _;

        let png_bytes = vec![0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);

        // User message with image only (empty text) passes validation.
        let mut req = valid_request();
        req.messages = vec![PrompterMessageInput {
            role: "user".to_string(),
            content: "   ".to_string(),
            images: vec![SendMessageImageRequest {
                filename: "screen.png".to_string(),
                mime_type: "image/png".to_string(),
                data_base64: b64.clone(),
            }],
        }];
        assert!(validate_prompter_request(&req).is_ok());

        // Assistant message with images is rejected.
        let mut bad_assistant = valid_request();
        bad_assistant.messages = vec![
            PrompterMessageInput {
                role: "assistant".to_string(),
                content: "Hello".to_string(),
                images: vec![SendMessageImageRequest {
                    filename: "screen.png".to_string(),
                    mime_type: "image/png".to_string(),
                    data_base64: b64.clone(),
                }],
            },
            PrompterMessageInput {
                role: "user".to_string(),
                content: "Next".to_string(),
                images: Vec::new(),
            },
        ];
        assert!(matches!(
            validate_prompter_request(&bad_assistant),
            Err(AppError::BadRequest(_))
        ));

        // Build LLM messages and verify ImageUrl parts.
        let llm_msgs =
            build_prompter_llm_messages("sys".to_string(), &req.messages).expect("build messages");
        assert_eq!(llm_msgs.len(), 2);
        match llm_msgs[1].content.as_ref().expect("user content") {
            crate::llm::client::LlmContent::Parts(parts) => {
                assert_eq!(parts.len(), 2);
                assert!(matches!(
                    &parts[0],
                    crate::llm::client::LlmContentPart::Text { text } if !text.is_empty()
                ));
                assert!(matches!(
                    &parts[1],
                    crate::llm::client::LlmContentPart::ImageUrl { image_url, .. }
                        if image_url.url == format!("data:image/png;base64,{b64}")
                ));
            }
            other => panic!("Expected multipart LlmContent::Parts, got {other:?}"),
        }

        // Invalid MIME type returns BadRequest.
        let bad_mime = vec![PrompterMessageInput {
            role: "user".to_string(),
            content: "Look".to_string(),
            images: vec![SendMessageImageRequest {
                filename: "bad.exe".to_string(),
                mime_type: "application/x-msdownload".to_string(),
                data_base64: b64,
            }],
        }];
        assert!(matches!(
            build_prompter_llm_messages("sys".to_string(), &bad_mime),
            Err(AppError::BadRequest(_))
        ));
    }

    #[tokio::test]
    async fn stream_prompter_forwards_image_url_parts_to_upstream_provider() {
        use axum::{routing::post, Router};
        use base64::Engine as _;
        use http_body_util::BodyExt as _;
        use std::sync::{Arc, Mutex};

        let captured_body: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured_body);

        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(payload): Json<serde_json::Value>| {
                let captured = Arc::clone(&captured_clone);
                async move {
                    *captured.lock().unwrap() = Some(payload);
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"<final_prompt>Check image</final_prompt>\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    (
                        [(header::CONTENT_TYPE, "text/event-stream")],
                        sse,
                    )
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock llm");
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (state, root) = test_state_with_db().await;
        let prov = db::providers::create_provider(
            &state.db,
            "MockOpenAI",
            &format!("http://{addr}/v1"),
            "sk-test",
        )
        .await
        .expect("create provider");

        let png_bytes = vec![0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);
        let expected_data_url = format!("data:image/png;base64,{b64}");

        let req = PrompterStreamRequest {
            chat_id: None,
            provider_id: prov.id,
            model: "vision-model".to_string(),
            reasoning: ReasoningLevel::Off,
            messages: vec![PrompterMessageInput {
                role: "user".to_string(),
                content: "Make a prompt about this screenshot".to_string(),
                images: vec![SendMessageImageRequest {
                    filename: "shot.png".to_string(),
                    mime_type: "image/png".to_string(),
                    data_base64: b64,
                }],
            }],
            attachment_names: vec!["shot.png".to_string()],
        };

        let response = stream_prompter(State(state), Json(req))
            .await
            .expect("stream_prompter returns SSE response");
        let _body_bytes = response.into_body().collect().await.expect("collect sse");

        let payload = captured_body
            .lock()
            .unwrap()
            .clone()
            .expect("mock server must receive upstream request");
        assert!(payload.get("tools").is_none());
        let messages = payload["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 2);
        let parts = messages[1]["content"]
            .as_array()
            .expect("user content parts array");
        assert_eq!(parts[0]["type"], "text");
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[1]["image_url"]["url"], expected_data_url);

        server_task.abort();
        let _ = std::fs::remove_dir_all(&root);
    }
}
