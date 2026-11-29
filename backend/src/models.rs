use serde::{Deserialize, Serialize};

/// Default context window limit in tokens for context usage and auto-compaction calculations.
pub const CONTEXT_WINDOW_LIMIT_TOKENS: u64 = 256_000;
/// Hard token ceiling where autonomous compaction is triggered automatically before overflowing.
pub const AUTO_COMPACT_HARD_LIMIT_TOKENS: u64 = 250_000;

/// Reasoning effort level persisted on chats and forwarded to OpenAI-compatible backends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningLevel {
    #[default]
    Off,
    Low,
    Medium,
    High,
}

impl ReasoningLevel {
    /// Returns the database string representation of the reasoning level.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Parses a reasoning level from its stored database string, defaulting to `Off`.
    pub fn from_db(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            _ => Self::Off,
        }
    }

    /// Maps the reasoning level to OpenAI `reasoning_effort`, or `None` when disabled.
    pub fn to_openai_effort(self) -> Option<&'static str> {
        match self {
            Self::Off => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
        }
    }
}

/// Access mode persisted on chats controlling whether mutating tools/commands are permitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    #[default]
    All,
    ReadOnly,
}

impl AccessMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::All => "all",
            Self::ReadOnly => "read_only",
        }
    }

    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "read_only" | "readonly" | "read-only" => Self::ReadOnly,
            _ => Self::All,
        }
    }

    pub fn is_read_only(&self) -> bool {
        matches!(self, Self::ReadOnly)
    }
}

/// User decision for a pending tool approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

impl ApprovalDecision {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Deny => "deny",
        }
    }
}

/// Details of a pending tool execution awaiting explicit user approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalInfo {
    pub chat_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub action: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default)]
    pub detached: bool,
    #[serde(default)]
    pub wake_on_exit: bool,
}

/// Ordered pipeline stage names tracked during an assistant turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageName {
    BuildingPrompt,
    SendingRequest,
    WaitingResponse,
    Thinking,
    RunningTool,
    Streaming,
    #[serde(rename = "compacting")]
    Compacting,
}

impl StageName {
    /// Returns the human-readable UI label for the stage.
    pub fn label(&self) -> &'static str {
        match self {
            Self::BuildingPrompt => "Building prompt",
            Self::SendingRequest => "Sending request",
            Self::WaitingResponse => "Waiting for response",
            Self::Thinking => "Thinking",
            Self::RunningTool => "Running tool",
            Self::Streaming => "Streaming",
            Self::Compacting => "Compacting",
        }
    }
}

/// Duration recorded for a single turn execution stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageTiming {
    pub stage: StageName,
    pub label: String,
    pub duration_ms: u64,
}

/// Aggregated stage durations and total turn duration for an assistant response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnTimings {
    pub stages: Vec<StageTiming>,
    pub total_ms: u64,
}

/// Ordered content block produced during an assistant turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnBlock {
    Thinking {
        content: String,
    },
    Content {
        content: String,
    },
    ToolCall {
        id: String,
        name: String,
        summary: String,
        arguments: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extra_content: Option<serde_json::Value>,
        #[serde(default)]
        result: Option<String>,
        #[serde(default)]
        is_error: bool,
        #[serde(default)]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<Box<MessageImageDto>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<MessageImageDto>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<bool>,
    },
    Wakeup {
        wakeup_source: String,
        content: String,
    },
    Retry {
        attempt: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_attempts: Option<usize>,
        delay_ms: u64,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
}

/// Appends a retry notice block, coalescing consecutive status ticks (such as proxy restart polls)
/// into a single updating entry so long restarts do not spam the timeline.
pub fn push_turn_retry_block(
    blocks: &mut Vec<TurnBlock>,
    attempt: usize,
    max_attempts: Option<usize>,
    delay_ms: u64,
    reason: String,
    detail: Option<String>,
    coalesce: bool,
) {
    if coalesce {
        if let Some(TurnBlock::Retry {
            attempt: prev_attempt,
            max_attempts: prev_max,
            delay_ms: prev_delay,
            reason: prev_reason,
            detail: prev_detail,
        }) = blocks.last_mut()
        {
            if prev_max.is_none() && max_attempts.is_none() {
                *prev_attempt = attempt;
                *prev_delay = delay_ms;
                *prev_reason = reason;
                *prev_detail = detail;
                return;
            }
        }
    }
    blocks.push(TurnBlock::Retry {
        attempt,
        max_attempts,
        delay_ms,
        reason,
        detail,
    });
}

/// Appends a thinking or content text delta into chronological turn blocks, merging matching adjacent blocks.
pub fn append_turn_text_block(blocks: &mut Vec<TurnBlock>, is_thinking: bool, delta: &str) {
    if delta.is_empty() {
        return;
    }
    if is_thinking {
        if let Some(TurnBlock::Thinking { content }) = blocks.last_mut() {
            content.push_str(delta);
            return;
        }
        blocks.push(TurnBlock::Thinking {
            content: delta.to_string(),
        });
    } else {
        if let Some(TurnBlock::Content { content }) = blocks.last_mut() {
            content.push_str(delta);
            return;
        }
        blocks.push(TurnBlock::Content {
            content: delta.to_string(),
        });
    }
}

/// Summary of a single file changed during an assistant turn.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileChangeDto {
    pub path: String,
    pub change_kind: String,
    pub added_lines: i64,
    pub removed_lines: i64,
    pub is_binary: bool,
}

/// Response payload for `GET /api/files/read` used by the in-app file viewer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileReadResponse {
    pub path: String,
    pub file_name: String,
    pub directory: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    pub size_bytes: u64,
    pub line_count: usize,
    pub language: String,
    pub is_markdown: bool,
    #[serde(default)]
    pub is_html: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// In-memory snapshot of an actively generating assistant turn for reconnect and reload hydration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveTurnSnapshot {
    pub chat_id: String,
    pub run_id: String,
    pub last_seq: u64,
    #[serde(skip)]
    pub after_seq: Option<i64>,
    #[serde(skip)]
    pub checkpoint_message_id: Option<String>,
    pub active_stage: StageName,
    pub completed_stages: Vec<StageTiming>,
    pub stage_elapsed_ms: u64,
    pub total_elapsed_ms: u64,
    pub thinking: String,
    pub content: String,
    pub blocks: Vec<TurnBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<FileChangeDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_approvals: Vec<PendingApprovalInfo>,
}

/// Raw provider database row including the unmasked API key.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ProviderRecord {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key: String,
    pub created_at: String,
}

/// Public provider representation returned by API endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderDto {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub api_key_masked: String,
    pub has_api_key: bool,
    pub selected_models: Vec<String>,
    pub created_at: String,
}

/// Request payload for creating a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateProviderRequest {
    pub name: String,
    pub base_url: String,
    pub api_key: String,
}

/// Request payload for partially updating a provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateProviderRequest {
    pub name: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
}

/// Request payload for replacing a provider's selected models list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateProviderModelsRequest {
    pub selected_models: Vec<String>,
}

/// Registered local project workspace returned by API endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectDto {
    pub id: String,
    pub name: String,
    pub path: String,
    pub created_at: String,
}

/// Request payload for registering a project workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateProjectRequest {
    pub path: String,
    pub name: Option<String>,
}

/// Request payload for renaming an existing project workspace.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateProjectRequest {
    pub name: String,
}

fn default_true() -> bool {
    true
}

/// Per-chat or per-subagent rule overrides layered on top of a rule profile.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuleOverrides {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

impl RuleOverrides {
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.exclude.is_empty()
    }
}

/// Chat metadata summary returned in list and detail responses (covers root chats, side chats, and subagents).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSummary {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub project_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: String,
    pub reasoning: ReasoningLevel,
    #[serde(default)]
    pub access_mode: AccessMode,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub agent_role: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub can_spawn: bool,
    #[serde(default = "default_true")]
    pub can_create_chat: bool,
    #[serde(default = "default_true")]
    pub include_rules: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_overrides: Option<RuleOverrides>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub denied_tools: Option<Vec<String>>,
    #[serde(default)]
    pub enabled_mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_on_root_seq: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawned_on_tool_call_id: Option<String>,
    #[serde(default)]
    pub is_side_chat: bool,
    #[serde(default)]
    pub auto_delete_on_finish: bool,
    #[serde(default)]
    pub no_tools: bool,
    #[serde(default)]
    pub context_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ChatSummary {
    /// Returns true only for top-level main chats (excludes both subagents and `/btw` side chats).
    pub fn is_root_chat(&self) -> bool {
        self.parent_chat_id.is_none() && !self.is_side_chat
    }

    /// Returns a compact 8-character identifier prefix for cross-chat agent addressing.
    pub fn short_id(&self) -> &str {
        &self.id[..self.id.len().min(8)]
    }

    /// Returns the configured context window limit in tokens for this chat.
    pub fn context_window(&self) -> u64 {
        CONTEXT_WINDOW_LIMIT_TOKENS
    }
}

/// Request payload for branching a new parallel `/btw` side chat from an existing chat's context snapshot.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateSideChatRequest {
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<ReasoningLevel>,
    #[serde(default)]
    pub access_mode: Option<AccessMode>,
}

/// Inter-agent communication record linking two agents inside a root chat swarm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMessageDto {
    pub id: String,
    pub root_chat_id: String,
    pub sender_chat_id: String,
    pub sender_name: String,
    pub recipient_chat_id: String,
    pub recipient_name: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_root_seq: Option<i64>,
    pub created_at: String,
}

/// Complete subagent graph topology, side chats, and message edges for a root chat session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentSwarmResponse {
    pub root_chat_id: String,
    pub subagents: Vec<ChatSummary>,
    #[serde(default)]
    pub side_chats: Vec<ChatSummary>,
    pub messages: Vec<AgentMessageDto>,
}

/// Request payload for creating a new chat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateChatRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    #[serde(default)]
    pub access_mode: Option<AccessMode>,
    #[serde(default)]
    pub rule_profile: Option<String>,
    #[serde(default)]
    pub rule_overrides: Option<RuleOverrides>,
}

/// Request payload for updating chat settings or title.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateChatRequest {
    pub title: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    #[serde(default)]
    pub access_mode: Option<AccessMode>,
    #[serde(default)]
    pub pinned: Option<bool>,
    #[serde(default)]
    pub rule_profile: Option<String>,
    #[serde(default)]
    pub rule_overrides: Option<RuleOverrides>,
}

/// Ordered inline segment within a user prompt (plain text or quoted excerpt).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageSegment {
    Text { text: String },
    Quote { text: String },
}

const TITLE_QUOTE_PREVIEW_CHARS: usize = 120;

fn needs_space_before_quote_marker(prev_char: char) -> bool {
    !prev_char.is_whitespace() && !matches!(prev_char, '(' | '[' | '{' | '"' | '\'' | '«')
}

fn needs_space_after_quote_marker(next_char: char) -> bool {
    !next_char.is_whitespace()
        && !matches!(
            next_char,
            '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '"' | '\'' | '»'
        )
}

/// Normalizes inline user prompt segments by collapsing CRLF, merging adjacent text,
/// dropping blank quotes, and trimming outer whitespace while keeping internal spacing.
pub fn normalize_message_segments(segments: &[MessageSegment]) -> Vec<MessageSegment> {
    let mut merged: Vec<MessageSegment> = Vec::with_capacity(segments.len());

    for seg in segments {
        match seg {
            MessageSegment::Text { text } => {
                let normalized = text.replace("\r\n", "\n");
                if normalized.is_empty() {
                    continue;
                }
                if let Some(MessageSegment::Text { text: prev }) = merged.last_mut() {
                    prev.push_str(&normalized);
                } else {
                    merged.push(MessageSegment::Text { text: normalized });
                }
            }
            MessageSegment::Quote { text } => {
                let normalized = text.replace("\r\n", "\n");
                let trimmed = normalized.trim();
                if trimmed.is_empty() {
                    continue;
                }
                merged.push(MessageSegment::Quote {
                    text: trimmed.to_string(),
                });
            }
        }
    }

    while let Some(MessageSegment::Text { text }) = merged.first_mut() {
        let trimmed = text.trim_start().to_string();
        if trimmed.is_empty() {
            merged.remove(0);
        } else {
            *text = trimmed;
            break;
        }
    }

    while let Some(MessageSegment::Text { text }) = merged.last_mut() {
        let trimmed = text.trim_end().to_string();
        if trimmed.is_empty() {
            merged.pop();
        } else {
            *text = trimmed;
            break;
        }
    }

    merged
}

/// Returns `true` when `segments` contains at least one non-empty quoted excerpt.
pub fn has_quote_segments(segments: &[MessageSegment]) -> bool {
    segments
        .iter()
        .any(|seg| matches!(seg, MessageSegment::Quote { text } if !text.trim().is_empty()))
}

/// Formats inline text and quoted excerpts into a clear prompt string for LLM context.
pub fn format_segments_for_llm(segments: &[MessageSegment]) -> String {
    let normalized = normalize_message_segments(segments);
    let mut inline = String::new();
    let mut quotes: Vec<String> = Vec::new();
    let mut ended_with_quote = false;

    for seg in normalized {
        match seg {
            MessageSegment::Text { text } => {
                if ended_with_quote {
                    if let Some(first_ch) = text.chars().next() {
                        if needs_space_after_quote_marker(first_ch) {
                            inline.push(' ');
                        }
                    }
                }
                inline.push_str(&text);
                ended_with_quote = false;
            }
            MessageSegment::Quote { text } => {
                if let Some(last_ch) = inline.chars().last() {
                    if needs_space_before_quote_marker(last_ch) {
                        inline.push(' ');
                    }
                }
                quotes.push(text);
                inline.push_str(&format!("[Quote #{}]", quotes.len()));
                ended_with_quote = true;
            }
        }
    }

    let body = inline.trim().to_string();
    if quotes.is_empty() {
        return body;
    }

    let mut out = body;
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("Referenced quotes:\n");
    for (idx, quote) in quotes.iter().enumerate() {
        if idx > 0 {
            out.push_str("\n\n");
        }
        out.push_str(&format!("[Quote #{}]:", idx + 1));
        for line in quote.split('\n') {
            out.push('\n');
            if line.is_empty() {
                out.push('>');
            } else {
                out.push_str("> ");
                out.push_str(line);
            }
        }
    }
    out
}

/// Formats inline segments into a compact single-block prompt for automatic chat title generation.
pub fn format_segments_for_title(segments: &[MessageSegment]) -> String {
    let normalized = normalize_message_segments(segments);
    let mut out = String::new();
    let mut ended_with_quote = false;

    for seg in normalized {
        match seg {
            MessageSegment::Text { text } => {
                if ended_with_quote {
                    if let Some(first_ch) = text.chars().next() {
                        if needs_space_after_quote_marker(first_ch) {
                            out.push(' ');
                        }
                    }
                }
                out.push_str(&text);
                ended_with_quote = false;
            }
            MessageSegment::Quote { text } => {
                if let Some(last_ch) = out.chars().last() {
                    if needs_space_before_quote_marker(last_ch) {
                        out.push(' ');
                    }
                }
                let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
                let mut preview: String = collapsed.chars().take(TITLE_QUOTE_PREVIEW_CHARS).collect();
                if collapsed.chars().count() > TITLE_QUOTE_PREVIEW_CHARS {
                    preview.push_str("...");
                }
                out.push('"');
                out.push_str(&preview);
                out.push('"');
                ended_with_quote = true;
            }
        }
    }

    out.trim().to_string()
}

/// Image attachment metadata returned on persisted chat messages.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageImageDto {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub url: String,
}

/// Single persisted chat message returned to clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDto {
    pub id: String,
    pub chat_id: String,
    pub seq: i64,
    pub role: String,
    pub thinking: String,
    pub content: String,
    #[serde(default)]
    pub segments: Vec<MessageSegment>,
    #[serde(default)]
    pub images: Vec<MessageImageDto>,
    #[serde(default)]
    pub blocks: Vec<TurnBlock>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_changes: Vec<FileChangeDto>,
    #[serde(default)]
    pub wakeup_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_root_seq: Option<i64>,
    pub timings: Option<TurnTimings>,
    pub stopped: bool,
    pub created_at: String,
}

/// Persisted context compaction checkpoint summarizing earlier history up to a message or tool block boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionDto {
    pub id: String,
    pub chat_id: String,
    pub after_seq: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_block_idx: Option<usize>,
    #[serde(default)]
    pub focus: String,
    pub summary: String,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub created_at: String,
}

/// Request payload for manually compacting a chat's context with optional preservation focus instructions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactChatRequest {
    #[serde(default)]
    pub focus: String,
}

/// SSE payload reporting updated context token consumption against the active context window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SseContextUsagePayload {
    pub context_tokens: u64,
    pub context_window: u64,
}

/// SSE payload emitted when a manual or automatic context compaction completes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SseCompactedPayload {
    pub compaction: CompactionDto,
    pub context_tokens: u64,
    pub context_window: u64,
}

/// Full chat response combining chat metadata, ordered messages, compactions, and any live active turn snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatDetailResponse {
    pub chat: ChatSummary,
    pub messages: Vec<MessageDto>,
    #[serde(default)]
    pub compactions: Vec<CompactionDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_turn: Option<LiveTurnSnapshot>,
}

/// Base64-encoded image attachment included in a send-message request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SendMessageImageRequest {
    #[serde(default)]
    pub filename: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Request payload for sending a user message and streaming an assistant reply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageRequest {
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub segments: Vec<MessageSegment>,
    #[serde(default)]
    pub images: Vec<SendMessageImageRequest>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
}

/// Request payload for rewinding chat history back to a target message sequence (or a specific tool call inside it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindRequest {
    pub message_seq: i64,
    #[serde(default)]
    pub tool_call_id: Option<String>,
}

/// Request payload for submitting a user selection to a pending `Ask_Choice` tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitChoiceRequest {
    pub tool_call_id: String,
    pub selection: String,
}

/// Request payload for approving or denying a pending tool call.
#[derive(Debug, Deserialize)]
pub struct SubmitToolApprovalRequest {
    pub tool_call_id: String,
    pub decision: ApprovalDecision,
}

/// Restored image payload returned when rewinding to a user message with image attachments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestoredImageDto {
    pub filename: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Response returned after rewinding a chat, including restored prompt text, images, remaining messages, and compactions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindResponse {
    pub restored_text: String,
    #[serde(default)]
    pub restored_segments: Vec<MessageSegment>,
    #[serde(default)]
    pub restored_images: Vec<RestoredImageDto>,
    pub messages: Vec<MessageDto>,
    #[serde(default)]
    pub compactions: Vec<CompactionDto>,
    #[serde(default)]
    pub context_tokens: u64,
}

/// Lifecycle state of a managed background terminal session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStatus {
    Running,
    Exited,
    Killed,
}

/// Summary metadata and tail output for a managed terminal session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalSummaryDto {
    pub id: String,
    pub chat_id: String,
    pub command: String,
    pub cwd: String,
    pub pid: u32,
    pub status: TerminalStatus,
    pub exit_code: Option<i32>,
    pub wake_on_exit: bool,
    pub output_tail: String,
    pub started_at: String,
    pub duration_ms: Option<u64>,
}

/// Request payload for writing input bytes to a running terminal's stdin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TerminalStdinRequest {
    pub input: String,
}

/// Persisted checklist task attached to a chat session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatTaskDto {
    pub id: String,
    pub chat_id: String,
    pub content: String,
    pub completed: bool,
    #[serde(default)]
    pub reopened: bool,
    #[serde(default)]
    pub reopen_note: Option<String>,
    pub position: i64,
    pub created_at: String,
    pub updated_at: String,
}

/// Persisted autopilot runtime & verification state for a chat's task list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatTaskStateDto {
    pub chat_id: String,
    pub phase: String,
    pub detail: Option<String>,
    pub verify_status: String,
    pub verify_pass_count: i64,
    pub verify_note: Option<String>,
    pub waiting_reason: Option<String>,
    /// Live RFC3339 fire timestamp populated only when an active `Schedule_Wakeup` timer exists.
    #[serde(default)]
    pub waiting_until: Option<String>,
    pub retry_attempt: i64,
    pub retry_at: Option<String>,
    pub retry_error: Option<String>,
    pub no_progress_wakeups: i64,
    pub updated_at: String,
}

/// Request payload for creating a new task in a chat.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateChatTaskRequest {
    pub content: String,
}

/// Request payload for updating task text and/or completion flag.
#[derive(Debug, Clone, Deserialize)]
pub struct UpdateChatTaskRequest {
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub completed: Option<bool>,
}

/// Server-sent global event streamed to connected clients.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum GlobalEvent {
    ChatCreated(ChatSummary),
    ChatUpdated(ChatSummary),
    ChatDeleted { id: String },
    TerminalUpdated(TerminalSummaryDto),
    TerminalRemoved { id: String },
    ProjectsChanged,
    TitleUpdated {
        chat_id: String,
        title: String,
    },
    SubagentUpdated(ChatSummary),
    SubagentsRemoved {
        root_chat_id: String,
        chat_ids: Vec<String>,
    },
    SubagentMessagesRewound {
        root_chat_id: String,
        chat_id: String,
        from_seq: i64,
    },
    AgentMessageSent(AgentMessageDto),
    ChatTasksUpdated {
        chat_id: String,
        tasks: Vec<ChatTaskDto>,
        state: Option<ChatTaskStateDto>,
    },
    TurnEvent {
        chat_id: String,
        run_id: String,
        seq: u64,
        event: String,
        data: serde_json::Value,
    },
    WakeupTurnEvent {
        chat_id: String,
        run_id: String,
        seq: u64,
        event: String,
        data: serde_json::Value,
    },
    SystemUpdateChanged {
        status: SystemUpdateStatus,
    },
    AgentActivity {
        chat_id: String,
        last_activity_at_ms: i64,
        queued: bool,
    },
    TurnFileChangesUpdated {
        chat_id: String,
        turn_seq: i64,
        file_changes: Vec<FileChangeDto>,
        touched_paths: Vec<String>,
    },
    FilesChanged {
        paths: Vec<String>,
    },
    ChatWorkCompleted {
        chat_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_chat_id: Option<String>,
        is_side_chat: bool,
        title: String,
        preview: String,
        is_error: bool,
        notify: bool,
        play_sound: bool,
        sound_volume: u8,
    },
    ChatFocusRequested {
        chat_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_chat_id: Option<String>,
        is_side_chat: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        urgent_alert_id: Option<String>,
    },
    UsageGuardUpdated {
        status: crate::usage_guard::UsageGuardStatus,
    },
    UrgentOwnerAlert {
        alert_id: String,
        chat_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_chat_id: Option<String>,
        is_side_chat: bool,
        chat_title: String,
        reason: String,
        duration_secs: i64,
        sound_volume: u8,
        created_at: String,
    },
    ToolApprovalRequired {
        chat_id: String,
        approval: PendingApprovalInfo,
    },
    ToolApprovalResolved {
        chat_id: String,
        tool_call_id: String,
        decision: String,
    },
}

/// Status of staged backend update binary and graceful restart state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemUpdateStatus {
    pub staged_available: bool,
    pub staged_modified_at: Option<String>,
    pub running_modified_at: Option<String>,
    pub active_generating_chats: usize,
    #[serde(default)]
    pub stt_recording: bool,
    pub restart_pending: bool,
    #[serde(default)]
    pub restarting: bool,
    pub auto_restart_when_idle: bool,
}

/// Request payload for `POST /api/system/restart`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemRestartRequest {
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub auto_restart_when_idle: Option<bool>,
}

/// Live activity entry for an active or queued generating chat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentActivityEntry {
    pub chat_id: String,
    pub silent_secs: u64,
    pub last_activity_at_ms: i64,
    pub queued: bool,
}

/// Response payload for `GET /api/system/activity`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemActivityResponse {
    pub generating: Vec<AgentActivityEntry>,
}

/// Editable runtime settings persisted in `config/settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemSettings {
    pub max_concurrent_subagents: usize,
    pub default_max_concurrent_subagents: usize,
    pub min_concurrent_subagents: usize,
    pub max_concurrent_subagents_limit: usize,
    pub completion_notifications_enabled: bool,
    pub completion_sound_enabled: bool,
    pub completion_sound_volume: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_sound_name: Option<String>,
    #[serde(default)]
    pub usage_guard_enabled: bool,
    pub settings_path: String,
}

/// Request payload for `PUT /api/system/settings` (all fields optional for partial updates).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateSystemSettingsRequest {
    #[serde(default)]
    pub max_concurrent_subagents: Option<usize>,
    #[serde(default)]
    pub completion_notifications_enabled: Option<bool>,
    #[serde(default)]
    pub completion_sound_enabled: Option<bool>,
    #[serde(default)]
    pub completion_sound_volume: Option<u8>,
    #[serde(default)]
    pub usage_guard_enabled: Option<bool>,
}

/// Response payload for `POST /api/system/notifications/test`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestNotificationResponse {
    pub notified: bool,
    pub sound_played: bool,
    pub suppressed: bool,
}

/// Request payload for updating watched chat IDs on a selective `/api/events` SSE subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateEventsWatchRequest {
    pub subscriber_id: String,
    #[serde(default)]
    pub chat_ids: Vec<String>,
}

/// Response payload returning full live turn snapshots for watched chats.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateEventsWatchResponse {
    pub live_turns: Vec<LiveTurnSnapshot>,
}

/// Full untrimmed payload for a single persisted `ToolCall` block fetched on demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallDetailResponse {
    pub id: String,
    pub arguments: String,
    pub result: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_level_roundtrip_and_effort_mapping() {
        assert_eq!(ReasoningLevel::Off.as_str(), "off");
        assert_eq!(ReasoningLevel::Low.as_str(), "low");
        assert_eq!(ReasoningLevel::Medium.as_str(), "medium");
        assert_eq!(ReasoningLevel::High.as_str(), "high");

        assert_eq!(ReasoningLevel::from_db("OFF"), ReasoningLevel::Off);
        assert_eq!(ReasoningLevel::from_db("low"), ReasoningLevel::Low);
        assert_eq!(ReasoningLevel::from_db("medium"), ReasoningLevel::Medium);
        assert_eq!(ReasoningLevel::from_db("high"), ReasoningLevel::High);
        assert_eq!(ReasoningLevel::from_db("unknown"), ReasoningLevel::Off);

        assert_eq!(ReasoningLevel::Off.to_openai_effort(), None);
        assert_eq!(ReasoningLevel::Low.to_openai_effort(), Some("low"));
        assert_eq!(ReasoningLevel::Medium.to_openai_effort(), Some("medium"));
        assert_eq!(ReasoningLevel::High.to_openai_effort(), Some("high"));
    }

    #[test]
    fn stage_name_labels_and_serde_names() {
        assert_eq!(StageName::BuildingPrompt.label(), "Building prompt");
        assert_eq!(StageName::SendingRequest.label(), "Sending request");
        assert_eq!(StageName::WaitingResponse.label(), "Waiting for response");
        assert_eq!(StageName::Thinking.label(), "Thinking");
        assert_eq!(StageName::RunningTool.label(), "Running tool");
        assert_eq!(StageName::Streaming.label(), "Streaming");
        assert_eq!(StageName::Compacting.label(), "Compacting");

        let json = serde_json::to_string(&StageName::BuildingPrompt).expect("serialize stage");
        assert_eq!(json, "\"building_prompt\"");

        let running_tool_json =
            serde_json::to_string(&StageName::RunningTool).expect("serialize running_tool stage");
        assert_eq!(running_tool_json, "\"running_tool\"");

        let compacting_json =
            serde_json::to_string(&StageName::Compacting).expect("serialize compacting stage");
        assert_eq!(compacting_json, "\"compacting\"");
    }

    #[test]
    fn turn_block_serde_roundtrip_and_defaults() {
        let thinking = TurnBlock::Thinking {
            content: "checking files".to_string(),
        };
        let thinking_val = serde_json::to_value(&thinking).expect("serialize thinking");
        assert_eq!(thinking_val["type"], "thinking");
        assert_eq!(thinking_val["content"], "checking files");
        let parsed_thinking: TurnBlock =
            serde_json::from_value(thinking_val).expect("deserialize thinking");
        assert_eq!(parsed_thinking, thinking);

        let tool_without_extra = TurnBlock::ToolCall {
            id: "call_1".to_string(),
            name: "read_file".to_string(),
            summary: "Read models.rs".to_string(),
            arguments: "{\"path\":\"models.rs\"}".to_string(),
            extra_content: None,
            result: None,
            is_error: false,
            duration_ms: None,
            image: None,
            images: Vec::new(),
            truncated: None,
        };
        let tool_json = serde_json::to_value(&tool_without_extra).expect("serialize tool call");
        assert_eq!(tool_json["type"], "tool_call");
        assert!(tool_json.get("extra_content").is_none());
        assert!(tool_json.get("image").is_none());
        assert!(tool_json.get("images").is_none());
        assert!(tool_json.get("truncated").is_none());

        let minimal_tool_json = serde_json::json!({
            "type": "tool_call",
            "id": "call_2",
            "name": "run_command",
            "summary": "Run tests",
            "arguments": "{}"
        });
        let parsed_minimal: TurnBlock =
            serde_json::from_value(minimal_tool_json).expect("deserialize minimal tool call");
        assert_eq!(
            parsed_minimal,
            TurnBlock::ToolCall {
                id: "call_2".to_string(),
                name: "run_command".to_string(),
                summary: "Run tests".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
                result: None,
                is_error: false,
                duration_ms: None,
                image: None,
                images: Vec::new(),
                truncated: None,
            }
        );
    }

    #[test]
    fn project_terminal_and_global_event_serde() {
        assert_eq!(
            serde_json::to_string(&TerminalStatus::Running).expect("serialize running"),
            "\"running\""
        );
        assert_eq!(
            serde_json::to_string(&TerminalStatus::Exited).expect("serialize exited"),
            "\"exited\""
        );
        assert_eq!(
            serde_json::to_string(&TerminalStatus::Killed).expect("serialize killed"),
            "\"killed\""
        );

        let projects_changed = serde_json::to_value(GlobalEvent::ProjectsChanged)
            .expect("serialize projects changed");
        assert_eq!(projects_changed, serde_json::json!({ "type": "projects_changed" }));

        let removed = serde_json::to_value(GlobalEvent::TerminalRemoved {
            id: "term-1".to_string(),
        })
        .expect("serialize terminal removed");
        assert_eq!(
            removed,
            serde_json::json!({
                "type": "terminal_removed",
                "data": { "id": "term-1" }
            })
        );

        let summary = TerminalSummaryDto {
            id: "term-2".to_string(),
            chat_id: "chat-1".to_string(),
            command: "echo ok".to_string(),
            cwd: "C:\\work".to_string(),
            pid: 4242,
            status: TerminalStatus::Exited,
            exit_code: Some(0),
            wake_on_exit: true,
            output_tail: "ok\n".to_string(),
            started_at: "2026-11-14T10:00:00Z".to_string(),
            duration_ms: Some(15),
        };
        let updated = serde_json::to_value(GlobalEvent::TerminalUpdated(summary))
            .expect("serialize terminal updated");
        assert_eq!(updated["type"], "terminal_updated");
        assert_eq!(updated["data"]["status"], "exited");
        assert_eq!(updated["data"]["pid"], 4242);

        let wakeup = serde_json::to_value(GlobalEvent::WakeupTurnEvent {
            chat_id: "chat-1".to_string(),
            run_id: "run-1".to_string(),
            seq: 1,
            event: "delta".to_string(),
            data: serde_json::json!({ "text": "hi" }),
        })
        .expect("serialize wakeup event");
        assert_eq!(wakeup["type"], "wakeup_turn_event");
        assert_eq!(wakeup["data"]["chat_id"], "chat-1");
        assert_eq!(wakeup["data"]["seq"], 1);
        assert_eq!(wakeup["data"]["event"], "delta");

        let turn_ev = serde_json::to_value(GlobalEvent::TurnEvent {
            chat_id: "chat-2".to_string(),
            run_id: "run-2".to_string(),
            seq: 4,
            event: "content".to_string(),
            data: serde_json::json!({ "delta": "ok" }),
        })
        .expect("serialize turn event");
        assert_eq!(turn_ev["type"], "turn_event");
        assert_eq!(turn_ev["data"]["seq"], 4);

        let title_ev = serde_json::to_value(GlobalEvent::TitleUpdated {
            chat_id: "chat-2".to_string(),
            title: "My Chat".to_string(),
        })
        .expect("serialize title updated");
        assert_eq!(title_ev["type"], "title_updated");

        let chat_req: CreateChatRequest =
            serde_json::from_value(serde_json::json!({})).expect("deserialize create chat");
        assert_eq!(chat_req.project_id, None);
    }

    #[test]
    fn message_segment_normalization_and_llm_formatting() {
        let segments = vec![
            MessageSegment::Text {
                text: "   Explain".to_string(),
            },
            MessageSegment::Text {
                text: " ".to_string(),
            },
            MessageSegment::Quote {
                text: "line 1\r\n\r\nline 2  ".to_string(),
            },
            MessageSegment::Text {
                text: "and".to_string(),
            },
            MessageSegment::Quote {
                text: "   ".to_string(),
            },
            MessageSegment::Quote {
                text: "cargo build --timings".to_string(),
            },
            MessageSegment::Text {
                text: ", please   ".to_string(),
            },
        ];

        let normalized = normalize_message_segments(&segments);
        assert_eq!(
            normalized,
            vec![
                MessageSegment::Text {
                    text: "Explain ".to_string(),
                },
                MessageSegment::Quote {
                    text: "line 1\n\nline 2".to_string(),
                },
                MessageSegment::Text {
                    text: "and".to_string(),
                },
                MessageSegment::Quote {
                    text: "cargo build --timings".to_string(),
                },
                MessageSegment::Text {
                    text: ", please".to_string(),
                },
            ]
        );
        assert!(has_quote_segments(&normalized));

        let llm_text = format_segments_for_llm(&normalized);
        assert_eq!(
            llm_text,
            "Explain [Quote #1] and [Quote #2], please\n\nReferenced quotes:\n[Quote #1]:\n> line 1\n>\n> line 2\n\n[Quote #2]:\n> cargo build --timings"
        );

        let quote_only = normalize_message_segments(&[
            MessageSegment::Text {
                text: "  \n ".to_string(),
            },
            MessageSegment::Quote {
                text: "only quote".to_string(),
            },
            MessageSegment::Text {
                text: "  ".to_string(),
            },
        ]);
        assert_eq!(
            quote_only,
            vec![MessageSegment::Quote {
                text: "only quote".to_string(),
            }]
        );
        assert_eq!(
            format_segments_for_llm(&quote_only),
            "[Quote #1]\n\nReferenced quotes:\n[Quote #1]:\n> only quote"
        );
        assert_eq!(format_segments_for_title(&quote_only), "\"only quote\"");
    }
}
