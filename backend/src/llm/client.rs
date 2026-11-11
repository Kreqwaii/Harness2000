use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// Bounds on outbound HTTP: a dead provider must fail, not hang the request forever.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// Model listing is a quick metadata call; it must not sit behind a slow gateway.
pub const MODELS_TIMEOUT: Duration = Duration::from_secs(20);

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

    /// Replays one stored assistant turn as the wire history the model sees.
    /// Tool calls are replayed as `assistant(tool_calls)` + `tool(result)` pairs
    /// so the model never re-runs a call it already made; prose written right
    /// before a call rides on the call itself, not as a finished answer. Prose
    /// left after the last call IS the answer the model gave, so it closes the
    /// turn as an ordinary assistant message — dropping it made the model forget
    /// every conclusion it reached in a turn that used tools.
    pub fn from_stored(blocks: &[AssistantBlock], _role: &str) -> Vec<Self> {
        let mut messages: Vec<Self> = Vec::new();
        let mut prose = String::new();
        let mut calls: Vec<ToolCallRequest> = Vec::new();
        let mut results: Vec<Self> = Vec::new();
        // A call stored without its result means the turn was cut mid-call: the
        // trailing prose is then a promise of work that never happened, not an answer.
        let mut cut_mid_call = false;

        for block in blocks {
            match block {
                AssistantBlock::Thinking { .. } => {}
                // Prose written before a call belongs to that call: a promise must
                // never stand as a finished answer.
                AssistantBlock::Text { text } => {
                    if calls.is_empty() {
                        prose.push_str(text);
                        continue;
                    }
                    // Text after a call belongs to the next round: close this one first.
                    flush_round(&mut messages, &mut prose, &mut calls, &mut results);
                    prose.push_str(text);
                }
                AssistantBlock::Tool { call_id, tool, arguments, result, is_error } => {
                    let summary = result.as_ref().map(|r| r.summary());
                    // A call whose result was never stored is dropped: replaying it
                    // leaves `assistant(tool_calls)` without a `tool` reply, which the
                    // model reads as broken history and answers by calling again.
                    let Some(summary) = summary else {
                        cut_mid_call = true;
                        continue;
                    };
                    if calls.iter().any(|c| c.id == *call_id) {
                        continue;
                    }
                    calls.push(ToolCallRequest {
                        id: call_id.clone(),
                        name: tool.clone(),
                        arguments: arguments.to_json(),
                    });
                    let failed = result.as_ref().is_some_and(|r| r.is_error()) || *is_error;
                    results.push(ChatMessage::tool_result(call_id, summary, failed));
                }
            }
        }

        flush_round(&mut messages, &mut prose, &mut calls, &mut results);

        // Whatever prose is left is the answer the model actually gave. A turn cut
        // mid-call has no answer to replay, only a promise.
        let answer = prose.trim();
        if !cut_mid_call && !answer.is_empty() {
            messages.push(ChatMessage::text("assistant", answer));
        }
        messages
    }
}

/// One tool round: assistant message with its calls, then each call's result.
/// A call without a result is dropped together with its prose: a dangling
/// `assistant(tool_calls)` makes the model call the tool again.
fn flush_round(
    messages: &mut Vec<ChatMessage>,
    prose: &mut String,
    calls: &mut Vec<ToolCallRequest>,
    results: &mut Vec<ChatMessage>,
) {
    if calls.is_empty() {
        return;
    }
    let text = std::mem::take(prose);
    messages.push(ChatMessage::assistant_tool_calls_with_content(text.trim(), std::mem::take(calls)));
    messages.append(results);
}

/// One chronological block of a stored assistant turn (`messages.tool_calls`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssistantBlock {
    Thinking {
        #[serde(default)]
        text: String,
    },
    Text {
        #[serde(default)]
        text: String,
    },
    Tool {
        #[serde(default)]
        call_id: String,
        #[serde(default)]
        tool: String,
        /// Raw JSON text; older rows stored it as an object.
        #[serde(default)]
        arguments: StoredArguments,
        #[serde(default)]
        result: Option<StoredResult>,
        #[serde(default)]
        is_error: bool,
    },
}

/// `arguments` arrives as JSON text from the model but as an object in older rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StoredArguments {
    Text(String),
    Value(Value),
}

impl Default for StoredArguments {
    fn default() -> Self {
        StoredArguments::Text(String::new())
    }
}

impl StoredArguments {
    fn to_json(&self) -> Value {
        match self {
            StoredArguments::Text(raw) => serde_json::from_str(raw)
                .unwrap_or(Value::Object(serde_json::Map::new())),
            StoredArguments::Value(value) => value.clone(),
        }
    }
}

/// Result of one tool call: a plain string, or `{ is_error, summary }` from older rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StoredResult {
    Text(String),
    Summary { summary: String, #[serde(default)] is_error: bool },
}

impl StoredResult {
    pub fn summary(&self) -> &str {
        match self {
            StoredResult::Text(text) => text,
            StoredResult::Summary { summary, .. } => summary,
        }
    }

    pub fn is_error(&self) -> bool {
        match self {
            StoredResult::Text(_) => false,
            StoredResult::Summary { is_error, .. } => *is_error,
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

/// `{base}/chat/completions`, tolerating a base URL that already ends with `/v1`.
pub fn completions_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{}/chat/completions", base)
    } else {
        format!("{}/v1/chat/completions", base)
    }
}

/// Candidate model-list URLs, most likely first.
///
/// Providers disagree on where `/models` lives: DeepSeek only answers
/// `https://api.deepseek.com/models` (a `/v1/models` request is a hard 404), while
/// OpenAI-compatible gateways usually want `/v1/models`. Probe both instead of
/// guessing one and reporting a 404 as "provider is broken".
pub fn models_urls(base_url: &str) -> Vec<String> {
    let base = base_url.trim_end_matches('/');
    let root = base.strip_suffix("/v1").unwrap_or(base);
    let mut urls = vec![format!("{}/models", base), format!("{}/v1/models", base)];
    let root_models = format!("{}/models", root);
    if !urls.contains(&root_models) {
        urls.push(root_models);
    }
    urls.dedup();
    urls
}

impl LlmClient {
    pub fn new() -> Self {
        // Streaming replies stay open for minutes, so no total timeout here; only
        // the connect step is bounded. Every non-streaming request sets its own.
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { http }
    }

    pub fn completions_url(base_url: &str) -> String {
        completions_url(base_url)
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
            .timeout(REQUEST_TIMEOUT)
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
