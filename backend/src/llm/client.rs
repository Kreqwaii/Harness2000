use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

use crate::error::AppError;
pub use crate::llm::sse::TokenUsage;
use crate::llm::sse::{parse_openai_chunk, SseFramer, ToolCallDelta};
use crate::models::{ReasoningLevel, StageName};

const MODELS_TIMEOUT_SECS: u64 = 15;
const TITLE_TIMEOUT_SECS: u64 = 25;
const ERROR_BODY_LIMIT_BYTES: usize = 1024;
const TITLE_MAX_CHARS: usize = 60;
const STREAM_RETRY_DELAYS_MS: [u64; 5] = [250, 500, 1000, 2000, 4000];
const MAX_RETRY_AFTER_MS: u64 = 60_000;
#[cfg(not(test))]
const MAX_PROXY_RESTART_WAIT_MS: u64 = 45_000;
#[cfg(test)]
const MAX_PROXY_RESTART_WAIT_MS: u64 = 600;
#[cfg(not(test))]
const DEFAULT_PROXY_RESTART_POLL_MS: u64 = 1_500;
#[cfg(test)]
const DEFAULT_PROXY_RESTART_POLL_MS: u64 = 50;
#[cfg(not(test))]
const MIN_PROXY_RESTART_POLL_MS: u64 = 500;
#[cfg(test)]
const MIN_PROXY_RESTART_POLL_MS: u64 = 25;
#[cfg(not(test))]
const MAX_PROXY_RESTART_POLL_MS: u64 = 5_000;
#[cfg(test)]
const MAX_PROXY_RESTART_POLL_MS: u64 = 100;
const EMPTY_STREAM_ERROR_MSG: &str = "Upstream closed stream without sending any response tokens";
const PREMATURE_EOF_ERROR_MSG: &str = "Upstream SSE stream ended prematurely before [DONE]";
const THINKING_ONLY_ERROR_MSG: &str =
    "Model ended turn after thinking without response text or tool calls";
const EMPTY_DONE_ERROR_MSG: &str =
    "Model returned an empty response without text or tool calls";
pub const UPSTREAM_FILTER_BLOCKED_PREFIX: &str = "Upstream content filter blocked response";
const FILTER_STUB_MAX_BYTES: usize = 800;
const MAX_FILTER_BLOCK_STEP_RETRIES: usize = 2;
const IMAGE_PART_ESTIMATED_TOKENS: u64 = 1_000;
const MESSAGE_OVERHEAD_TOKENS: u64 = 4;
/// Maximum number of inline image/media payloads kept in a single LLM request.
/// Older attachments are replaced with text references containing their filesystem paths.
pub const MAX_ACTIVE_MEDIA_ATTACHMENTS: usize = 10;
/// Maximum combined byte size of inline base64 `data:` URLs kept in a single LLM request (24 MiB).
/// Keeps requests safely below upstream 32 MiB HTTP body limits even with heavy audio/video files.
pub const MAX_ACTIVE_MEDIA_BYTES: usize = 24 * 1024 * 1024;
const MAX_ACTIVE_MEDIA_MIB: usize = MAX_ACTIVE_MEDIA_BYTES / (1024 * 1024);
/// Maximum raw media file size accepted by `View_Media` (18 MiB raw -> 24 MiB base64).
pub const MAX_VIEW_MEDIA_RAW_BYTES: u64 = 18 * 1024 * 1024;
const MAX_VIEW_MEDIA_RAW_MIB: u64 = MAX_VIEW_MEDIA_RAW_BYTES / (1024 * 1024);
pub const VIEW_MEDIA_ATTACHMENT_PREFIX: &str = "Attached media from View_Media:";

fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if let Ok(secs) = raw.parse::<u64>() {
        return Some(secs.saturating_mul(1_000).min(MAX_RETRY_AFTER_MS));
    }
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            let ms = (secs * 1_000.0).ceil() as u64;
            return Some(ms.min(MAX_RETRY_AFTER_MS));
        }
    }
    None
}

fn is_retryable_http_status(status: reqwest::StatusCode) -> bool {
    matches!(
        status.as_u16(),
        408 | 429 | 500 | 502 | 503 | 504 | 520..=524
    )
}

fn is_retryable_send_error(err: &reqwest::Error) -> bool {
    if err.is_connect() || err.is_timeout() {
        return true;
    }
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("10054")
        || msg.contains("10053")
        || msg.contains("10061")
        || msg.contains("channel closed")
        || msg.contains("connection closed before message completed")
        || msg.contains("connection was forcibly closed")
        || msg.contains("broken pipe")
        || msg.contains("connection reset")
        || msg.contains("unexpected eof")
}

fn is_proxy_restarting_response(status: reqwest::StatusCode, snippet: &str) -> bool {
    if status != reqwest::StatusCode::SERVICE_UNAVAILABLE {
        return false;
    }
    let lower = snippet.to_ascii_lowercase();
    lower.contains("server_restarting") || lower.contains("server is restarting")
}

fn is_loopback_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or("");
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn is_connection_refused_error(err: &reqwest::Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("10061") || msg.contains("connection refused")
}

#[derive(Default)]
struct RetryBudgets {
    network: usize,
    incomplete: usize,
    filter: usize,
    proxy_restart_wait_ms: u64,
    proxy_restart_attempt: usize,
    saw_proxy_restart: bool,
}

impl RetryBudgets {
    fn next_proxy_restart_delay_ms(&mut self, retry_after_ms: Option<u64>) -> Option<u64> {
        if self.proxy_restart_wait_ms >= MAX_PROXY_RESTART_WAIT_MS {
            return None;
        }
        let remaining = MAX_PROXY_RESTART_WAIT_MS.saturating_sub(self.proxy_restart_wait_ms);
        let desired = retry_after_ms
            .unwrap_or(DEFAULT_PROXY_RESTART_POLL_MS)
            .clamp(MIN_PROXY_RESTART_POLL_MS, MAX_PROXY_RESTART_POLL_MS);
        let delay_ms = desired.min(remaining).max(1);
        self.proxy_restart_wait_ms = self.proxy_restart_wait_ms.saturating_add(delay_ms);
        Some(delay_ms)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub extra_content: Option<Value>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LlmImageUrl {
    pub url: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LlmContentPart {
    Text {
        text: String,
    },
    ImageUrl {
        image_url: LlmImageUrl,
        #[serde(skip)]
        source_path: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum LlmContent {
    Text(String),
    Parts(Vec<LlmContentPart>),
}

impl LlmContent {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text.as_str()),
            Self::Parts(parts) => parts.iter().find_map(|part| match part {
                LlmContentPart::Text { text } => Some(text.as_str()),
                LlmContentPart::ImageUrl { .. } => None,
            }),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LlmMessage {
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<LlmContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl LlmMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_string(),
            content: Some(LlmContent::Text(content.into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: Some(LlmContent::Text(content.into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn user_with_images(text: &str, image_data_urls: &[String]) -> Self {
        let media: Vec<(String, Option<String>)> = image_data_urls
            .iter()
            .map(|url| (url.clone(), None))
            .collect();
        Self::user_with_media(text, &media)
    }

    pub fn user_with_media(text: &str, media: &[(String, Option<String>)]) -> Self {
        if media.is_empty() {
            return Self::user(text);
        }

        let mut parts = Vec::with_capacity(media.len() + 1);
        if !text.trim().is_empty() {
            parts.push(LlmContentPart::Text {
                text: text.to_string(),
            });
        }
        for (url, source_path) in media {
            parts.push(LlmContentPart::ImageUrl {
                image_url: LlmImageUrl { url: url.clone() },
                source_path: source_path.clone(),
            });
        }

        Self {
            role: "user".to_string(),
            content: Some(LlmContent::Parts(parts)),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: Some(LlmContent::Text(content.into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: None,
        }
    }

    pub fn assistant_with_tools(content: Option<String>, calls: &[RawToolCall]) -> Self {
        let content = content
            .filter(|text| !text.is_empty())
            .map(LlmContent::Text);
        let tool_calls = calls
            .iter()
            .map(|call| {
                let mut entry = serde_json::json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.name,
                        "arguments": call.arguments,
                    }
                });
                if let Some(extra) = &call.extra_content {
                    entry["extra_content"] = extra.clone();
                }
                entry
            })
            .collect();
        Self {
            role: "assistant".to_string(),
            content,
            reasoning_content: None,
            tool_calls: Some(tool_calls),
            tool_call_id: None,
        }
    }

    pub fn with_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.reasoning_content = reasoning.filter(|text| !text.is_empty());
        self
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".to_string(),
            content: Some(LlmContent::Text(content.into())),
            reasoning_content: None,
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
        }
    }

    /// Appends transient text context onto an existing user message without mutating earlier history.
    pub fn append_text_suffix(&mut self, suffix: &str) {
        if suffix.is_empty() {
            return;
        }
        match &mut self.content {
            Some(LlmContent::Text(existing)) => {
                if !existing.is_empty() {
                    existing.push_str("\n\n");
                }
                existing.push_str(suffix);
            }
            Some(LlmContent::Parts(parts)) => {
                if let Some(LlmContentPart::Text { text }) = parts
                    .iter_mut()
                    .find(|p| matches!(p, LlmContentPart::Text { .. }))
                {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(suffix);
                } else {
                    parts.insert(
                        0,
                        LlmContentPart::Text {
                            text: suffix.to_string(),
                        },
                    );
                }
            }
            None => {
                self.content = Some(LlmContent::Text(suffix.to_string()));
            }
        }
    }

    pub fn text_content(&self) -> Option<&str> {
        self.content.as_ref().and_then(LlmContent::as_str)
    }
}

/// Fast heuristic token estimator (~1 token per 4 ASCII bytes, ~1 token per 2 non-ASCII chars, accounting for punctuation/newlines).
pub fn estimate_text_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }

    let mut ascii_bytes = 0_u64;
    let mut non_ascii_chars = 0_u64;
    let mut struct_chars = 0_u64;

    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
            if matches!(
                ch,
                '\n' | '{' | '}' | '[' | ']' | '(' | ')' | ':' | ';' | ',' | '"' | '<' | '>'
            ) {
                struct_chars += 1;
            }
        } else {
            non_ascii_chars += 1;
        }
    }

    let ascii_tokens = (ascii_bytes + (struct_chars / 2)).div_ceil(4);
    let non_ascii_tokens = non_ascii_chars.div_ceil(2);
    (ascii_tokens + non_ascii_tokens).max(1)
}

/// Formats the inline text placeholder emitted when an older image/media payload is evicted.
pub fn format_omitted_media_placeholder(source_path: Option<&str>) -> String {
    match source_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => format!(
            "[Older image/media omitted (only the latest {MAX_ACTIVE_MEDIA_ATTACHMENTS} / {MAX_ACTIVE_MEDIA_MIB} MB in base64 are kept inline): {path} — call View_Media with this path to inspect it again]"
        ),
        None => format!(
            "[Older image/media omitted (only the latest {MAX_ACTIVE_MEDIA_ATTACHMENTS} / {MAX_ACTIVE_MEDIA_MIB} MB in base64 are kept inline)]"
        ),
    }
}

/// Formats the inline text placeholder emitted when a single media attachment individually
/// exceeds the strict inline base64 budget (`MAX_ACTIVE_MEDIA_BYTES`).
pub fn format_oversized_media_placeholder(source_path: Option<&str>) -> String {
    match source_path.map(str::trim).filter(|p| !p.is_empty()) {
        Some(path) => format!(
            "[Media omitted (exceeds the {MAX_ACTIVE_MEDIA_MIB} MiB base64 / {MAX_VIEW_MEDIA_RAW_MIB} MiB raw inline limit): {path} — compress the file, trim a shorter clip, or extract key frames under {MAX_VIEW_MEDIA_RAW_MIB} MiB before calling View_Media]"
        ),
        None => format!(
            "[Media omitted (exceeds the {MAX_ACTIVE_MEDIA_MIB} MiB base64 / {MAX_VIEW_MEDIA_RAW_MIB} MiB raw inline limit) — compress the file, trim a shorter clip, or extract key frames under {MAX_VIEW_MEDIA_RAW_MIB} MiB before calling View_Media]"
        ),
    }
}

/// Selects which media entries (chronological oldest..newest) stay inline within both
/// strict `max_keep` count and `max_total_bytes` combined payload size.
///
/// - Never exceeds `max_total_bytes`, even for a single oversized file (no floor bypass).
/// - Individually oversized entries (`size > max_total_bytes`) are skipped so a legacy oversized
///   attachment in chat history cannot poison the request or evict smaller valid neighbors.
/// - Among normal-sized entries (`size <= max_total_bytes`), evicts strictly oldest-first once
///   adding an older entry would exceed `max_total_bytes` or `max_keep`.
pub fn select_recent_media_to_keep(
    sizes: &[usize],
    max_keep: usize,
    max_total_bytes: usize,
) -> Vec<bool> {
    let mut keep = vec![false; sizes.len()];
    if max_keep == 0 || max_total_bytes == 0 || sizes.is_empty() {
        return keep;
    }
    let mut kept_count = 0usize;
    let mut total_bytes = 0usize;
    for (idx, &size) in sizes.iter().enumerate().rev() {
        if kept_count >= max_keep {
            break;
        }
        if size > max_total_bytes {
            continue;
        }
        let next_bytes = total_bytes.saturating_add(size);
        if next_bytes > max_total_bytes {
            break;
        }
        keep[idx] = true;
        kept_count += 1;
        total_bytes = next_bytes;
    }
    keep
}

/// Keeps only the newest inline `ImageUrl` parts across `messages` that fit within both
/// strict `max_keep` count and `max_total_bytes` combined base64 data-URL size.
/// Evicted `ImageUrl` parts are replaced in-place with text notes preserving their filesystem paths.
pub fn prune_old_media_attachments(
    messages: &mut [LlmMessage],
    max_keep: usize,
    max_total_bytes: usize,
) -> usize {
    let mut media_sizes: Vec<usize> = Vec::new();
    for msg in messages.iter() {
        if let Some(LlmContent::Parts(parts)) = &msg.content {
            for part in parts {
                if let LlmContentPart::ImageUrl { image_url, .. } = part {
                    media_sizes.push(image_url.url.len());
                }
            }
        }
    }

    let keep_mask = select_recent_media_to_keep(&media_sizes, max_keep, max_total_bytes);
    if keep_mask.iter().all(|&keep| keep) {
        return 0;
    }
    let mut dropped = 0usize;
    let mut media_idx = 0usize;

    for msg in messages.iter_mut() {
        let Some(LlmContent::Parts(parts)) = &mut msg.content else {
            continue;
        };

        let mut msg_dropped = 0usize;
        let mut msg_remaining_images = 0usize;
        let mut new_parts: Vec<LlmContentPart> = Vec::with_capacity(parts.len());

        for part in std::mem::take(parts) {
            match part {
                LlmContentPart::ImageUrl {
                    image_url,
                    source_path,
                } => {
                    let keep = keep_mask.get(media_idx).copied().unwrap_or(false);
                    media_idx += 1;
                    if !keep {
                        dropped += 1;
                        msg_dropped += 1;
                        let note = if image_url.url.len() > max_total_bytes {
                            format_oversized_media_placeholder(source_path.as_deref())
                        } else {
                            format_omitted_media_placeholder(source_path.as_deref())
                        };
                        if let Some(LlmContentPart::Text { text }) = new_parts.last_mut() {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&note);
                        } else {
                            new_parts.push(LlmContentPart::Text { text: note });
                        }
                    } else {
                        msg_remaining_images += 1;
                        new_parts.push(LlmContentPart::ImageUrl {
                            image_url,
                            source_path,
                        });
                    }
                }
                LlmContentPart::Text { text } => {
                    if let Some(LlmContentPart::Text { text: prev }) = new_parts.last_mut() {
                        if !prev.is_empty() && !text.is_empty() {
                            prev.push('\n');
                        }
                        prev.push_str(&text);
                    } else {
                        new_parts.push(LlmContentPart::Text { text });
                    }
                }
            }
        }

        if msg_dropped == 0 {
            *parts = new_parts;
            continue;
        }

        if msg_remaining_images == 0 {
            let mut merged = String::new();
            for part in new_parts {
                if let LlmContentPart::Text { text } = part {
                    for line in text.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || trimmed.starts_with(VIEW_MEDIA_ATTACHMENT_PREFIX) {
                            continue;
                        }
                        if !merged.is_empty() {
                            merged.push('\n');
                        }
                        merged.push_str(line);
                    }
                }
            }
            msg.content = Some(LlmContent::Text(merged));
        } else {
            *parts = new_parts;
        }
    }

    dropped
}

/// Estimates total prompt tokens across all assembled LLM messages and optional tool declarations.
pub fn estimate_llm_context_tokens(messages: &[LlmMessage], tools: Option<&[Value]>) -> u64 {
    let mut total = 0_u64;

    for msg in messages {
        total = total.saturating_add(MESSAGE_OVERHEAD_TOKENS);
        total = total.saturating_add(estimate_text_tokens(&msg.role));

        if let Some(content) = &msg.content {
            match content {
                LlmContent::Text(text) => {
                    total = total.saturating_add(estimate_text_tokens(text));
                }
                LlmContent::Parts(parts) => {
                    for part in parts {
                        match part {
                            LlmContentPart::Text { text } => {
                                total = total.saturating_add(estimate_text_tokens(text));
                            }
                            LlmContentPart::ImageUrl { .. } => {
                                total = total.saturating_add(IMAGE_PART_ESTIMATED_TOKENS);
                            }
                        }
                    }
                }
            }
        }

        if let Some(reasoning) = &msg.reasoning_content {
            total = total.saturating_add(estimate_text_tokens(reasoning));
        }

        if let Some(tool_calls) = &msg.tool_calls {
            for call in tool_calls {
                total = total.saturating_add(estimate_text_tokens(&call.to_string()));
            }
        }

        if let Some(tool_call_id) = &msg.tool_call_id {
            total = total.saturating_add(estimate_text_tokens(tool_call_id));
        }
    }

    if let Some(tool_defs) = tools {
        for tool in tool_defs {
            total = total.saturating_add(estimate_text_tokens(&tool.to_string()));
        }
    }

    total
}

#[derive(Debug)]
pub enum LlmStreamEvent {
    StageEntered(StageName),
    ThinkingDelta(String),
    ContentDelta(String),
    GeneratedImage(String),
    ToolCallsReady(Vec<RawToolCall>),
    Usage(TokenUsage),
    RetryReset {
        attempt: usize,
        max_attempts: Option<usize>,
        delay_ms: u64,
        reason: String,
        detail: Option<String>,
        coalesce: bool,
    },
    Finished { stopped: bool },
    Failed(String),
}

enum FrameOutcome {
    Continue,
    Done,
    ReceiverClosed,
    RetryableError(String),
    Failed(String),
}

#[derive(Default)]
struct StreamProgress {
    active_stage: Option<StageName>,
    tool_builders: BTreeMap<usize, RawToolCallBuilder>,
    saw_done_marker: bool,
    emitted_any_payload: bool,
    emitted_thinking: bool,
    thinking_chars_total: usize,
    emitted_content: bool,
    flushed_content: bool,
    emitted_images: bool,
    last_finish_reason: Option<String>,
    last_raw_finish_reason: Option<String>,
    last_finish_message: Option<String>,
    content_preview: String,
    content_bytes_total: usize,
    pending_filter_content: String,
}

enum DoneOutcome {
    Finish,
    Retry(u64),
    Stop,
}

const GEMINI_FILTER_PREFIXES: &[&str] = &[
    "this request was blocked by gemini's filters",
    "this response was blocked by gemini's filters",
    "your request was blocked by gemini's filters",
];

const SAFETY_BLOCK_PREFIXES: &[&str] = &[
    "request was blocked due to safety",
    "response was blocked due to safety",
    "candidate was blocked due to",
];

const GENERIC_FILTER_PREFIXES: &[&str] = &[
    "content blocked by safety filters",
    "blocked by safety filters",
    "blocked by content filter",
    "blocked by content filters",
];

fn normalize_filter_candidate(trimmed: &str) -> String {
    trimmed
        .replace(['\u{2019}', '\u{2018}'], "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// Returns true while early streamed text could still turn out to be an upstream content-filter
/// stub (either already matching or matching a strict prefix of a known filter template).
/// Normal assistant text returns `false` on the first chunk so streaming stays zero-latency.
fn may_be_upstream_filter_stub_prefix(content: &str) -> bool {
    if content.len() > FILTER_STUB_MAX_BYTES {
        return false;
    }
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return true;
    }
    if detect_upstream_filter_stub(trimmed).is_some() {
        return true;
    }

    let normalized = normalize_filter_candidate(trimmed);
    let candidate = if let Some(rest) = normalized.strip_prefix('[') {
        if let Some(close_idx) = rest.find(']') {
            if close_idx <= 6 {
                rest[close_idx + 1..].trim_start()
            } else {
                normalized.as_str()
            }
        } else {
            return normalized.len() <= 8;
        }
    } else {
        normalized.as_str()
    };

    if candidate.is_empty() {
        return true;
    }

    GEMINI_FILTER_PREFIXES
        .iter()
        .chain(SAFETY_BLOCK_PREFIXES.iter())
        .chain(GENERIC_FILTER_PREFIXES.iter())
        .chain(
            [
                "the response was blocked due to",
                "this content was blocked by",
            ]
            .iter(),
        )
        .any(|prefix| prefix.starts_with(candidate) || candidate.starts_with(prefix))
}

/// Detects known upstream safety/content-filter placeholder stubs returned as HTTP 200 text.
/// Bounded by byte length and strict prefix/template rules so normal replies quoting filter
/// text never trigger false positives.
pub fn detect_upstream_filter_stub(content: &str) -> Option<&'static str> {
    let trimmed = content.trim();
    if trimmed.is_empty() || trimmed.len() > FILTER_STUB_MAX_BYTES {
        return None;
    }

    let normalized = normalize_filter_candidate(trimmed);

    if GEMINI_FILTER_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return Some("Gemini content filter");
    }

    // Matches the official Google AI Studio filter stub even if a short persona marker
    // (such as "[P]") was prepended before the upstream replaced the response.
    if normalized.contains("this request was blocked by gemini's filters")
        && (normalized.contains("aistudio.google.com/docs/troubleshooting")
            || normalized.contains("policies.google.com/terms/generative-ai"))
    {
        return Some("Gemini content filter");
    }

    if SAFETY_BLOCK_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return Some("upstream safety filter");
    }

    if normalized.starts_with("the response was blocked due to")
        && (normalized.contains("safety")
            || normalized.contains("prohibited_content")
            || normalized.contains("recitation")
            || normalized.contains("blocklist")
            || normalized.contains("content filter")
            || normalized.contains("policy"))
    {
        return Some("upstream safety filter");
    }

    if GENERIC_FILTER_PREFIXES
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return Some("upstream content filter");
    }

    if normalized.starts_with("this content was blocked by")
        && (normalized.contains("filter")
            || normalized.contains("safety")
            || normalized.contains("policy"))
    {
        return Some("upstream content filter");
    }

    None
}

fn is_content_filter_finish_reason(reason: &str) -> bool {
    matches!(
        reason.trim().to_ascii_lowercase().as_str(),
        "content_filter"
            | "safety"
            | "prohibited_content"
            | "blocklist"
            | "spii"
            | "recitation"
            | "model_armor"
            | "jailbreak"
            | "image_safety"
            | "image_prohibited_content"
            | "image_recitation"
    )
}

fn format_finish_reason_label(progress: &StreamProgress) -> Option<String> {
    match (
        progress.last_finish_reason.as_deref(),
        progress.last_raw_finish_reason.as_deref(),
    ) {
        (Some(reason), Some(raw)) if !raw.eq_ignore_ascii_case(reason) => {
            Some(format!("{reason} / google: {raw}"))
        }
        (Some(reason), _) => Some(reason.to_string()),
        (None, Some(raw)) => Some(format!("google: {raw}")),
        (None, None) => None,
    }
}

fn incomplete_step_reason(progress: &StreamProgress) -> Option<String> {
    let has_tool_calls = !progress.tool_builders.is_empty();
    let has_output = progress.emitted_content || progress.emitted_images;
    if !has_tool_calls && progress.content_bytes_total <= FILTER_STUB_MAX_BYTES {
        if let Some(label) = detect_upstream_filter_stub(&progress.content_preview) {
            return Some(format!("{UPSTREAM_FILTER_BLOCKED_PREFIX}: {label}"));
        }
    }
    if let Some(label) = format_finish_reason_label(progress) {
        let primary_lower = progress
            .last_finish_reason
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let raw_lower = progress
            .last_raw_finish_reason
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !has_tool_calls
            && (is_content_filter_finish_reason(&primary_lower)
                || is_content_filter_finish_reason(&raw_lower))
        {
            return Some(format!(
                "{UPSTREAM_FILTER_BLOCKED_PREFIX} (finish_reason: {label})"
            ));
        }
        if !has_tool_calls
            && (primary_lower.contains("malformed_function_call")
                || raw_lower.contains("malformed_function_call"))
        {
            return Some(format!(
                "Upstream returned finish_reason={label} without tool calls"
            ));
        }
        if !has_output && !has_tool_calls {
            return Some(if progress.emitted_thinking {
                format!("{THINKING_ONLY_ERROR_MSG} (finish_reason: {label})")
            } else {
                format!("{EMPTY_DONE_ERROR_MSG} (finish_reason: {label})")
            });
        }
    } else if !has_output && !has_tool_calls {
        return Some(if progress.emitted_thinking {
            THINKING_ONLY_ERROR_MSG.to_string()
        } else {
            EMPTY_DONE_ERROR_MSG.to_string()
        });
    }
    None
}

fn format_retry_delay(delay_ms: u64) -> String {
    if delay_ms >= 1000 {
        format!("{:.1}s", delay_ms as f64 / 1000.0)
    } else {
        format!("{delay_ms}ms")
    }
}

fn build_incomplete_retry_detail(
    progress: &StreamProgress,
    stub_text: &str,
    delay_ms: u64,
) -> Option<String> {
    let mut lines = Vec::new();
    let trimmed_stub = stub_text.trim();
    if !trimmed_stub.is_empty() {
        lines.push(format!("Upstream stub:\n{trimmed_stub}"));
    }
    if progress.thinking_chars_total > 0 {
        lines.push(format!(
            "Discarded {} thinking chars from failed attempt.",
            progress.thinking_chars_total
        ));
    }
    if let Some(fr) = format_finish_reason_label(progress) {
        lines.push(format!("finish_reason: {fr}"));
    }
    if let Some(msg) = progress.last_finish_message.as_deref() {
        let trimmed = msg.trim();
        if !trimmed.is_empty() {
            lines.push(format!("Google message: {trimmed}"));
        }
    }
    lines.push(format!("Retrying in {}.", format_retry_delay(delay_ms)));
    Some(lines.join("\n"))
}

async fn evaluate_done_outcome(
    budgets: &mut RetryBudgets,
    progress: &mut StreamProgress,
    url: &str,
    tx: &mpsc::Sender<LlmStreamEvent>,
) -> DoneOutcome {
    let Some(reason) = incomplete_step_reason(progress) else {
        if !flush_pending_filter_content(progress, tx).await {
            return DoneOutcome::Stop;
        }
        if let Some(finish_reason) = progress.last_finish_reason.as_deref() {
            if !matches!(
                finish_reason,
                "stop" | "tool_calls" | "end_turn" | "tool_use"
            ) {
                tracing::info!(
                    finish_reason = %finish_reason,
                    has_tool_calls = !progress.tool_builders.is_empty(),
                    emitted_content = progress.emitted_content,
                    "Upstream finished step with non-standard finish_reason"
                );
            }
        }
        return DoneOutcome::Finish;
    };

    // Capture any held-back content-filter stub for the visible retry notice before clearing.
    let captured_stub = if !progress.pending_filter_content.trim().is_empty() {
        progress.pending_filter_content.trim().to_string()
    } else {
        progress.content_preview.trim().to_string()
    };
    progress.pending_filter_content.clear();

    let is_filter_block = reason.starts_with(UPSTREAM_FILTER_BLOCKED_PREFIX);
    let (attempt_slot, max_retries) = if is_filter_block {
        (
            &mut budgets.filter,
            MAX_FILTER_BLOCK_STEP_RETRIES.min(STREAM_RETRY_DELAYS_MS.len()),
        )
    } else {
        (&mut budgets.incomplete, STREAM_RETRY_DELAYS_MS.len())
    };

    if *attempt_slot < max_retries {
        let delay_ms = STREAM_RETRY_DELAYS_MS[*attempt_slot];
        *attempt_slot += 1;
        let attempt_num = *attempt_slot;
        let detail = build_incomplete_retry_detail(progress, &captured_stub, delay_ms);
        if tx
            .send(LlmStreamEvent::RetryReset {
                attempt: attempt_num,
                max_attempts: Some(max_retries),
                delay_ms,
                reason: reason.clone(),
                detail,
                coalesce: false,
            })
            .await
            .is_err()
        {
            return DoneOutcome::Stop;
        }
        tracing::warn!(
            attempt = attempt_num,
            delay_ms = delay_ms,
            emitted_any_payload = progress.emitted_any_payload,
            emitted_thinking = progress.emitted_thinking,
            emitted_content = progress.emitted_content,
            finish_reason = ?progress.last_finish_reason,
            raw_finish_reason = ?progress.last_raw_finish_reason,
            finish_message = ?progress.last_finish_message,
            url = %url,
            reason = %reason,
            "Upstream finished step without output; retrying"
        );
        return DoneOutcome::Retry(delay_ms);
    }

    tracing::error!(
        emitted_thinking = progress.emitted_thinking,
        emitted_content = progress.emitted_content,
        finish_reason = ?progress.last_finish_reason,
        raw_finish_reason = ?progress.last_raw_finish_reason,
        finish_message = ?progress.last_finish_message,
        url = %url,
        reason = %reason,
        "Upstream finished step without output and all retries were exhausted"
    );
    let _ = tx.send(LlmStreamEvent::Failed(reason)).await;
    DoneOutcome::Stop
}

/// Validates and normalizes an upstream base URL.
pub fn normalize_base_url(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest("Base URL cannot be empty".to_string()));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(AppError::BadRequest(
            "Base URL cannot contain whitespace or newlines".to_string(),
        ));
    }

    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| {
            AppError::BadRequest("Base URL must start with http:// or https://".to_string())
        })?;

    if rest.is_empty() || rest.starts_with('/') {
        return Err(AppError::BadRequest(
            "Base URL must include a valid host".to_string(),
        ));
    }

    Ok(trimmed.trim_end_matches('/').to_string())
}

/// Builds candidate `/models` endpoint URLs in priority order.
pub fn build_models_urls(base_url: &str) -> Vec<String> {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        vec![format!("{base}/models")]
    } else {
        vec![format!("{base}/v1/models"), format!("{base}/models")]
    }
}

/// Builds the OpenAI-compatible `/chat/completions` URL.
pub fn build_completions_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/chat/completions") {
        base.to_string()
    } else if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else {
        format!("{base}/v1/chat/completions")
    }
}

/// Fetches, deduplicates, and alphabetically sorts model IDs from an upstream provider.
pub async fn fetch_models(
    http: &Client,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<String>, AppError> {
    let normalized = normalize_base_url(base_url)?;
    let candidates = build_models_urls(&normalized);
    let mut last_error: Option<AppError> = None;

    for url in candidates {
        tracing::info!(url = %url, "Fetching upstream model list");

        let resp = match http
            .get(&url)
            .bearer_auth(api_key)
            .timeout(Duration::from_secs(MODELS_TIMEOUT_SECS))
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                last_error = Some(AppError::Upstream(format!(
                    "Failed to connect to {url}: {err}"
                )));
                continue;
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            let snippet = read_error_snippet(resp, ERROR_BODY_LIMIT_BYTES).await;
            last_error = Some(AppError::Upstream(format!(
                "Upstream {url} returned HTTP {}: {}",
                status.as_u16(),
                snippet
            )));
            continue;
        }

        let body: Value = match resp.json().await {
            Ok(json) => json,
            Err(err) => {
                last_error = Some(AppError::Upstream(format!(
                    "Invalid JSON from {url}: {err}"
                )));
                continue;
            }
        };

        let Some(items) = body.get("data").and_then(Value::as_array) else {
            last_error = Some(AppError::Upstream(format!(
                "Response from {url} is missing 'data' array"
            )));
            continue;
        };

        let unique: BTreeSet<String> = items
            .iter()
            .filter_map(|item| item.get("id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(ToString::to_string)
            .collect();

        return Ok(unique.into_iter().collect());
    }

    Err(last_error.unwrap_or_else(|| AppError::Upstream("No model endpoint succeeded".to_string())))
}

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll},
};

const REQUEST_BODY_CHUNK_BYTES: usize = 64 * 1024;

struct RequestBodyStream {
    payload: Vec<u8>,
    offset: usize,
    tx: mpsc::Sender<LlmStreamEvent>,
    waiting_sent: Arc<AtomicBool>,
}

impl RequestBodyStream {
    fn new(
        payload: Vec<u8>,
        tx: mpsc::Sender<LlmStreamEvent>,
        waiting_sent: Arc<AtomicBool>,
    ) -> Self {
        Self {
            payload,
            offset: 0,
            tx,
            waiting_sent,
        }
    }
}

impl futures::Stream for RequestBodyStream {
    type Item = Result<Vec<u8>, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let len = self.payload.len();
        if self.offset >= len {
            if !self.waiting_sent.swap(true, Ordering::AcqRel) {
                let _ = self
                    .tx
                    .try_send(LlmStreamEvent::StageEntered(StageName::WaitingResponse));
            }
            return Poll::Ready(None);
        }

        let end = (self.offset + REQUEST_BODY_CHUNK_BYTES).min(len);
        let chunk = self.payload[self.offset..end].to_vec();
        self.offset = end;

        if self.offset >= len && !self.waiting_sent.swap(true, Ordering::AcqRel) {
            let _ = self
                .tx
                .try_send(LlmStreamEvent::StageEntered(StageName::WaitingResponse));
        }

        Poll::Ready(Some(Ok(chunk)))
    }
}

/// Serializes an OpenAI-compatible streaming chat completion request payload with optional tools.
pub fn build_chat_payload_with_tools(
    model: &str,
    reasoning: ReasoningLevel,
    messages: &[LlmMessage],
    tools: Option<&[Value]>,
) -> Result<Vec<u8>, String> {
    let mut payload = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    if let Some(effort) = reasoning.to_openai_effort() {
        payload["reasoning_effort"] = Value::String(effort.to_string());
    }
    if let Some(tools) = tools.filter(|t| !t.is_empty()) {
        payload["tools"] = Value::Array(tools.to_vec());
        payload["tool_choice"] = Value::String("auto".to_string());
    }
    serde_json::to_vec(&payload)
        .map_err(|err| format!("Failed to serialize chat request payload: {err}"))
}

/// Serializes an OpenAI-compatible streaming chat completion request payload.
#[allow(dead_code)]
pub fn build_chat_payload(
    model: &str,
    reasoning: ReasoningLevel,
    messages: &[LlmMessage],
) -> Result<Vec<u8>, String> {
    build_chat_payload_with_tools(model, reasoning, messages, None)
}

/// Streams an OpenAI-compatible chat completion, emitting stage transitions and deltas.
#[allow(dead_code, clippy::too_many_arguments)]
pub async fn stream_chat(
    http: Client,
    base_url: String,
    api_key: String,
    model: String,
    reasoning: ReasoningLevel,
    messages: Vec<LlmMessage>,
    cancel_rx: watch::Receiver<bool>,
    tx: mpsc::Sender<LlmStreamEvent>,
) {
    stream_chat_with_tools(
        http, base_url, api_key, model, reasoning, messages, None, cancel_rx, tx,
    )
    .await;
}

/// Streams an OpenAI-compatible chat completion with optional tool definitions.
#[allow(clippy::too_many_arguments)]
pub async fn stream_chat_with_tools(
    http: Client,
    base_url: String,
    api_key: String,
    model: String,
    reasoning: ReasoningLevel,
    messages: Vec<LlmMessage>,
    tools: Option<Vec<Value>>,
    cancel_rx: watch::Receiver<bool>,
    tx: mpsc::Sender<LlmStreamEvent>,
) {
    stream_chat_with_tools_and_session(
        http,
        base_url,
        api_key,
        model,
        reasoning,
        messages,
        tools,
        None,
        cancel_rx,
        tx,
    )
    .await;
}

/// Streams an OpenAI-compatible chat completion with optional tool definitions and sticky session header.
#[allow(clippy::too_many_arguments)]
pub async fn stream_chat_with_tools_and_session(
    http: Client,
    base_url: String,
    api_key: String,
    model: String,
    reasoning: ReasoningLevel,
    mut messages: Vec<LlmMessage>,
    tools: Option<Vec<Value>>,
    session_id: Option<String>,
    mut cancel_rx: watch::Receiver<bool>,
    tx: mpsc::Sender<LlmStreamEvent>,
) {
    if *cancel_rx.borrow() {
        let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
        return;
    }

    let pruned_media = prune_old_media_attachments(
        &mut messages,
        MAX_ACTIVE_MEDIA_ATTACHMENTS,
        MAX_ACTIVE_MEDIA_BYTES,
    );
    if pruned_media > 0 {
        tracing::info!(
            pruned_media,
            kept_limit = MAX_ACTIVE_MEDIA_ATTACHMENTS,
            kept_bytes_limit = MAX_ACTIVE_MEDIA_BYTES,
            "Pruned older inline media attachments to path references before upstream request"
        );
    }

    let normalized = match normalize_base_url(&base_url) {
        Ok(url) => url,
        Err(err) => {
            let _ = tx.send(LlmStreamEvent::Failed(err.to_string())).await;
            return;
        }
    };

    let url = build_completions_url(&normalized);
    let payload_bytes =
        match build_chat_payload_with_tools(&model, reasoning, &messages, tools.as_deref()) {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = tx.send(LlmStreamEvent::Failed(err)).await;
                return;
            }
        };

    if tx
        .send(LlmStreamEvent::StageEntered(StageName::SendingRequest))
        .await
        .is_err()
    {
        return;
    }

    tracing::info!(
        url = %url,
        model = %model,
        message_count = messages.len(),
        tool_count = tools.as_ref().map_or(0, Vec::len),
        reasoning = reasoning.as_str(),
        body_bytes = payload_bytes.len(),
        "Starting chat completion stream"
    );

    let body_len = payload_bytes.len();
    let mut budgets = RetryBudgets::default();

    loop {
        let waiting_sent = Arc::new(AtomicBool::new(false));
        let attempt_payload = payload_bytes.clone();
        let body = reqwest::Body::wrap_stream(RequestBodyStream::new(
            attempt_payload,
            tx.clone(),
            waiting_sent.clone(),
        ));

        let mut req_builder = http
            .post(&url)
            .bearer_auth(&api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::CONTENT_LENGTH, body_len);
        if let Some(sid) = session_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            req_builder = req_builder.header("X-Session-Id", sid);
        }

        let send_res = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => {
                let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
                return;
            }
            res = req_builder.body(body).send() => res,
        };

        let response = match send_res {
            Ok(resp) => resp,
            Err(err) => {
                if budgets.saw_proxy_restart
                    && is_loopback_url(&url)
                    && is_connection_refused_error(&err)
                {
                    if let Some(delay_ms) = budgets.next_proxy_restart_delay_ms(None) {
                        budgets.proxy_restart_attempt += 1;
                        let detail = format!(
                            "Waiting for local proxy restart (waited {} / {}, next check in {}).\n{err}",
                            format_retry_delay(budgets.proxy_restart_wait_ms),
                            format_retry_delay(MAX_PROXY_RESTART_WAIT_MS),
                            format_retry_delay(delay_ms),
                        );
                        if tx
                            .send(LlmStreamEvent::RetryReset {
                                attempt: budgets.proxy_restart_attempt,
                                max_attempts: None,
                                delay_ms,
                                reason: "Proxy restarting (connection refused)".to_string(),
                                detail: Some(detail),
                                coalesce: true,
                            })
                            .await
                            .is_err()
                        {
                            return;
                        }
                        tracing::warn!(
                            waited_ms = budgets.proxy_restart_wait_ms,
                            delay_ms = delay_ms,
                            error = %err,
                            url = %url,
                            "Local upstream proxy restarting (connection refused during swap); waiting"
                        );
                        if !sleep_or_cancel(&mut cancel_rx, delay_ms).await {
                            let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
                            return;
                        }
                        continue;
                    }
                }
                if budgets.network < STREAM_RETRY_DELAYS_MS.len() && is_retryable_send_error(&err) {
                    let delay_ms = STREAM_RETRY_DELAYS_MS[budgets.network];
                    budgets.network += 1;
                    let detail = format!(
                        "{err}\nRetrying in {}.",
                        format_retry_delay(delay_ms),
                    );
                    if tx
                        .send(LlmStreamEvent::RetryReset {
                            attempt: budgets.network,
                            max_attempts: Some(STREAM_RETRY_DELAYS_MS.len()),
                            delay_ms,
                            reason: "Upstream connection error".to_string(),
                            detail: Some(detail),
                            coalesce: false,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    tracing::warn!(
                        attempt = budgets.network,
                        delay_ms = delay_ms,
                        error = %err,
                        url = %url,
                        "LLM upstream unreachable or dropped during request send; retrying"
                    );
                    if !sleep_or_cancel(&mut cancel_rx, delay_ms).await {
                        let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
                        return;
                    }
                    continue;
                }

                tracing::error!(error = %err, url = %url, "Chat completion request failed");
                let _ = tx.send(LlmStreamEvent::Failed(format!("Request failed: {err}"))).await;
                return;
            }
        };

        if !response.status().is_success() {
            let status = response.status();
            let retry_after_ms = parse_retry_after_ms(response.headers());
            let snippet = read_error_snippet(response, ERROR_BODY_LIMIT_BYTES).await;
            if is_proxy_restarting_response(status, &snippet) {
                budgets.saw_proxy_restart = true;
                if let Some(delay_ms) = budgets.next_proxy_restart_delay_ms(retry_after_ms) {
                    budgets.proxy_restart_attempt += 1;
                    let detail = format!(
                        "Waiting for upstream proxy restart (waited {} / {}, next check in {}).\n{}",
                        format_retry_delay(budgets.proxy_restart_wait_ms),
                        format_retry_delay(MAX_PROXY_RESTART_WAIT_MS),
                        format_retry_delay(delay_ms),
                        snippet.trim(),
                    );
                    if tx
                        .send(LlmStreamEvent::RetryReset {
                            attempt: budgets.proxy_restart_attempt,
                            max_attempts: None,
                            delay_ms,
                            reason: format!("Proxy restarting (HTTP {})", status.as_u16()),
                            detail: Some(detail),
                            coalesce: true,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    tracing::warn!(
                        status = status.as_u16(),
                        waited_ms = budgets.proxy_restart_wait_ms,
                        delay_ms = delay_ms,
                        snippet = %snippet,
                        url = %url,
                        "Upstream proxy is restarting; waiting before retry"
                    );
                    if !sleep_or_cancel(&mut cancel_rx, delay_ms).await {
                        let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
                        return;
                    }
                    continue;
                }
            } else if budgets.network < STREAM_RETRY_DELAYS_MS.len()
                && is_retryable_http_status(status)
            {
                let base_delay_ms = STREAM_RETRY_DELAYS_MS[budgets.network];
                let delay_ms = match retry_after_ms {
                    Some(parsed_ms) if parsed_ms > 0 => parsed_ms.max(base_delay_ms),
                    _ => base_delay_ms,
                };
                budgets.network += 1;
                let reason = match status.canonical_reason() {
                    Some(text) => format!("Upstream HTTP {} ({text})", status.as_u16()),
                    None => format!("Upstream HTTP {}", status.as_u16()),
                };
                let detail = if snippet.trim().is_empty() {
                    format!("Retrying in {}.", format_retry_delay(delay_ms))
                } else {
                    format!(
                        "{}\nRetrying in {}.",
                        snippet.trim(),
                        format_retry_delay(delay_ms),
                    )
                };
                if tx
                    .send(LlmStreamEvent::RetryReset {
                        attempt: budgets.network,
                        max_attempts: Some(STREAM_RETRY_DELAYS_MS.len()),
                        delay_ms,
                        reason,
                        detail: Some(detail),
                        coalesce: false,
                    })
                    .await
                    .is_err()
                {
                    return;
                }
                tracing::warn!(
                    status = status.as_u16(),
                    attempt = budgets.network,
                    delay_ms = delay_ms,
                    snippet = %snippet,
                    url = %url,
                    "Transient upstream HTTP error on chat completion; retrying"
                );
                if !sleep_or_cancel(&mut cancel_rx, delay_ms).await {
                    let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
                    return;
                }
                continue;
            }

            let msg = format!("Upstream HTTP {}: {}", status.as_u16(), snippet);
            tracing::error!(status = status.as_u16(), url = %url, "Upstream chat completion error");
            let _ = tx.send(LlmStreamEvent::Failed(msg)).await;
            return;
        }

        if !waiting_sent.swap(true, Ordering::AcqRel)
            && tx
                .send(LlmStreamEvent::StageEntered(StageName::WaitingResponse))
                .await
                .is_err()
        {
            return;
        }

        let mut stream = response.bytes_stream();
        let mut framer = SseFramer::new();
        let mut progress = StreamProgress::default();

        let retry_delay_ms = 'stream_loop: loop {
            tokio::select! {
                biased;
                _ = wait_for_cancel(&mut cancel_rx) => {
                    let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
                    return;
                }
                next_chunk = stream.next() => {
                    match next_chunk {
                        Some(Ok(bytes)) => {
                            for frame in framer.push(&bytes) {
                                match process_frame(&frame, &mut progress, &tx).await {
                                    FrameOutcome::Continue => {}
                                    FrameOutcome::Done => {
                                        progress.saw_done_marker = true;
                                        match evaluate_done_outcome(&mut budgets, &mut progress, &url, &tx).await {
                                            DoneOutcome::Finish => {
                                                finish_stream(progress.tool_builders, &tx).await;
                                                return;
                                            }
                                            DoneOutcome::Retry(delay_ms) => break 'stream_loop delay_ms,
                                            DoneOutcome::Stop => return,
                                        }
                                    }
                                    FrameOutcome::ReceiverClosed => {
                                        return;
                                    }
                                    FrameOutcome::RetryableError(err) => {
                                        match handle_retryable_inband_error(
                                            &mut budgets,
                                            &progress,
                                            &url,
                                            err,
                                            &tx,
                                        )
                                        .await
                                        {
                                            DoneOutcome::Retry(delay_ms) => break 'stream_loop delay_ms,
                                            DoneOutcome::Finish | DoneOutcome::Stop => return,
                                        }
                                    }
                                    FrameOutcome::Failed(err) => {
                                        let _ = tx.send(LlmStreamEvent::Failed(err)).await;
                                        return;
                                    }
                                }
                            }
                        }
                        Some(Err(err)) => {
                            if budgets.network < STREAM_RETRY_DELAYS_MS.len() {
                                let delay_ms = STREAM_RETRY_DELAYS_MS[budgets.network];
                                budgets.network += 1;
                                let mut detail_lines = vec![format!("{err}")];
                                if progress.thinking_chars_total > 0 || progress.content_bytes_total > 0 {
                                    detail_lines.push(format!(
                                        "Discarded partial output ({} thinking chars, {} content bytes).",
                                        progress.thinking_chars_total,
                                        progress.content_bytes_total,
                                    ));
                                }
                                detail_lines.push(format!("Retrying in {}.", format_retry_delay(delay_ms)));
                                if tx
                                    .send(LlmStreamEvent::RetryReset {
                                        attempt: budgets.network,
                                        max_attempts: Some(STREAM_RETRY_DELAYS_MS.len()),
                                        delay_ms,
                                        reason: format!("Stream read error: {err}"),
                                        detail: Some(detail_lines.join("\n")),
                                        coalesce: false,
                                    })
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                tracing::warn!(
                                    attempt = budgets.network,
                                    delay_ms = delay_ms,
                                    emitted_any_payload = progress.emitted_any_payload,
                                    error = %err,
                                    url = %url,
                                    "Upstream SSE stream read error; retrying"
                                );
                                break delay_ms;
                            }
                            tracing::error!(error = %err, "Upstream SSE stream read error");
                            let _ = tx.send(LlmStreamEvent::Failed(format!("Stream read error: {err}"))).await;
                            return;
                        }
                        None => {
                            let mut retry_from_flush = None;
                            for frame in framer.flush() {
                                match process_frame(&frame, &mut progress, &tx).await {
                                    FrameOutcome::Continue => {}
                                    FrameOutcome::Done => {
                                        progress.saw_done_marker = true;
                                        match evaluate_done_outcome(&mut budgets, &mut progress, &url, &tx).await {
                                            DoneOutcome::Finish => {
                                                finish_stream(progress.tool_builders, &tx).await;
                                                return;
                                            }
                                            DoneOutcome::Retry(delay_ms) => {
                                                retry_from_flush = Some(delay_ms);
                                                break;
                                            }
                                            DoneOutcome::Stop => return,
                                        }
                                    }
                                    FrameOutcome::ReceiverClosed => {
                                        return;
                                    }
                                    FrameOutcome::RetryableError(err) => {
                                        match handle_retryable_inband_error(
                                            &mut budgets,
                                            &progress,
                                            &url,
                                            err,
                                            &tx,
                                        )
                                        .await
                                        {
                                            DoneOutcome::Retry(delay_ms) => {
                                                retry_from_flush = Some(delay_ms);
                                                break;
                                            }
                                            DoneOutcome::Finish | DoneOutcome::Stop => return,
                                        }
                                    }
                                    FrameOutcome::Failed(err) => {
                                        let _ = tx.send(LlmStreamEvent::Failed(err)).await;
                                        return;
                                    }
                                }
                            }
                            if let Some(delay_ms) = retry_from_flush {
                                break delay_ms;
                            }
                            if !progress.saw_done_marker {
                                if budgets.network < STREAM_RETRY_DELAYS_MS.len() {
                                    let delay_ms = STREAM_RETRY_DELAYS_MS[budgets.network];
                                    budgets.network += 1;
                                    let mut detail_lines = Vec::new();
                                    if progress.thinking_chars_total > 0 || progress.content_bytes_total > 0 {
                                        detail_lines.push(format!(
                                            "Connection closed mid-stream ({} thinking chars, {} content bytes discarded).",
                                            progress.thinking_chars_total,
                                            progress.content_bytes_total,
                                        ));
                                    } else {
                                        detail_lines.push("Upstream closed SSE stream before sending any completion payload.".to_string());
                                    }
                                    detail_lines.push(format!("Retrying in {}.", format_retry_delay(delay_ms)));
                                    if tx
                                        .send(LlmStreamEvent::RetryReset {
                                            attempt: budgets.network,
                                            max_attempts: Some(STREAM_RETRY_DELAYS_MS.len()),
                                            delay_ms,
                                            reason: "Stream ended before [DONE]".to_string(),
                                            detail: Some(detail_lines.join("\n")),
                                            coalesce: false,
                                        })
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                    tracing::warn!(
                                        attempt = budgets.network,
                                        delay_ms = delay_ms,
                                        emitted_any_payload = progress.emitted_any_payload,
                                        url = %url,
                                        "Upstream closed SSE stream before [DONE]; retrying"
                                    );
                                    break delay_ms;
                                }
                                let err_msg = if progress.emitted_any_payload || progress.emitted_content {
                                    PREMATURE_EOF_ERROR_MSG.to_string()
                                } else {
                                    EMPTY_STREAM_ERROR_MSG.to_string()
                                };
                                tracing::error!(
                                    url = %url,
                                    emitted_any_payload = progress.emitted_any_payload,
                                    "Upstream closed SSE stream before [DONE] and all retries were exhausted"
                                );
                                let _ = tx.send(LlmStreamEvent::Failed(err_msg)).await;
                                return;
                            }
                            if !flush_pending_filter_content(&mut progress, &tx).await {
                                return;
                            }
                            finish_stream(progress.tool_builders, &tx).await;
                            return;
                        }
                    }
                }
            }
        };

        if !sleep_or_cancel(&mut cancel_rx, retry_delay_ms).await {
            let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
            return;
        }
    }
}

/// Generates a concise 2-5 word chat title without capping thinking tokens.
pub async fn generate_title(
    http: &Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    user_prompt: &str,
    image_data_urls: &[String],
) -> Option<String> {
    let normalized = match normalize_base_url(base_url) {
        Ok(url) => url,
        Err(err) => {
            tracing::warn!(error = %err, "Invalid base URL for title generation");
            return None;
        }
    };

    let url = build_completions_url(&normalized);
    let sanitized_prompt = sanitize_title_input(user_prompt);
    let has_user_text = !sanitize_title_input_inner(user_prompt).is_empty();
    let user_msg = if !has_user_text && !image_data_urls.is_empty() {
        let preview_limit = image_data_urls.len().min(2);
        LlmMessage::user_with_images(
            "Generate a concise title describing the attached image(s).",
            &image_data_urls[..preview_limit],
        )
    } else {
        LlmMessage::user(&sanitized_prompt)
    };
    let payload = serde_json::json!({
        "model": model,
        "stream": false,
        "temperature": 0.2,
        "messages": [
            LlmMessage::system(
                "Generate a concise 2 to 5 word title for this chat in the same language as the user's message. Return only the title with no quotes, markdown, or trailing punctuation."
            ),
            user_msg
        ]
    });

    let resp = match http
        .post(&url)
        .bearer_auth(api_key)
        .timeout(Duration::from_secs(TITLE_TIMEOUT_SECS))
        .json(&payload)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => resp,
        Ok(resp) => {
            let status = resp.status().as_u16();
            let snippet = read_error_snippet(resp, ERROR_BODY_LIMIT_BYTES).await;
            tracing::warn!(
                status = status,
                error = %snippet,
                "Title generation returned non-2xx"
            );
            return None;
        }
        Err(err) => {
            tracing::warn!(error = %err, "Title generation request failed");
            return None;
        }
    };

    let json = match resp.json::<Value>().await {
        Ok(parsed) => parsed,
        Err(err) => {
            tracing::warn!(error = %err, "Invalid JSON in title generation response");
            return None;
        }
    };

    let raw_title = json
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    let cleaned = sanitize_generated_title(raw_title, user_prompt);
    if cleaned.is_empty() {
        tracing::warn!("Title generation returned empty content");
        None
    } else {
        Some(cleaned)
    }
}

#[derive(Default)]
struct RawToolCallBuilder {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
    extra_content: Option<Value>,
}

impl RawToolCallBuilder {
    fn apply(&mut self, delta: ToolCallDelta) {
        if self.id.is_none() {
            self.id = delta.id;
        }
        if self.name.is_none() {
            self.name = delta.name;
        }
        if let Some(args) = delta.arguments_delta {
            self.arguments.push_str(&args);
        }
        if let Some(extra) = delta.extra_content.filter(|v| !v.is_null()) {
            merge_extra_content(&mut self.extra_content, extra);
        }
    }

    fn build(self) -> RawToolCall {
        let id = self.id.filter(|s| !s.is_empty()).unwrap_or_else(|| {
            let simple = Uuid::new_v4().simple().to_string();
            format!("call_{}", &simple[..12])
        });
        RawToolCall {
            id,
            name: self.name.unwrap_or_default(),
            arguments: self.arguments,
            extra_content: self.extra_content,
        }
    }
}

fn merge_json_values(target: &mut Value, incoming: Value) {
    match (target, incoming) {
        (Value::Object(dst), Value::Object(src)) => {
            for (k, v) in src {
                if let Some(existing) = dst.get_mut(&k) {
                    merge_json_values(existing, v);
                } else {
                    dst.insert(k, v);
                }
            }
        }
        (dst, src) => {
            *dst = src;
        }
    }
}

fn merge_extra_content(slot: &mut Option<Value>, incoming: Value) {
    match slot {
        Some(existing) => merge_json_values(existing, incoming),
        None => *slot = Some(incoming),
    }
}

async fn finish_stream(
    tool_builders: BTreeMap<usize, RawToolCallBuilder>,
    tx: &mpsc::Sender<LlmStreamEvent>,
) {
    if !tool_builders.is_empty() {
        let calls: Vec<RawToolCall> = tool_builders
            .into_values()
            .map(RawToolCallBuilder::build)
            .collect();
        if tx.send(LlmStreamEvent::ToolCallsReady(calls)).await.is_err() {
            return;
        }
    }
    let _ = tx.send(LlmStreamEvent::Finished { stopped: false }).await;
}

async fn emit_content_to_sink(
    content: String,
    progress: &mut StreamProgress,
    tx: &mpsc::Sender<LlmStreamEvent>,
) -> bool {
    if content.is_empty() {
        return true;
    }
    progress.flushed_content = true;
    progress.emitted_any_payload = true;
    if progress.active_stage != Some(StageName::Streaming) {
        progress.active_stage = Some(StageName::Streaming);
        if tx
            .send(LlmStreamEvent::StageEntered(StageName::Streaming))
            .await
            .is_err()
        {
            return false;
        }
    }
    tx.send(LlmStreamEvent::ContentDelta(content)).await.is_ok()
}

async fn flush_pending_filter_content(
    progress: &mut StreamProgress,
    tx: &mpsc::Sender<LlmStreamEvent>,
) -> bool {
    if progress.pending_filter_content.is_empty() {
        return true;
    }
    let buffered = std::mem::take(&mut progress.pending_filter_content);
    emit_content_to_sink(buffered, progress, tx).await
}

async fn handle_retryable_inband_error(
    budgets: &mut RetryBudgets,
    progress: &StreamProgress,
    url: &str,
    err: String,
    tx: &mpsc::Sender<LlmStreamEvent>,
) -> DoneOutcome {
    if budgets.network < STREAM_RETRY_DELAYS_MS.len() {
        let delay_ms = STREAM_RETRY_DELAYS_MS[budgets.network];
        budgets.network += 1;
        let mut detail_lines = vec![err.clone()];
        if progress.thinking_chars_total > 0 || progress.content_bytes_total > 0 {
            detail_lines.push(format!(
                "Discarded partial output ({} thinking chars, {} content bytes).",
                progress.thinking_chars_total,
                progress.content_bytes_total,
            ));
        }
        detail_lines.push(format!("Retrying in {}.", format_retry_delay(delay_ms)));
        if tx
            .send(LlmStreamEvent::RetryReset {
                attempt: budgets.network,
                max_attempts: Some(STREAM_RETRY_DELAYS_MS.len()),
                delay_ms,
                reason: err.clone(),
                detail: Some(detail_lines.join("\n")),
                coalesce: false,
            })
            .await
            .is_err()
        {
            return DoneOutcome::Stop;
        }
        tracing::warn!(
            attempt = budgets.network,
            delay_ms = delay_ms,
            emitted_any_payload = progress.emitted_any_payload,
            emitted_thinking = progress.emitted_thinking,
            emitted_content = progress.emitted_content,
            error = %err,
            url = %url,
            "Upstream emitted retryable in-band SSE error; retrying"
        );
        return DoneOutcome::Retry(delay_ms);
    }
    tracing::error!(
        emitted_thinking = progress.emitted_thinking,
        emitted_content = progress.emitted_content,
        error = %err,
        url = %url,
        "Upstream emitted retryable in-band SSE error and all retries were exhausted"
    );
    let _ = tx.send(LlmStreamEvent::Failed(err)).await;
    DoneOutcome::Stop
}

async fn process_frame(
    frame: &str,
    progress: &mut StreamProgress,
    tx: &mpsc::Sender<LlmStreamEvent>,
) -> FrameOutcome {
    let delta = match parse_openai_chunk(frame) {
        Ok(Some(delta)) => delta,
        Ok(None) => return FrameOutcome::Done,
        Err(err) if err.retryable => return FrameOutcome::RetryableError(err.message),
        Err(err) => return FrameOutcome::Failed(err.message),
    };

    if let Some(reason) = delta.finish_reason {
        progress.last_finish_reason = Some(reason);
    }
    if let Some(raw_reason) = delta.raw_finish_reason {
        progress.last_raw_finish_reason = Some(raw_reason);
    }
    if let Some(finish_message) = delta.finish_message {
        progress.last_finish_message = Some(finish_message);
    }

    if let Some(thinking) = delta.thinking {
        progress.emitted_thinking = true;
        progress.thinking_chars_total = progress
            .thinking_chars_total
            .saturating_add(thinking.chars().count());
        progress.emitted_any_payload = true;
        if progress.active_stage != Some(StageName::Thinking) {
            progress.active_stage = Some(StageName::Thinking);
            if tx
                .send(LlmStreamEvent::StageEntered(StageName::Thinking))
                .await
                .is_err()
            {
                return FrameOutcome::ReceiverClosed;
            }
        }
        if tx
            .send(LlmStreamEvent::ThinkingDelta(thinking))
            .await
            .is_err()
        {
            return FrameOutcome::ReceiverClosed;
        }
    }

    if let Some(content) = delta.content {
        if !content.trim().is_empty() {
            progress.emitted_content = true;
        }
        progress.content_bytes_total = progress.content_bytes_total.saturating_add(content.len());
        if progress.content_preview.len() <= FILTER_STUB_MAX_BYTES {
            let remaining = (FILTER_STUB_MAX_BYTES + 1).saturating_sub(progress.content_preview.len());
            if content.len() <= remaining {
                progress.content_preview.push_str(&content);
            } else {
                let mut end = remaining;
                while end > 0 && !content.is_char_boundary(end) {
                    end -= 1;
                }
                progress.content_preview.push_str(&content[..end]);
            }
        }
        let can_hold_for_filter_check = !progress.flushed_content
            && !progress.emitted_images
            && progress.tool_builders.is_empty()
            && progress.pending_filter_content.len().saturating_add(content.len())
                <= FILTER_STUB_MAX_BYTES;
        if can_hold_for_filter_check {
            progress.pending_filter_content.push_str(&content);
            if !may_be_upstream_filter_stub_prefix(&progress.pending_filter_content)
                && !flush_pending_filter_content(progress, tx).await
            {
                return FrameOutcome::ReceiverClosed;
            }
        } else {
            if !flush_pending_filter_content(progress, tx).await {
                return FrameOutcome::ReceiverClosed;
            }
            if !emit_content_to_sink(content, progress, tx).await {
                return FrameOutcome::ReceiverClosed;
            }
        }
    }

    if !delta.images.is_empty() {
        if !flush_pending_filter_content(progress, tx).await {
            return FrameOutcome::ReceiverClosed;
        }
        progress.emitted_images = true;
        progress.emitted_any_payload = true;
        if progress.active_stage != Some(StageName::Streaming) {
            progress.active_stage = Some(StageName::Streaming);
            if tx
                .send(LlmStreamEvent::StageEntered(StageName::Streaming))
                .await
                .is_err()
            {
                return FrameOutcome::ReceiverClosed;
            }
        }
        for image_url in delta.images {
            if tx
                .send(LlmStreamEvent::GeneratedImage(image_url))
                .await
                .is_err()
            {
                return FrameOutcome::ReceiverClosed;
            }
        }
    }

    if !delta.tool_calls.is_empty() {
        if !flush_pending_filter_content(progress, tx).await {
            return FrameOutcome::ReceiverClosed;
        }
        progress.emitted_any_payload = true;
        if progress.active_stage != Some(StageName::RunningTool) {
            progress.active_stage = Some(StageName::RunningTool);
            if tx
                .send(LlmStreamEvent::StageEntered(StageName::RunningTool))
                .await
                .is_err()
            {
                return FrameOutcome::ReceiverClosed;
            }
        }
        for tc_delta in delta.tool_calls {
            progress
                .tool_builders
                .entry(tc_delta.index)
                .or_default()
                .apply(tc_delta);
        }
    }

    if let Some(usage) = delta.usage {
        if tx.send(LlmStreamEvent::Usage(usage)).await.is_err() {
            return FrameOutcome::ReceiverClosed;
        }
    }

    FrameOutcome::Continue
}

async fn sleep_or_cancel(cancel_rx: &mut watch::Receiver<bool>, delay_ms: u64) -> bool {
    tokio::select! {
        biased;
        _ = wait_for_cancel(cancel_rx) => false,
        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => true,
    }
}

async fn wait_for_cancel(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn read_error_snippet(resp: reqwest::Response, limit: usize) -> String {
    let mut collected = Vec::new();
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(bytes) => {
                let remaining = limit.saturating_sub(collected.len());
                if remaining == 0 {
                    break;
                }
                let take = bytes.len().min(remaining);
                collected.extend_from_slice(&bytes[..take]);
                if collected.len() >= limit {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let text = String::from_utf8_lossy(&collected).trim().to_string();
    if text.is_empty() {
        "Empty error body".to_string()
    } else {
        text
    }
}

fn is_base64_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '_' | '-')
}

fn has_base64_run(text: &str, min_len: usize) -> bool {
    let mut current = 0usize;
    for ch in text.chars() {
        if is_base64_char(ch) {
            current += 1;
            if current >= min_len {
                return true;
            }
        } else {
            current = 0;
        }
    }
    false
}

fn contains_data_base64(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut offset = 0usize;
    while let Some(rel) = lower[offset..].find("data:") {
        let after_data = offset + rel + 5;
        if lower[after_data..].contains(";base64,") {
            return true;
        }
        offset = after_data;
    }
    false
}

fn strip_markdown_data_images(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let Some(rel_start) = input[i..].find("![") else {
            out.push_str(&input[i..]);
            break;
        };
        let img_start = i + rel_start;
        let alt_start = img_start + 2;

        let mut matched_end: Option<usize> = None;
        if let Some(rel_close_bracket) = input[alt_start..].find(']') {
            let alt = &input[alt_start..alt_start + rel_close_bracket];
            let after_bracket = alt_start + rel_close_bracket + 1;
            if !alt.contains('\n')
                && !alt.contains('\r')
                && input[after_bracket..].starts_with('(')
            {
                let url_start = after_bracket + 1;
                let after_open = &input[url_start..];
                let trimmed_url = after_open.trim_start_matches([' ', '\t', '<']);
                if trimmed_url
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
                {
                    let candidate_end = after_open
                        .find(')')
                        .filter(|&pos| !after_open[..pos].contains('\n') && !after_open[..pos].contains('\r'));
                    let (url_slice, end_pos) = match candidate_end {
                        Some(pos) => (&after_open[..pos], url_start + pos + 1),
                        None => {
                            let ws_end = after_open
                                .find(char::is_whitespace)
                                .unwrap_or(after_open.len());
                            (&after_open[..ws_end], url_start + ws_end)
                        }
                    };
                    if url_slice.to_ascii_lowercase().contains(";base64,") {
                        matched_end = Some(end_pos);
                    }
                }
            }
        }

        if let Some(end_pos) = matched_end {
            out.push_str(&input[i..img_start]);
            out.push(' ');
            i = end_pos;
        } else {
            out.push_str(&input[i..alt_start]);
            i = alt_start;
        }
    }
    out
}

fn strip_bare_data_uri(token: &str) -> String {
    let mut current = token.to_string();
    let mut stripped_any = false;

    loop {
        let lower = current.to_ascii_lowercase();
        let Some(data_pos) = lower.find("data:") else {
            break;
        };
        let after_data = &lower[data_pos + 5..];
        let Some(b64_rel) = after_data.find(";base64,") else {
            break;
        };
        let mime = &after_data[..b64_rel];
        if mime.is_empty()
            || !mime.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'/' | b'+' | b'-' | b'.' | b'_' | b';' | b'=')
            })
        {
            break;
        }

        let payload_start = data_pos + 5 + b64_rel + ";base64,".len();
        let payload_len = current[payload_start..]
            .bytes()
            .take_while(|&b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-' | b'%')
            })
            .count();
        let payload_end = payload_start + payload_len;

        current.replace_range(data_pos..payload_end, "");
        stripped_any = true;
    }

    if stripped_any
        && current.chars().all(|c| {
            matches!(
                c,
                '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | ';' | ':'
            )
        })
    {
        return String::new();
    }

    current
}

fn sanitize_title_input_inner(raw: &str) -> String {
    let without_md_images = strip_markdown_data_images(raw);
    let mut kept: Vec<String> = Vec::new();

    for token in without_md_images.split_whitespace() {
        let cleaned = strip_bare_data_uri(token);
        if cleaned.is_empty() || has_base64_run(&cleaned, 100) {
            continue;
        }
        kept.push(cleaned);
    }

    kept.join(" ")
}

/// Strips inline base64 data-URI images, bare data-URI tokens, and long base64-like runs
/// from user text before sending it to title generation.
pub fn sanitize_title_input(raw: &str) -> String {
    let cleaned = sanitize_title_input_inner(raw);
    if cleaned.is_empty() {
        "Media request".to_string()
    } else {
        cleaned
    }
}

/// Cleans an LLM-generated chat title and falls back to the first 4-5 sanitized words
/// of the prompt (or `"Media Chat"`) if raw base64 / inline markdown image data leaked into it.
pub fn sanitize_generated_title(raw_title: &str, fallback_prompt: &str) -> String {
    let cleaned = sanitize_title(raw_title);
    let trimmed_raw = raw_title
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default()
        .trim_matches(['"', '\'', '`', '“', '”', '«', '»']);

    let leaked = contains_data_base64(raw_title)
        || contains_data_base64(&cleaned)
        || cleaned.starts_with("![")
        || trimmed_raw.starts_with("![")
        || has_base64_run(&cleaned, 40)
        || has_base64_run(trimmed_raw, 40);

    if leaked {
        let fallback_clean = sanitize_title_input_inner(fallback_prompt);
        let fallback_words: Vec<&str> = fallback_clean.split_whitespace().take(5).collect();
        if fallback_words.is_empty() {
            return "Media Chat".to_string();
        }
        let fallback_title = sanitize_title(&fallback_words.join(" "));
        if fallback_title.is_empty() {
            "Media Chat".to_string()
        } else {
            fallback_title
        }
    } else {
        cleaned
    }
}

fn sanitize_title(raw: &str) -> String {
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();

    let stripped = first_line
        .trim_start_matches(['#', '*', '-', '>', ' '])
        .trim_matches(['"', '\'', '`', '“', '”', '«', '»'])
        .trim_end_matches(['.', ',', ':', ';', '!', '?']);

    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, TITLE_MAX_CHARS)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_base_url_validates_and_trims() {
        assert_eq!(
            normalize_base_url("  https://api.openai.com/v1/  ").unwrap(),
            "https://api.openai.com/v1"
        );
        assert_eq!(
            normalize_base_url("http://localhost:11434///").unwrap(),
            "http://localhost:11434"
        );

        assert!(normalize_base_url("").is_err());
        assert!(normalize_base_url("ftp://example.com").is_err());
        assert!(normalize_base_url("api.openai.com").is_err());
        assert!(normalize_base_url("https://api.openai.com/v1\n").is_ok()); // trailing newline trimmed
        assert!(normalize_base_url("https://api.openai.com/with space").is_err());
        assert!(normalize_base_url("https://api.openai.com/\npath").is_err());
        assert!(normalize_base_url("https://").is_err());
    }

    #[test]
    fn build_models_urls_handles_v1_suffix() {
        assert_eq!(
            build_models_urls("https://api.openai.com/v1"),
            vec!["https://api.openai.com/v1/models"]
        );
        assert_eq!(
            build_models_urls("https://api.example.com"),
            vec![
                "https://api.example.com/v1/models",
                "https://api.example.com/models"
            ]
        );
    }

    #[test]
    fn build_completions_url_handles_v1_and_full_paths() {
        assert_eq!(
            build_completions_url("https://api.openai.com"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            build_completions_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/chat/completions"
        );
        assert_eq!(
            build_completions_url("https://api.openai.com/v1/chat/completions"),
            "https://api.openai.com/v1/chat/completions"
        );
    }

    #[tokio::test]
    async fn waiting_stage_starts_before_delayed_response_headers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::time::{Duration, Instant};

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = Vec::new();
            let mut chunk = [0_u8; 4096];
            let mut header_end = None;
            let mut expected_total = None;

            loop {
                let n = socket.read(&mut chunk).await.expect("read request");
                assert!(n > 0, "unexpected EOF reading request");
                req_buf.extend_from_slice(&chunk[..n]);

                if header_end.is_none() {
                    let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers_str = String::from_utf8_lossy(&req_buf[..end]);
                    let content_len = headers_str
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .expect("Content-Length header present");
                    expected_total = Some(end + content_len);
                }

                if expected_total.is_some_and(|total| req_buf.len() >= total) {
                    break;
                }
            }

            // Simulate a proxy like AGYtoAPI holding 200 OK headers until upstream responds.
            tokio::time::sleep(Duration::from_millis(250)).await;
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            let _ = socket.shutdown().await;
        });

        let http = Client::builder()
            .tcp_nodelay(true)
            .build()
            .expect("http client");
        let (tx, mut rx) = mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let messages = vec![LlmMessage::user("hello")];

        let started = Instant::now();
        tokio::spawn(stream_chat(
            http,
            format!("http://{addr}"),
            "test-key".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            messages,
            cancel_rx,
            tx,
        ));

        let mut sending_at = None;
        let mut waiting_at = None;
        let mut first_content_at = None;
        let mut saw_finished = false;

        while let Some(ev) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("stream timeout")
        {
            let elapsed = started.elapsed();
            match ev {
                LlmStreamEvent::StageEntered(StageName::SendingRequest) => {
                    sending_at = Some(elapsed);
                }
                LlmStreamEvent::StageEntered(StageName::WaitingResponse) => {
                    waiting_at = Some(elapsed);
                }
                LlmStreamEvent::ContentDelta(delta) => {
                    assert_eq!(delta, "hi");
                    first_content_at = Some(elapsed);
                }
                LlmStreamEvent::Finished { stopped } => {
                    assert!(!stopped);
                    saw_finished = true;
                    break;
                }
                LlmStreamEvent::Failed(err) => panic!("unexpected failure: {err}"),
                _ => {}
            }
        }

        server_task.await.expect("server join");
        assert!(saw_finished);
        let send_ms = sending_at.expect("SendingRequest").as_millis();
        let wait_ms = waiting_at.expect("WaitingResponse").as_millis();
        let content_ms = first_content_at.expect("ContentDelta").as_millis();
        assert!(
            wait_ms.saturating_sub(send_ms) < 120,
            "Sending swallowed proxy wait: send_ms={send_ms}, wait_ms={wait_ms}"
        );
        assert!(
            content_ms.saturating_sub(wait_ms) >= 180,
            "WaitingResponse did not capture delayed headers: wait_ms={wait_ms}, content_ms={content_ms}"
        );
    }

    #[tokio::test]
    async fn request_body_stream_emits_contiguous_chunks_without_tail_split() {
        let payload = b"{\"model\":\"test\",\"stream\":true}".to_vec();
        let (tx, mut rx) = mpsc::channel(8);
        let waiting_sent = Arc::new(AtomicBool::new(false));
        let mut body_stream = RequestBodyStream::new(payload.clone(), tx, waiting_sent);

        let first = body_stream
            .next()
            .await
            .expect("first chunk")
            .expect("ok chunk");
        assert_eq!(first, payload);
        assert!(matches!(
            rx.try_recv(),
            Ok(LlmStreamEvent::StageEntered(StageName::WaitingResponse))
        ));
        assert!(body_stream.next().await.is_none());

        let large_payload = vec![b'x'; REQUEST_BODY_CHUNK_BYTES + 128];
        let (tx2, mut rx2) = mpsc::channel(8);
        let waiting_sent2 = Arc::new(AtomicBool::new(false));
        let mut large_stream = RequestBodyStream::new(large_payload, tx2, waiting_sent2);

        let chunk1 = large_stream
            .next()
            .await
            .expect("chunk 1")
            .expect("ok chunk 1");
        assert_eq!(chunk1.len(), REQUEST_BODY_CHUNK_BYTES);
        assert!(rx2.try_recv().is_err());

        let chunk2 = large_stream
            .next()
            .await
            .expect("chunk 2")
            .expect("ok chunk 2");
        assert_eq!(chunk2.len(), 128);
        assert!(matches!(
            rx2.try_recv(),
            Ok(LlmStreamEvent::StageEntered(StageName::WaitingResponse))
        ));
        assert!(large_stream.next().await.is_none());
    }

    #[test]
    fn llm_message_constructors_and_extra_content_echo() {
        let sys = serde_json::to_value(LlmMessage::system("sys prompt")).expect("serialize");
        assert_eq!(sys, serde_json::json!({"role": "system", "content": "sys prompt"}));

        let usr = serde_json::to_value(LlmMessage::user("hi")).expect("serialize");
        assert_eq!(usr, serde_json::json!({"role": "user", "content": "hi"}));

        let usr_with_imgs = serde_json::to_value(LlmMessage::user_with_images(
            "describe",
            &["data:image/png;base64,AAA".to_string()],
        ))
        .expect("serialize multimodal");
        assert_eq!(
            usr_with_imgs,
            serde_json::json!({
                "role": "user",
                "content": [
                    { "type": "text", "text": "describe" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAA" } }
                ]
            })
        );

        let usr_imgs_only = serde_json::to_value(LlmMessage::user_with_images(
            "   ",
            &[
                "data:image/png;base64,AAA".to_string(),
                "data:image/jpeg;base64,BBB".to_string(),
            ],
        ))
        .expect("serialize images-only");
        assert_eq!(
            usr_imgs_only,
            serde_json::json!({
                "role": "user",
                "content": [
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAA" } },
                    { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,BBB" } }
                ]
            })
        );

        let asst = serde_json::to_value(LlmMessage::assistant("ok")).expect("serialize");
        assert_eq!(asst, serde_json::json!({"role": "assistant", "content": "ok"}));

        let call_with_extra = RawToolCall {
            id: "call_1".to_string(),
            name: "Read_File".to_string(),
            arguments: "{\"path\":\"a.txt\"}".to_string(),
            extra_content: Some(serde_json::json!({"google": {"thought_signature": "sig_xyz"}})),
        };
        let call_plain = RawToolCall {
            id: "call_2".to_string(),
            name: "Powershell".to_string(),
            arguments: "{\"command\":\"ls\"}".to_string(),
            extra_content: None,
        };

        let asst_tools_empty_content = serde_json::to_value(LlmMessage::assistant_with_tools(
            Some(String::new()),
            std::slice::from_ref(&call_with_extra),
        ))
        .expect("serialize");
        assert_eq!(
            asst_tools_empty_content,
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "Read_File",
                        "arguments": "{\"path\":\"a.txt\"}"
                    },
                    "extra_content": {"google": {"thought_signature": "sig_xyz"}}
                }]
            })
        );

        let asst_tools_with_text = serde_json::to_value(LlmMessage::assistant_with_tools(
            Some("Checking now".to_string()),
            &[call_plain],
        ))
        .expect("serialize");
        assert_eq!(
            asst_tools_with_text,
            serde_json::json!({
                "role": "assistant",
                "content": "Checking now",
                "tool_calls": [{
                    "id": "call_2",
                    "type": "function",
                    "function": {
                        "name": "Powershell",
                        "arguments": "{\"command\":\"ls\"}"
                    }
                }]
            })
        );

        let tool_msg =
            serde_json::to_value(LlmMessage::tool("call_1".to_string(), "file body".to_string()))
                .expect("serialize");
        assert_eq!(
            tool_msg,
            serde_json::json!({
                "role": "tool",
                "content": "file body",
                "tool_call_id": "call_1"
            })
        );
    }

    #[test]
    fn build_chat_payload_with_tools_includes_and_omits_tools() {
        let msgs = vec![LlmMessage::user("hi")];
        let without = build_chat_payload("gpt-4o", ReasoningLevel::Off, &msgs).expect("payload");
        let v_without: Value = serde_json::from_slice(&without).expect("json");
        assert!(v_without.get("tools").is_none());
        assert!(v_without.get("tool_choice").is_none());

        let empty_tools: Vec<Value> = Vec::new();
        let with_empty =
            build_chat_payload_with_tools("gpt-4o", ReasoningLevel::Off, &msgs, Some(&empty_tools))
                .expect("payload");
        let v_empty: Value = serde_json::from_slice(&with_empty).expect("json");
        assert!(v_empty.get("tools").is_none());

        let tools = vec![serde_json::json!({
            "type": "function",
            "function": { "name": "Read_File", "parameters": {"type": "object"} }
        })];
        let with_tools =
            build_chat_payload_with_tools("gpt-4o", ReasoningLevel::High, &msgs, Some(&tools))
                .expect("payload");
        let v_tools: Value = serde_json::from_slice(&with_tools).expect("json");
        assert_eq!(v_tools.get("tools"), Some(&Value::Array(tools)));
        assert_eq!(
            v_tools.get("tool_choice").and_then(Value::as_str),
            Some("auto")
        );
        assert_eq!(
            v_tools.get("reasoning_effort").and_then(Value::as_str),
            Some("high")
        );
    }

    #[tokio::test]
    async fn stream_chat_with_tools_assembles_deltas_and_preserves_extra_content() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio::time::Duration;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = Vec::new();
            let mut chunk = [0_u8; 4096];
            let mut header_end = None;
            let mut expected_total = None;

            loop {
                let n = socket.read(&mut chunk).await.expect("read request");
                assert!(n > 0);
                req_buf.extend_from_slice(&chunk[..n]);

                if header_end.is_none() {
                    let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let end = pos + 4;
                    header_end = Some(end);
                    let headers_str = String::from_utf8_lossy(&req_buf[..end]);
                    let content_len = headers_str
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .expect("Content-Length");
                    expected_total = Some(end + content_len);
                }

                if expected_total.is_some_and(|total| req_buf.len() >= total) {
                    break;
                }
            }

            let body_start = header_end.expect("header_end");
            let req_json: Value =
                serde_json::from_slice(&req_buf[body_start..]).expect("request json");
            assert_eq!(
                req_json.get("tool_choice").and_then(Value::as_str),
                Some("auto")
            );
            assert!(req_json.get("tools").and_then(Value::as_array).is_some());

            let sse_body = concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"plan\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_first\",\"function\":{\"name\":\"Read_File\",\"arguments\":\"{\\\"path\\\":\"},\"extra_content\":{\"google\":{\"thought_signature\":\"sig_gem\"}}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Cargo.toml\\\"}\"}},{\"index\":1,\"function\":{\"name\":\"Powershell\",\"arguments\":\"{\\\"command\\\":\\\"dir\\\"}\"}}]}}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            let _ = socket.shutdown().await;
        });

        let http = Client::builder()
            .tcp_nodelay(true)
            .build()
            .expect("http client");
        let (tx, mut rx) = mpsc::channel(32);
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": {"name": "Read_File", "parameters": {"type": "object"}}
        })];

        tokio::spawn(stream_chat_with_tools(
            http,
            format!("http://{addr}"),
            "key".to_string(),
            "gemini-2.5-pro".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("read Cargo.toml")],
            Some(tools),
            cancel_rx,
            tx,
        ));

        let mut events = Vec::new();
        while let Some(ev) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timeout")
        {
            let is_done = matches!(ev, LlmStreamEvent::Finished { .. });
            events.push(ev);
            if is_done {
                break;
            }
        }
        server_task.await.expect("server join");

        let ready_pos = events
            .iter()
            .position(|e| matches!(e, LlmStreamEvent::ToolCallsReady(_)))
            .expect("ToolCallsReady present");
        let finished_pos = events
            .iter()
            .position(|e| matches!(e, LlmStreamEvent::Finished { stopped: false }))
            .expect("Finished present");
        assert!(
            ready_pos < finished_pos,
            "ToolCallsReady must arrive before Finished"
        );

        let LlmStreamEvent::ToolCallsReady(calls) = &events[ready_pos] else {
            unreachable!();
        };
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_first");
        assert_eq!(calls[0].name, "Read_File");
        assert_eq!(calls[0].arguments, "{\"path\":\"Cargo.toml\"}");
        assert_eq!(
            calls[0].extra_content,
            Some(serde_json::json!({"google": {"thought_signature": "sig_gem"}}))
        );

        assert!(calls[1].id.starts_with("call_"));
        assert_eq!(calls[1].id.len(), 17);
        assert_eq!(calls[1].name, "Powershell");
        assert_eq!(calls[1].arguments, "{\"command\":\"dir\"}");
        assert_eq!(calls[1].extra_content, None);

        let echoed = LlmMessage::assistant_with_tools(None, calls);
        let echoed_json = serde_json::to_value(echoed).expect("serialize");
        assert_eq!(
            echoed_json["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "sig_gem"
        );
    }

    #[tokio::test]
    async fn tool_call_deltas_exit_streaming_into_running_tool_immediately() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut progress = StreamProgress::default();

        let frames = [
            "{\"choices\":[{\"delta\":{\"reasoning_content\":\"plan\"}}]}",
            "{\"choices\":[{\"delta\":{\"content\":\"### Plan\"}}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Write_File\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}",
            "{\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"a.py\\\"}\"}}]}}]}",
        ];

        for f in frames {
            assert!(matches!(
                process_frame(f, &mut progress, &tx).await,
                FrameOutcome::Continue
            ));
        }
        finish_stream(progress.tool_builders, &tx).await;
        drop(tx);

        let mut stages = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let LlmStreamEvent::StageEntered(s) = ev {
                stages.push(s);
            }
        }
        assert_eq!(
            stages,
            vec![
                StageName::Thinking,
                StageName::Streaming,
                StageName::RunningTool,
            ]
        );
    }

    #[tokio::test]
    async fn usage_event_emitted_from_sse_frame_and_token_estimation_works() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut progress = StreamProgress::default();

        let frames = [
            "{\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}",
            "{\"choices\":[],\"usage\":{\"prompt_tokens\":1250,\"completion_tokens\":42,\"total_tokens\":1292}}",
        ];

        for f in frames {
            assert!(matches!(
                process_frame(f, &mut progress, &tx).await,
                FrameOutcome::Continue
            ));
        }
        finish_stream(progress.tool_builders, &tx).await;
        drop(tx);

        let mut got_usage = None;
        while let Some(ev) = rx.recv().await {
            if let LlmStreamEvent::Usage(u) = ev {
                got_usage = Some(u);
            }
        }
        assert_eq!(
            got_usage,
            Some(TokenUsage {
                prompt_tokens: 1250,
                completion_tokens: 42,
                total_tokens: 1292,
            })
        );

        assert_eq!(estimate_text_tokens(""), 0);
        assert!(estimate_text_tokens("Hello world") >= 2);
        assert!(estimate_text_tokens("Привет мир") >= 4);

        let msgs = vec![
            LlmMessage::system("System instruction"),
            LlmMessage::user_with_images("Check this image", &["data:image/png;base64,AAA".to_string()]),
        ];
        let estimated = estimate_llm_context_tokens(&msgs, None);
        assert!(estimated > 1_000);
    }

    #[tokio::test]
    async fn local_proxy_retries_after_200_ok_empty_drop_and_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // Attempt 1: send 200 OK SSE headers, then drop connection with 0 SSE frames.
            {
                let (mut sock1, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock1.read(&mut buf).await;
                sock1
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .expect("write headers 1");
                let _ = sock1.flush().await;
            }

            // Attempt 2: send normal SSE response + [DONE].
            let (mut sock2, _) = listener.accept().await.expect("accept 2");
            let mut buf = [0_u8; 4096];
            let _ = sock2.read(&mut buf).await;
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"RECOVERED_OK\"}}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock2.write_all(resp.as_bytes()).await.expect("write 2");
            let _ = sock2.shutdown().await;
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(32);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut content = String::new();
        let mut failed = None;
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                _ => {}
            }
        }
        assert_eq!(failed, None);
        assert!(finished_ok);
        assert_eq!(content, "RECOVERED_OK");
    }

    #[tokio::test]
    async fn retries_429_with_retry_after_and_503_then_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // Attempt 1: 429 Too Many Requests with Retry-After: 1
            {
                let (mut sock, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let err_body = "rate limited";
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 429");
                let _ = sock.shutdown().await;
            }
            // Attempt 2: 503 Service Unavailable
            {
                let (mut sock, _) = listener.accept().await.expect("accept 2");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let err_body = "backend overloaded";
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 503");
                let _ = sock.shutdown().await;
            }
            // Attempt 3: 200 OK with [DONE]
            {
                let (mut sock, _) = listener.accept().await.expect("accept 3");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"AFTER_429_503\"}}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 200");
                let _ = sock.shutdown().await;
            }
        });

        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "1".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(1_000));
        headers.insert(reqwest::header::RETRY_AFTER, "0".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(0));
        headers.insert(reqwest::header::RETRY_AFTER, "120".parse().unwrap());
        assert_eq!(parse_retry_after_ms(&headers), Some(MAX_RETRY_AFTER_MS));

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(32);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut content = String::new();
        let mut failed = None;
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                _ => {}
            }
        }
        assert_eq!(failed, None);
        assert!(finished_ok);
        assert_eq!(content, "AFTER_429_503");
    }

    #[tokio::test]
    async fn non_retryable_401_fails_immediately_without_retries() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept 1");
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0_u8; 4096];
            let _ = sock.read(&mut buf).await;
            let err_body = "invalid api key";
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                err_body.len(),
                err_body
            );
            sock.write_all(resp.as_bytes()).await.expect("write 401");
            let _ = sock.shutdown().await;
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(32);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-bad".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let mut failed = None;
        while let Some(ev) = rx.recv().await {
            if let LlmStreamEvent::Failed(e) = ev {
                failed = Some(e);
            }
        }
        assert!(failed.as_deref().is_some_and(|e| e.contains("401")));
    }

    #[tokio::test]
    async fn mid_stream_truncation_without_done_emits_retry_reset_and_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // Attempt 1: send partial tokens, then close socket WITHOUT data: [DONE]
            {
                let (mut sock1, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock1.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"PARTIAL_GARBAGE\"}}]}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock1.write_all(resp.as_bytes()).await.expect("write 1");
                let _ = sock1.shutdown().await;
            }
            // Attempt 2: send full clean response with data: [DONE]
            {
                let (mut sock2, _) = listener.accept().await.expect("accept 2");
                let mut buf = [0_u8; 4096];
                let _ = sock2.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"CLEAN_FINAL\"}}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock2.write_all(resp.as_bytes()).await.expect("write 2");
                let _ = sock2.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(32);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut current_content = String::new();
        let mut resets = Vec::new();
        let mut failed = None;
        let mut finished_ok = false;

        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::ContentDelta(d) => current_content.push_str(&d),
                LlmStreamEvent::RetryReset {
                    attempt,
                    delay_ms,
                    reason,
                    ..
                } => {
                    resets.push((attempt, delay_ms, reason));
                    current_content.clear();
                }
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                _ => {}
            }
        }

        assert_eq!(failed, None);
        assert!(finished_ok);
        assert_eq!(resets.len(), 1);
        assert_eq!(resets[0].0, 1);
        assert_eq!(resets[0].1, 250);
        assert!(resets[0].2.contains("[DONE]"));
        assert_eq!(current_content, "CLEAN_FINAL");
    }

    #[tokio::test]
    async fn persistent_truncation_without_done_fails_after_exhausting_retries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let total_attempts = STREAM_RETRY_DELAYS_MS.len() + 1;
        let server_task = tokio::spawn(async move {
            for i in 0..total_attempts {
                let (mut sock, _) = listener.accept().await.unwrap_or_else(|_| panic!("accept {i}"));
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"TRUNCATED\"}}]}\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut reset_count = 0;
        let mut failed = None;
        let mut finished = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::RetryReset { .. } => reset_count += 1,
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { .. } => finished = true,
                _ => {}
            }
        }

        assert!(!finished, "truncated stream must never emit Finished");
        assert_eq!(reset_count, STREAM_RETRY_DELAYS_MS.len());
        assert_eq!(failed.as_deref(), Some(PREMATURE_EOF_ERROR_MSG));
    }

    #[tokio::test]
    async fn thinking_only_done_emits_retry_reset_and_recovers() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // Attempt 1: reasoning only + finish_reason=stop + [DONE]
            {
                let (mut sock1, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock1.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"GHOST_THOUGHT\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock1.write_all(resp.as_bytes()).await.expect("write 1");
                let _ = sock1.shutdown().await;
            }
            // Attempt 2: real content + [DONE]
            {
                let (mut sock2, _) = listener.accept().await.expect("accept 2");
                let mut buf = [0_u8; 4096];
                let _ = sock2.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"FINAL_ANSWER\"}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock2.write_all(resp.as_bytes()).await.expect("write 2");
                let _ = sock2.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(32);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut thinking = String::new();
        let mut content = String::new();
        let mut resets = 0usize;
        let mut failed = None;
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::ThinkingDelta(d) => thinking.push_str(&d),
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::RetryReset { .. } => {
                    resets += 1;
                    thinking.clear();
                    content.clear();
                }
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                _ => {}
            }
        }
        assert_eq!(failed, None);
        assert!(finished_ok);
        assert_eq!(resets, 1);
        assert!(thinking.is_empty());
        assert_eq!(content, "FINAL_ANSWER");
    }

    #[tokio::test]
    async fn thinking_only_done_fails_after_exhausting_retries() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let total_attempts = STREAM_RETRY_DELAYS_MS.len() + 1;
        let server_task = tokio::spawn(async move {
            for i in 0..total_attempts {
                let (mut sock, _) = listener.accept().await.unwrap_or_else(|_| panic!("accept {i}"));
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"ONLY_THOUGHT\"}}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut reset_count = 0;
        let mut failed = None;
        let mut finished = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::RetryReset { .. } => reset_count += 1,
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { .. } => finished = true,
                _ => {}
            }
        }
        assert!(!finished);
        assert_eq!(reset_count, STREAM_RETRY_DELAYS_MS.len());
        assert_eq!(failed.as_deref(), Some(THINKING_ONLY_ERROR_MSG));
    }

    #[tokio::test]
    async fn malformed_function_call_retries_and_recovers_tool_call() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // Attempt 1: preamble text + MALFORMED_FUNCTION_CALL + [DONE]
            {
                let (mut sock1, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock1.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"GHOST_TEXT\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"MALFORMED_FUNCTION_CALL\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock1.write_all(resp.as_bytes()).await.expect("write 1");
                let _ = sock1.shutdown().await;
            }
            // Attempt 2: valid tool call + [DONE]
            {
                let (mut sock2, _) = listener.accept().await.expect("accept 2");
                let mut buf = [0_u8; 4096];
                let _ = sock2.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_ok\",\"type\":\"function\",\"function\":{\"name\":\"Read_File\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"}\"}}]}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock2.write_all(resp.as_bytes()).await.expect("write 2");
                let _ = sock2.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(32);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut content = String::new();
        let mut resets = 0usize;
        let mut ready_tools = Vec::new();
        let mut failed = None;
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::RetryReset { .. } => {
                    resets += 1;
                    content.clear();
                }
                LlmStreamEvent::ToolCallsReady(calls) => ready_tools = calls,
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                _ => {}
            }
        }
        assert_eq!(failed, None);
        assert!(finished_ok);
        assert_eq!(resets, 1);
        assert!(content.is_empty());
        assert_eq!(ready_tools.len(), 1);
        assert_eq!(ready_tools[0].name, "Read_File");
    }

    #[tokio::test]
    async fn image_only_stream_is_treated_as_complete_without_retry() {
        let (tx, mut rx) = mpsc::channel(16);
        let mut progress = StreamProgress::default();

        let frame = r#"{"choices":[{"delta":{"images":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0K"}}]},"finish_reason":"stop"}]}"#;
        assert!(matches!(
            process_frame(frame, &mut progress, &tx).await,
            FrameOutcome::Continue
        ));
        assert_eq!(incomplete_step_reason(&progress), None);

        let mut stages = Vec::new();
        let mut images = Vec::new();
        drop(tx);
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::StageEntered(stage) => stages.push(stage),
                LlmStreamEvent::GeneratedImage(url) => images.push(url),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(stages, vec![StageName::Streaming]);
        assert_eq!(images, vec!["data:image/png;base64,iVBORw0K"]);
    }

    #[test]
    fn detect_upstream_filter_stub_matches_gemini_and_avoids_false_positives() {
        let exact_gemini = "This request was blocked by Gemini's filters. They can occasionally trigger by mistake on safe coding, security, or biology-related queries. Please try rephrasing your prompt. You can [send feedback](https://aistudio.google.com/docs/troubleshooting#file-bug) or read more about [our policies here](https://policies.google.com/terms/generative-ai/use-policy).";
        assert_eq!(
            detect_upstream_filter_stub(exact_gemini),
            Some("Gemini content filter")
        );

        let curly_quote = "  This request was blocked by Gemini\u{2019}s filters. Please try rephrasing your prompt.  ";
        assert_eq!(
            detect_upstream_filter_stub(curly_quote),
            Some("Gemini content filter")
        );

        let prefixed_official = format!("[P] {exact_gemini}");
        assert_eq!(
            detect_upstream_filter_stub(&prefixed_official),
            Some("Gemini content filter")
        );

        assert_eq!(
            detect_upstream_filter_stub("The response was blocked due to PROHIBITED_CONTENT."),
            Some("upstream safety filter")
        );

        // Normal replies discussing or quoting the filter string must NOT match.
        let quoted_discussion =
            "[P] Added \"This request was blocked by Gemini's filters\" to the Tasks Autopilot blacklist.";
        assert_eq!(detect_upstream_filter_stub(quoted_discussion), None);

        let long_discussion = format!("{exact_gemini}\n\n{}", "normal explanation ".repeat(60));
        assert_eq!(detect_upstream_filter_stub(&long_discussion), None);
    }

    #[tokio::test]
    async fn incomplete_step_reason_flags_gemini_filter_stub_and_content_filter_finish_reason() {
        let (tx, _rx) = mpsc::channel(16);
        let mut stub_progress = StreamProgress::default();
        let stub_frame = r#"{"choices":[{"delta":{"content":"This request was blocked by Gemini's filters. Please try rephrasing your prompt."},"finish_reason":"stop"}]}"#;
        assert!(matches!(
            process_frame(stub_frame, &mut stub_progress, &tx).await,
            FrameOutcome::Continue
        ));
        let stub_reason = incomplete_step_reason(&stub_progress).expect("stub must trigger retry/failure");
        assert!(stub_reason.starts_with(UPSTREAM_FILTER_BLOCKED_PREFIX));

        let mut cf_progress = StreamProgress::default();
        let cf_frame = r#"{"choices":[{"delta":{"content":"Partial text"},"finish_reason":"content_filter"}]}"#;
        assert!(matches!(
            process_frame(cf_frame, &mut cf_progress, &tx).await,
            FrameOutcome::Continue
        ));
        let cf_reason = incomplete_step_reason(&cf_progress).expect("content_filter finish_reason must trigger");
        assert!(cf_reason.starts_with(UPSTREAM_FILTER_BLOCKED_PREFIX));
        assert!(cf_reason.contains("content_filter"));

        let mut armor_progress = StreamProgress::default();
        let armor_frame = r#"{"choices":[{"delta":{},"finish_reason":"content_filter","raw_finish_reason":"MODEL_ARMOR","finish_message":"Blocked by Model Armor policy"}]}"#;
        assert!(matches!(
            process_frame(armor_frame, &mut armor_progress, &tx).await,
            FrameOutcome::Continue
        ));
        let armor_reason = incomplete_step_reason(&armor_progress).expect("MODEL_ARMOR must trigger");
        assert!(armor_reason.contains("content_filter / google: MODEL_ARMOR"));
        let armor_detail = build_incomplete_retry_detail(&armor_progress, "", 250).unwrap_or_default();
        assert!(armor_detail.contains("Google message: Blocked by Model Armor policy"));
    }

    #[tokio::test]
    async fn filter_stub_never_enters_streaming_and_retry_reemits_waiting_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // Attempt 1: emits thinking, then Gemini filter stub + [DONE]
            {
                let (mut sock, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"First thought\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"This request was blocked by Gemini's filters. Please try rephrasing your prompt.\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 1");
                let _ = sock.shutdown().await;
            }
            // Attempt 2: clean thinking + real answer + [DONE]
            {
                let (mut sock, _) = listener.accept().await.expect("accept 2");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Second thought\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"REAL_ANSWER\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 2");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut events_log = Vec::new();
        let mut all_content = Vec::new();
        let mut failed = None;
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::StageEntered(stage) => events_log.push(format!("stage:{stage:?}")),
                LlmStreamEvent::RetryReset { .. } => events_log.push("reset".to_string()),
                LlmStreamEvent::ContentDelta(d) => all_content.push(d),
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                _ => {}
            }
        }

        assert_eq!(failed, None);
        assert!(finished_ok);
        assert_eq!(all_content, vec!["REAL_ANSWER".to_string()]);
        let reset_idx = events_log
            .iter()
            .position(|e| e == "reset")
            .expect("RetryReset must be emitted after blocked attempt with thinking");
        assert!(
            !events_log[..reset_idx].iter().any(|e| e == "stage:Streaming"),
            "filter stub must never enter Streaming before RetryReset: {events_log:?}"
        );
        assert!(
            events_log[reset_idx + 1..]
                .iter()
                .any(|e| e == "stage:WaitingResponse"),
            "retry attempt must re-emit WaitingResponse after RetryReset: {events_log:?}"
        );
    }

    #[tokio::test]
    async fn similar_non_filter_prefix_flushes_cleanly_without_data_loss() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // Case 1: starts with prefix matching filter template, then diverges to normal text
            {
                let (mut sock, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"[A] \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"This request \"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"is completely normal.\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 1");
                let _ = sock.shutdown().await;
            }
            // Case 2: entire short answer is literally a prefix of a filter stub ("This request")
            {
                let (mut sock, _) = listener.accept().await.expect("accept 2");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"This request\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 2");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        for expected in ["[A] This request is completely normal.", "This request"] {
            let (_cancel_tx, cancel_rx) = watch::channel(false);
            let (tx, mut rx) = mpsc::channel(32);
            stream_chat_with_tools_and_session(
                http.clone(),
                format!("http://{addr}"),
                "sk-test".to_string(),
                "test-model".to_string(),
                ReasoningLevel::Off,
                vec![LlmMessage::user("hi")],
                None,
                None,
                cancel_rx,
                tx,
            )
            .await;

            let mut out = String::new();
            let mut saw_streaming = false;
            let mut finished_ok = false;
            while let Some(ev) = rx.recv().await {
                match ev {
                    LlmStreamEvent::StageEntered(StageName::Streaming) => saw_streaming = true,
                    LlmStreamEvent::ContentDelta(d) => out.push_str(&d),
                    LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                    LlmStreamEvent::Failed(e) => panic!("unexpected failure: {e}"),
                    _ => {}
                }
            }
            assert!(finished_ok);
            assert!(saw_streaming);
            assert_eq!(out, expected);
        }

        server_task.await.expect("server_task");
    }

    #[tokio::test]
    async fn proxy_restarting_503_does_not_exhaust_network_or_filter_retry_budgets() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // 6x 503 server_restarting (exceeds STREAM_RETRY_DELAYS_MS.len() == 5)
            for _ in 0..6 {
                let (mut sock, _) = listener.accept().await.expect("accept 503");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let err_body = r#"{"error":{"code":"server_restarting","message":"server is restarting to apply an update; retry shortly","type":"server_error"}}"#;
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0.05\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 503");
                let _ = sock.shutdown().await;
            }
            // Followed by 2x Gemini filter stubs (must still have full filter retry budget = 2)
            for _ in 0..2 {
                let (mut sock, _) = listener.accept().await.expect("accept stub");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"This request was blocked by Gemini's filters. Please try rephrasing.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write stub");
                let _ = sock.shutdown().await;
            }
            // Final attempt succeeds
            {
                let (mut sock, _) = listener.accept().await.expect("accept ok");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"RECOVERED_AFTER_RESTART_AND_FILTERS\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write ok");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut content = String::new();
        let mut failed = None;
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::Failed(e) => failed = Some(e),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                _ => {}
            }
        }
        assert_eq!(failed, None);
        assert!(finished_ok);
        assert_eq!(content, "RECOVERED_AFTER_RESTART_AND_FILTERS");
    }

    #[tokio::test]
    async fn persistent_proxy_restarting_503_fails_with_real_503_error_not_filter() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let err_body = r#"{"error":{"code":"server_restarting","message":"server is restarting to apply an update; retry shortly","type":"server_error"}}"#;
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(256);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.abort();

        let mut failed = None;
        let mut retry_resets = 0usize;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::RetryReset { .. } => retry_resets += 1,
                LlmStreamEvent::Failed(e) => failed = Some(e),
                _ => {}
            }
        }
        assert!(retry_resets >= 1, "expected visible RetryReset during persistent 503");
        let err = failed.expect("persistent 503 must fail once restart budget expires");
        assert!(err.contains("Upstream HTTP 503"), "got: {err}");
        assert!(err.contains("server_restarting"), "got: {err}");
        assert!(
            !err.to_ascii_lowercase().contains("content filter"),
            "proxy restart error must never be misclassified as content filter: {err}"
        );
    }

    #[test]
    fn prune_old_media_attachments_keeps_last_ten_and_preserves_paths() {
        let mut msgs = Vec::new();
        // 3 single-image user messages
        for i in 1..=3 {
            msgs.push(LlmMessage::user_with_media(
                &format!("User shot {i}"),
                &[(
                    format!("data:image/png;base64,IMG{i}"),
                    Some(format!("C:\\shots\\user_{i}.png")),
                )],
            ));
        }
        // 1 View_Media batch with 4 images (images 4, 5, 6, 7 — 4 & 5 drop, 6 & 7 stay)
        msgs.push(LlmMessage::user_with_media(
            "Attached media from View_Media: m4.png, m5.png, m6.png, m7.png",
            &(4..=7)
                .map(|i| {
                    (
                        format!("data:image/png;base64,IMG{i}"),
                        Some(format!("C:\\proj\\m{i}.png")),
                    )
                })
                .collect::<Vec<_>>(),
        ));
        // 8 more single View_Media messages (images 8..=15 — all stay)
        for i in 8..=15 {
            msgs.push(LlmMessage::user_with_media(
                &format!("Attached media from View_Media: m{i}.png"),
                &[(
                    format!("data:image/png;base64,IMG{i}"),
                    Some(format!("C:\\proj\\m{i}.png")),
                )],
            ));
        }

        let dropped = prune_old_media_attachments(
            &mut msgs,
            MAX_ACTIVE_MEDIA_ATTACHMENTS,
            MAX_ACTIVE_MEDIA_BYTES,
        );
        assert_eq!(dropped, 5);

        // First 3 user messages collapsed to plain text containing original prompt + path
        for i in 1..=3 {
            match &msgs[i - 1].content {
                Some(LlmContent::Text(text)) => {
                    assert!(text.contains(&format!("User shot {i}")));
                    assert!(text.contains(&format!("C:\\shots\\user_{i}.png")));
                }
                other => panic!("expected collapsed text for msg {i}, got {other:?}"),
            }
        }

        // Batch message #4 dropped m4 & m5, kept m6 & m7 inline
        match &msgs[3].content {
            Some(LlmContent::Parts(parts)) => {
                let urls: Vec<&str> = parts
                    .iter()
                    .filter_map(|p| match p {
                        LlmContentPart::ImageUrl { image_url, .. } => Some(image_url.url.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(urls, vec!["data:image/png;base64,IMG6", "data:image/png;base64,IMG7"]);
                let text = msgs[3].text_content().unwrap_or_default();
                assert!(text.contains("C:\\proj\\m4.png"));
                assert!(text.contains("C:\\proj\\m5.png"));
            }
            other => panic!("expected mixed Parts for batch msg, got {other:?}"),
        }

        // Total remaining inline ImageUrl parts across entire conversation == 10
        let remaining: usize = msgs
            .iter()
            .filter_map(|m| match &m.content {
                Some(LlmContent::Parts(parts)) => Some(
                    parts
                        .iter()
                        .filter(|p| matches!(p, LlmContentPart::ImageUrl { .. }))
                        .count(),
                ),
                _ => None,
            })
            .sum();
        assert_eq!(remaining, MAX_ACTIVE_MEDIA_ATTACHMENTS);

        // Calling again is a no-op
        assert_eq!(
            prune_old_media_attachments(
                &mut msgs,
                MAX_ACTIVE_MEDIA_ATTACHMENTS,
                MAX_ACTIVE_MEDIA_BYTES,
            ),
            0
        );
    }

    #[test]
    fn prune_old_media_attachments_strips_stale_view_media_prefix_when_batch_fully_evicted() {
        let mut msgs = vec![LlmMessage::user_with_media(
            "Attached media from View_Media: old1.png, old2.png",
            &[
                (
                    "data:image/png;base64,OLD1".to_string(),
                    Some("C:\\proj\\old1.png".to_string()),
                ),
                (
                    "data:image/png;base64,OLD2".to_string(),
                    Some("C:\\proj\\old2.png".to_string()),
                ),
            ],
        )];
        for i in 1..=10 {
            msgs.push(LlmMessage::user_with_media(
                &format!("Attached media from View_Media: new{i}.png"),
                &[(
                    format!("data:image/png;base64,NEW{i}"),
                    Some(format!("C:\\proj\\new{i}.png")),
                )],
            ));
        }

        let dropped = prune_old_media_attachments(
            &mut msgs,
            MAX_ACTIVE_MEDIA_ATTACHMENTS,
            MAX_ACTIVE_MEDIA_BYTES,
        );
        assert_eq!(dropped, 2);
        match &msgs[0].content {
            Some(LlmContent::Text(text)) => {
                assert!(!text.contains(VIEW_MEDIA_ATTACHMENT_PREFIX));
                assert!(text.contains("C:\\proj\\old1.png"));
                assert!(text.contains("C:\\proj\\old2.png"));
            }
            other => panic!("expected collapsed text without stale prefix, got {other:?}"),
        }
    }

    #[test]
    fn prune_old_media_attachments_enforces_24mib_base64_budget_evicting_oldest_first() {
        let make_url = |mime: &str, total_len: usize, tag: &str| {
            let prefix = format!("data:{mime};base64,{tag}");
            let pad = total_len.saturating_sub(prefix.len());
            format!("{prefix}{}", "A".repeat(pad))
        };

        // Reproduces live failure: 3 media files (<= 10) totaling ~33.9 MiB in base64.
        let mut msgs = vec![
            LlmMessage::user_with_media(
                "Attached media from View_Media: forest_showcase_voiced.mp4",
                &[(
                    make_url("video/mp4", 17_033_086, "MP4_"),
                    Some("C:\\proj\\forest_showcase_voiced.mp4".to_string()),
                )],
            ),
            LlmMessage::user_with_media(
                "Attached media from View_Media: audio_svg_master.wav",
                &[(
                    make_url("audio/wav", 10_692_394, "WAV1"),
                    Some("C:\\proj\\audio_svg_master.wav".to_string()),
                )],
            ),
            LlmMessage::user_with_media(
                "Attached media from View_Media: audio_3d_master.wav",
                &[(
                    make_url("audio/wav", 7_787_646, "WAV2"),
                    Some("C:\\proj\\audio_3d_master.wav".to_string()),
                )],
            ),
        ];

        let dropped = prune_old_media_attachments(
            &mut msgs,
            MAX_ACTIVE_MEDIA_ATTACHMENTS,
            MAX_ACTIVE_MEDIA_BYTES,
        );
        assert_eq!(dropped, 1);

        // Oldest heavy MP4 is evicted to a text link preserving its path.
        match &msgs[0].content {
            Some(LlmContent::Text(text)) => {
                assert!(!text.contains(VIEW_MEDIA_ATTACHMENT_PREFIX));
                assert!(text.contains("C:\\proj\\forest_showcase_voiced.mp4"));
                assert!(text.contains("24 MB in base64"));
            }
            other => panic!("expected collapsed text for evicted MP4, got {other:?}"),
        }

        // Both newer WAVs (~17.6 MiB total) stay inline under the 24 MiB cap.
        let mut remaining_urls = Vec::new();
        for msg in &msgs {
            if let Some(LlmContent::Parts(parts)) = &msg.content {
                for part in parts {
                    if let LlmContentPart::ImageUrl { image_url, .. } = part {
                        remaining_urls.push(image_url.url.as_str());
                    }
                }
            }
        }
        assert_eq!(remaining_urls.len(), 2);
        assert!(remaining_urls[0].starts_with("data:audio/wav;base64,WAV1"));
        assert!(remaining_urls[1].starts_with("data:audio/wav;base64,WAV2"));
        let total_kept_bytes: usize = remaining_urls.iter().map(|u| u.len()).sum();
        assert!(total_kept_bytes <= MAX_ACTIVE_MEDIA_BYTES);

        // Idempotent on second call.
        assert_eq!(
            prune_old_media_attachments(
                &mut msgs,
                MAX_ACTIVE_MEDIA_ATTACHMENTS,
                MAX_ACTIVE_MEDIA_BYTES,
            ),
            0
        );
    }

    #[test]
    fn select_recent_media_to_keep_strictly_caps_24mib_without_single_file_bypass() {
        const MIB: usize = 1024 * 1024;
        // Strict oldest-first eviction for normal-sized files: 10 MiB fits, +18 MiB exceeds 24 MiB -> keep only newest.
        assert_eq!(
            select_recent_media_to_keep(&[MIB, 18 * MIB, 10 * MIB], 10, 24 * MIB),
            vec![false, false, true]
        );
        // Exact boundary keeps both; +1 byte evicts oldest.
        assert_eq!(
            select_recent_media_to_keep(&[12 * MIB, 12 * MIB], 10, 24 * MIB),
            vec![true, true]
        );
        assert_eq!(
            select_recent_media_to_keep(&[12 * MIB, 12 * MIB + 1], 10, 24 * MIB),
            vec![false, true]
        );
        assert_eq!(
            select_recent_media_to_keep(&[24 * MIB], 10, 24 * MIB),
            vec![true]
        );
        assert_eq!(
            select_recent_media_to_keep(&[24 * MIB + 1], 10, 24 * MIB),
            vec![false]
        );
        // No single-file floor bypass: individually oversized newest file is omitted without poisoning smaller neighbors.
        assert_eq!(
            select_recent_media_to_keep(&[5 * MIB, 46 * MIB], 10, 24 * MIB),
            vec![true, false]
        );
        assert_eq!(
            select_recent_media_to_keep(&[46 * MIB], 10, 24 * MIB),
            vec![false]
        );
        // Zero limits drop everything.
        assert_eq!(
            select_recent_media_to_keep(&[MIB, MIB], 0, 24 * MIB),
            vec![false, false]
        );
        assert_eq!(
            select_recent_media_to_keep(&[MIB, MIB], 10, 0),
            vec![false, false]
        );
    }

    #[test]
    fn prune_old_media_attachments_strictly_omits_single_oversized_mp4_and_keeps_valid_neighbors() {
        let make_url = |mime: &str, total_len: usize, tag: &str| {
            let prefix = format!("data:{mime};base64,{tag}");
            let pad = total_len.saturating_sub(prefix.len());
            format!("{prefix}{}", "A".repeat(pad))
        };

        // Reproduces live stuck chat: valid PNG followed by a single 46.3 MiB base64 MP4.
        let mut msgs = vec![
            LlmMessage::user_with_media(
                "Attached media from View_Media: kf_05.png",
                &[(
                    make_url("image/png", 3_000_000, "PNG5"),
                    Some("C:\\proj\\kf_05.png".to_string()),
                )],
            ),
            LlmMessage::user_with_media(
                "Attached media from View_Media: tiktok_3d_mariana.mp4",
                &[(
                    make_url("video/mp4", 48_512_598, "BIGM"),
                    Some("C:\\proj\\tiktok_3d_mariana.mp4".to_string()),
                )],
            ),
        ];

        let dropped = prune_old_media_attachments(
            &mut msgs,
            MAX_ACTIVE_MEDIA_ATTACHMENTS,
            MAX_ACTIVE_MEDIA_BYTES,
        );
        assert_eq!(dropped, 1);

        // Smaller PNG stays inline.
        assert!(matches!(&msgs[0].content, Some(LlmContent::Parts(_))));
        // Oversized MP4 is strictly dropped to a compression/frames guidance note preserving its path.
        match &msgs[1].content {
            Some(LlmContent::Text(text)) => {
                assert!(!text.contains(VIEW_MEDIA_ATTACHMENT_PREFIX));
                assert!(text.contains("C:\\proj\\tiktok_3d_mariana.mp4"));
                assert!(text.contains("exceeds the 24 MiB base64 / 18 MiB raw inline limit"));
                assert!(text.contains("compress"));
            }
            other => panic!("expected collapsed text for oversized MP4, got {other:?}"),
        }
    }

    #[test]
    fn prune_old_media_attachments_byte_budget_partially_evicts_mixed_batch() {
        let mut msgs = vec![LlmMessage::user_with_media(
            "Attached media from View_Media: a.wav, b.wav, c.wav",
            &[
                (
                    format!("data:audio/wav;base64,A{}", "x".repeat(120)),
                    Some("C:\\proj\\a.wav".to_string()),
                ),
                (
                    format!("data:audio/wav;base64,B{}", "y".repeat(80)),
                    Some("C:\\proj\\b.wav".to_string()),
                ),
                (
                    format!("data:audio/wav;base64,C{}", "z".repeat(80)),
                    Some("C:\\proj\\c.wav".to_string()),
                ),
            ],
        )];

        // Budget of 220 bytes fits b.wav (103 B) + c.wav (103 B) = 206 B, evicting a.wav (143 B).
        let dropped = prune_old_media_attachments(&mut msgs, 10, 220);
        assert_eq!(dropped, 1);
        match &msgs[0].content {
            Some(LlmContent::Parts(parts)) => {
                let urls: Vec<&str> = parts
                    .iter()
                    .filter_map(|p| match p {
                        LlmContentPart::ImageUrl { image_url, .. } => Some(image_url.url.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(urls.len(), 2);
                assert!(urls[0].starts_with("data:audio/wav;base64,B"));
                assert!(urls[1].starts_with("data:audio/wav;base64,C"));
                let text = msgs[0].text_content().unwrap_or_default();
                assert!(text.contains("C:\\proj\\a.wav"));
            }
            other => panic!("expected mixed Parts after partial byte eviction, got {other:?}"),
        }
    }

    #[test]
    fn sanitize_title_input_strips_markdown_data_uri_images_closed_and_unclosed() {
        let payload = "ABCD".repeat(30);
        let closed = format!("Fix this layout ![screen](data:image/png;base64,{payload}) please");
        assert_eq!(sanitize_title_input(&closed), "Fix this layout please");

        let unclosed = format!("Describe ![cut](data:image/jpeg;base64,{payload}");
        assert_eq!(sanitize_title_input(&unclosed), "Describe");

        let only_image = format!("![photo](data:image/webp;base64,{payload})");
        assert_eq!(sanitize_title_input(&only_image), "Media request");
    }

    #[test]
    fn sanitize_title_input_strips_bare_data_uri_and_long_base64_tokens() {
        let payload = "QmFzZTY0".repeat(16); // 128 chars
        let bare = format!("Check data:image/png;base64,{payload} now");
        assert_eq!(sanitize_title_input(&bare), "Check now");

        let raw_b64 = format!("Analyze {} error", "XyZ9876543".repeat(12)); // 120 chars
        assert_eq!(sanitize_title_input(&raw_b64), "Analyze error");

        let normal = "   Explain   Rust   ownership   rules  ";
        assert_eq!(sanitize_title_input(normal), "Explain Rust ownership rules");
    }

    #[test]
    fn sanitize_title_generated_replaces_leaked_base64_or_markdown_image_prefix() {
        let b64_50 = "AbCdEfGhIj".repeat(5);

        // Case 1: Leaked markdown image with data URI -> uses first 5 words of sanitized prompt
        let leaked_md = format!("\"![img](data:image/png;base64,{b64_50})\"");
        let prompt = format!(
            "Help debug CSS grid alignment issue on mobile ![s](data:image/png;base64,{b64_50})"
        );
        assert_eq!(
            sanitize_generated_title(&leaked_md, &prompt),
            "Help debug CSS grid alignment"
        );

        // Case 2: Leaked bare data URI with image-only prompt -> "Media Chat"
        let leaked_bare = format!("data:image/jpeg;base64,{b64_50}");
        let empty_after_strip = format!("![pic](data:image/jpeg;base64,{b64_50})");
        assert_eq!(
            sanitize_generated_title(&leaked_bare, &empty_after_strip),
            "Media Chat"
        );

        // Case 3: Leaked raw base64 token >= 40 chars
        let leaked_token = format!("Image {b64_50}");
        assert_eq!(
            sanitize_generated_title(&leaked_token, "Fix login button color"),
            "Fix login button color"
        );

        // Case 4: Clean title passes through with quotes/punctuation trimmed
        assert_eq!(
            sanitize_generated_title("\"Rust Async Stream Fix!\"", "some prompt"),
            "Rust Async Stream Fix"
        );
    }

    #[tokio::test]
    async fn zero_payload_filter_stub_emits_visible_retry_reset_with_stub_detail() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let stub_text = "This request was blocked by Gemini's filters. Please try rephrasing.";
        let server_task = tokio::spawn(async move {
            // Attempt 1: zero thinking, immediate Gemini filter stub + [DONE]
            {
                let (mut sock, _) = listener.accept().await.expect("accept 1");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{stub_text}\"}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 1");
                let _ = sock.shutdown().await;
            }
            // Attempt 2: clean final answer
            {
                let (mut sock, _) = listener.accept().await.expect("accept 2");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"CLEAN_AFTER_STUB\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 2");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut resets = Vec::new();
        let mut content = String::new();
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::RetryReset {
                    attempt,
                    max_attempts,
                    reason,
                    detail,
                    coalesce,
                    ..
                } => resets.push((attempt, max_attempts, reason, detail, coalesce)),
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                LlmStreamEvent::Failed(e) => panic!("unexpected failure: {e}"),
                _ => {}
            }
        }

        assert!(finished_ok);
        assert_eq!(content, "CLEAN_AFTER_STUB");
        assert_eq!(resets.len(), 1, "zero-payload filter stub must emit RetryReset");
        assert_eq!(resets[0].0, 1);
        assert_eq!(resets[0].1, Some(MAX_FILTER_BLOCK_STEP_RETRIES));
        assert!(resets[0].2.contains("Gemini content filter"));
        let detail = resets[0].3.as_deref().unwrap_or("");
        assert!(
            detail.contains(stub_text),
            "retry detail must capture exact upstream stub text, got: {detail}"
        );
        assert!(!resets[0].4);
    }

    #[tokio::test]
    async fn http_429_and_proxy_restart_503_emit_visible_retry_reset_events() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");

        let server_task = tokio::spawn(async move {
            // 1: HTTP 429 rate limit
            {
                let (mut sock, _) = listener.accept().await.expect("accept 429");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let err_body = r#"{"error":{"message":"rate limit hit"}}"#;
                let resp = format!(
                    "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 429");
                let _ = sock.shutdown().await;
            }
            // 2: HTTP 503 server_restarting
            {
                let (mut sock, _) = listener.accept().await.expect("accept 503");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let err_body = r#"{"error":{"code":"server_restarting","message":"updating binary"}}"#;
                let resp = format!(
                    "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0.05\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err_body.len(),
                    err_body
                );
                sock.write_all(resp.as_bytes()).await.expect("write 503");
                let _ = sock.shutdown().await;
            }
            // 3: 200 OK
            {
                let (mut sock, _) = listener.accept().await.expect("accept ok");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"HTTP_RETRIES_VISIBLE_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write ok");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut resets = Vec::new();
        let mut content = String::new();
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::RetryReset {
                    attempt,
                    max_attempts,
                    reason,
                    detail,
                    coalesce,
                    ..
                } => resets.push((attempt, max_attempts, reason, detail, coalesce)),
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                LlmStreamEvent::Failed(e) => panic!("unexpected failure: {e}"),
                _ => {}
            }
        }

        assert!(finished_ok);
        assert_eq!(content, "HTTP_RETRIES_VISIBLE_OK");
        assert_eq!(resets.len(), 2, "expected visible RetryReset for both 429 and 503");
        assert_eq!(resets[0].0, 1);
        assert_eq!(resets[0].1, Some(STREAM_RETRY_DELAYS_MS.len()));
        assert!(resets[0].2.contains("429"));
        assert!(resets[0].3.as_deref().unwrap_or("").contains("rate limit hit"));
        assert!(!resets[0].4);

        assert_eq!(resets[1].0, 1);
        assert_eq!(resets[1].1, None);
        assert!(resets[1].2.contains("Proxy restarting"));
        assert!(resets[1].4, "proxy restart polls should coalesce");
    }

    #[tokio::test]
    async fn retryable_inband_sse_error_after_thinking_retries_and_succeeds() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server_task = tokio::spawn(async move {
            // 1: Streams reasoning_content then emits retryable server_error / upstream_error
            {
                let (mut sock, _) = listener.accept().await.expect("accept attempt 1");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Deep thinking...\"},\"finish_reason\":null}]}\n\n",
                    "data: {\"error\":{\"type\":\"server_error\",\"code\":\"upstream_error\",\"message\":\"incomplete response from Gemini Web: 16 thought chars emitted without response text\"}}\n\n",
                    "data: [DONE]\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write attempt 1");
                let _ = sock.shutdown().await;
            }
            // 2: Succeeds cleanly
            {
                let (mut sock, _) = listener.accept().await.expect("accept attempt 2");
                let mut buf = [0_u8; 4096];
                let _ = sock.read(&mut buf).await;
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"INBAND_RETRY_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.expect("write attempt 2");
                let _ = sock.shutdown().await;
            }
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut resets = Vec::new();
        let mut content = String::new();
        let mut finished_ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::RetryReset { reason, detail, .. } => resets.push((reason, detail)),
                LlmStreamEvent::ContentDelta(d) => content.push_str(&d),
                LlmStreamEvent::Finished { stopped: false } => finished_ok = true,
                LlmStreamEvent::Failed(e) => panic!("unexpected failure: {e}"),
                _ => {}
            }
        }

        assert!(finished_ok);
        assert_eq!(content, "INBAND_RETRY_OK");
        assert_eq!(resets.len(), 1);
        assert!(resets[0].0.contains("incomplete response from Gemini Web"));
        assert!(resets[0]
            .1
            .as_deref()
            .unwrap_or("")
            .contains("16 thinking chars"));
    }

    #[tokio::test]
    async fn non_retryable_inband_sse_error_fails_immediately() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");

        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut buf = [0_u8; 4096];
            let _ = sock.read(&mut buf).await;
            let body = "data: {\"error\":{\"type\":\"invalid_request_error\",\"code\":\"invalid_request_error\",\"message\":\"bad request\"}}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.expect("write");
            let _ = sock.shutdown().await;
        });

        let http = Client::builder().no_proxy().build().expect("http");
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (tx, mut rx) = mpsc::channel(64);

        stream_chat_with_tools_and_session(
            http,
            format!("http://{addr}"),
            "sk-test".to_string(),
            "test-model".to_string(),
            ReasoningLevel::Off,
            vec![LlmMessage::user("hi")],
            None,
            None,
            cancel_rx,
            tx,
        )
        .await;

        server_task.await.expect("server_task");

        let mut failed_msg = None;
        let mut retry_count = 0;
        while let Some(ev) = rx.recv().await {
            match ev {
                LlmStreamEvent::RetryReset { .. } => retry_count += 1,
                LlmStreamEvent::Failed(e) => failed_msg = Some(e),
                _ => {}
            }
        }
        assert_eq!(retry_count, 0);
        assert_eq!(failed_msg.as_deref(), Some("bad request"));
    }
}
