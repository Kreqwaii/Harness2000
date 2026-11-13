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

/// Chat metadata summary returned in list and detail responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSummary {
    pub id: String,
    pub title: String,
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
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
}

/// Request payload for updating chat settings or title.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateChatRequest {
    pub title: Option<String>,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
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

/// Request payload for sending a user message and streaming an assistant reply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub content: String,
    pub provider_id: Option<String>,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
}

/// Request payload for rewinding chat history back to a target message sequence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindRequest {
    pub message_seq: i64,
}

/// Response returned after rewinding a chat, including restored prompt text and remaining messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindResponse {
    pub restored_text: String,
    pub messages: Vec<MessageDto>,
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
        assert_eq!(StageName::Streaming.label(), "Streaming");

        let json = serde_json::to_string(&StageName::BuildingPrompt).expect("serialize stage");
        assert_eq!(json, "\"building_prompt\"");
    }
}
