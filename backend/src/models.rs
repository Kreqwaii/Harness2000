use serde::{Deserialize, Serialize};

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
    },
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

/// Chat metadata summary returned in list and detail responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSummary {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub project_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: String,
    pub reasoning: ReasoningLevel,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

/// Request payload for creating a new chat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateChatRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
}

/// Request payload for updating chat settings or title.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateChatRequest {
    pub title: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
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
    pub images: Vec<MessageImageDto>,
    #[serde(default)]
    pub blocks: Vec<TurnBlock>,
    #[serde(default)]
    pub wakeup_source: Option<String>,
    pub timings: Option<TurnTimings>,
    pub stopped: bool,
    pub created_at: String,
}

/// Full chat response combining chat metadata and ordered messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatDetailResponse {
    pub chat: ChatSummary,
    pub messages: Vec<MessageDto>,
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
    pub images: Vec<SendMessageImageRequest>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
}

/// Request payload for rewinding chat history back to a target message sequence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindRequest {
    pub message_seq: i64,
}

/// Restored image payload returned when rewinding to a user message with image attachments.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestoredImageDto {
    pub filename: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Response returned after rewinding a chat, including restored prompt text, images, and remaining messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindResponse {
    pub restored_text: String,
    #[serde(default)]
    pub restored_images: Vec<RestoredImageDto>,
    pub messages: Vec<MessageDto>,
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

/// Server-sent global event streamed to connected clients outside a specific turn.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum GlobalEvent {
    TerminalUpdated(TerminalSummaryDto),
    TerminalRemoved { id: String },
    ProjectsChanged,
    WakeupTurnEvent {
        chat_id: String,
        run_id: String,
        event: String,
        data: serde_json::Value,
    },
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

        let json = serde_json::to_string(&StageName::BuildingPrompt).expect("serialize stage");
        assert_eq!(json, "\"building_prompt\"");

        let running_tool_json =
            serde_json::to_string(&StageName::RunningTool).expect("serialize running_tool stage");
        assert_eq!(running_tool_json, "\"running_tool\"");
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
        };
        let tool_json = serde_json::to_value(&tool_without_extra).expect("serialize tool call");
        assert_eq!(tool_json["type"], "tool_call");
        assert!(tool_json.get("extra_content").is_none());
        assert!(tool_json.get("image").is_none());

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
            event: "delta".to_string(),
            data: serde_json::json!({ "text": "hi" }),
        })
        .expect("serialize wakeup event");
        assert_eq!(wakeup["type"], "wakeup_turn_event");
        assert_eq!(wakeup["data"]["chat_id"], "chat-1");
        assert_eq!(wakeup["data"]["event"], "delta");

        let chat_req: CreateChatRequest =
            serde_json::from_value(serde_json::json!({})).expect("deserialize create chat");
        assert_eq!(chat_req.project_id, None);
    }
}
