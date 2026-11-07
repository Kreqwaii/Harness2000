use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCallRequest>>,
    /// OpenAI protocol: assistant tool_calls need a `name` on the tool reply too.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    pub fn text(role: &str, content: impl Into<String>) -> Self {
        Self {
            role: role.to_string(),
            content: Value::String(content.into()),
            tool_calls: None,
            name: None,
            tool_call_id: None,
        }
    }

    /// Assistant message carrying tool calls (content may be empty).
    pub fn assistant_tool_calls(tool_calls: Vec<ToolCallRequest>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: Value::String(String::new()),
            tool_calls: Some(tool_calls),
            name: None,
            tool_call_id: None,
        }
    }

    /// Assistant message carrying tool calls and preceding content text.
    pub fn assistant_tool_calls_with_content(content: &str, tool_calls: Vec<ToolCallRequest>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: Value::String(content.to_string()),
            tool_calls: Some(tool_calls),
            name: None,
            tool_call_id: None,
        }
    }

    /// Tool execution result fed back to the model.
    pub fn tool_result(tool_call_id: &str, content: &str, _is_error: bool) -> Self {
        Self {
            role: "tool".to_string(),
            content: Value::String(content.to_string()),
            tool_calls: None,
            name: None,
            tool_call_id: Some(tool_call_id.to_string()),
        }
    }
}

/// A tool call the model asked us to run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    /// Raw JSON arguments as produced by the model.
    pub arguments: Value,
}

#[derive(Debug, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub base_url: String,
    pub api_key: String,
}

pub struct LlmClient {
    http: reqwest::Client,
}

impl LlmClient {
    pub fn new() -> Self {
        Self {
            http: reqwest::Client::new(),
        }
    }

    pub fn completions_url(base_url: &str) -> String {
        let base = base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{}/chat/completions", base)
        } else {
            format!("{}/v1/chat/completions", base)
        }
    }

    /// Non-streaming completion. Returns (content, thinking).
    pub async fn complete(
        &self,
        provider: &ProviderConfig,
        model: &str,
        messages: Vec<ChatMessage>,
    ) -> Result<(String, Option<String>)> {
        let request = ChatRequest {
            model: model.to_string(),
            messages,
            stream: false,
            tools: None,
            temperature: None,
            max_tokens: None,
            reasoning_effort: None,
        };

        let response = self
            .http
            .post(Self::completions_url(&provider.base_url))
            .bearer_auth(&provider.api_key)
            .json(&request)
            .send()
            .await?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            anyhow::bail!("LLM API error {}: {}", status, body);
        }

        let parsed: ChatResponse = response.json().await?;
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("Empty choices in response"))?;

        let content = match choice.message.content {
            Value::String(s) => s,
            other => other.to_string(),
        };
        Ok((content, choice.message.reasoning_content))
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }
}

#[derive(Debug, Deserialize)]
pub struct ChatResponse {
    pub choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
pub struct ChatChoice {
    pub message: ChatResponseMessage,
}

#[derive(Debug, Deserialize)]
pub struct ChatResponseMessage {
    pub content: Value,
    #[serde(default)]
    pub reasoning_content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<RawToolCall>>,
}

/// Raw wire format of a tool call inside a response.
#[derive(Debug, Deserialize)]
pub struct RawToolCall {
    pub id: String,
    pub function: RawToolFunction,
}

#[derive(Debug, Deserialize)]
pub struct RawToolFunction {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

impl RawToolCall {
    pub fn into_request(self) -> Result<ToolCallRequest> {
        let arguments = match self.function.arguments {
            Value::String(s) => {
                if s.trim().is_empty() {
                    Value::Object(serde_json::Map::new())
                } else {
                    serde_json::from_str(&s)?
                }
            }
            other => other,
        };
        Ok(ToolCallRequest {
            id: self.id,
            name: self.function.name,
            arguments,
        })
    }
}
