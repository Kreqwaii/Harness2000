use anyhow::Result;
use futures::StreamExt;
use serde::Deserialize;

use super::client::{ChatMessage, ChatRequest, LlmClient, ProviderConfig};

/// Events emitted while a completion streams in.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// Reasoning/thinking token chunk.
    Thinking(String),
    /// Content token chunk.
    Content(String),
    /// Stream finished, full assembled (content, thinking).
    Done(String, Option<String>),
    /// API or parse error; stream terminates.
    Error(String),
}

fn completions_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{}/chat/completions", base)
    } else {
        format!("{}/v1/chat/completions", base)
    }
}

/// POST a streaming chat completion and map the SSE byte stream into StreamEvents.
pub async fn stream_completion(
    client: &LlmClient,
    provider: &ProviderConfig,
    model: &str,
    messages: Vec<ChatMessage>,
) -> Result<impl futures::Stream<Item = StreamEvent>> {
    let request = ChatRequest {
        model: model.to_string(),
        messages,
        stream: true,
        temperature: None,
        max_tokens: None,
    };

    let response = client
        .http()
        .post(completions_url(&provider.base_url))
        .bearer_auth(&provider.api_key)
        .json(&request)
        .send()
        .await?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        anyhow::bail!("LLM API error {}: {}", status, body);
    }

    let stream = response.bytes_stream().map(move |chunk| match chunk {
        Ok(bytes) => parse_sse_chunk(&bytes),
        Err(e) => StreamEvent::Error(e.to_string()),
    });

    Ok(stream)
}

/// Parse one SSE chunk into events. A chunk may hold multiple `data:` lines.
fn parse_sse_chunk(bytes: &[u8]) -> StreamEvent {
    let text = String::from_utf8_lossy(bytes);
    let mut content = String::new();
    let mut thinking = String::new();
    let mut done = false;

    for line in text.lines() {
        let line = line.trim();
        let Some(payload) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();

        if payload == "[DONE]" {
            done = true;
            continue;
        }

        let Ok(parsed) = serde_json::from_str::<StreamDelta>(payload) else {
            continue;
        };

        let Some(delta) = parsed.choices.into_iter().next().map(|c| c.delta) else {
            continue;
        };

        if let Some(reasoning) = delta.reasoning_content {
            thinking.push_str(&reasoning);
        }
        if let Some(chunk_content) = delta.content {
            content.push_str(&chunk_content);
        }
    }

    if done {
        // [DONE] may arrive in the same chunk as the last tokens.
        if !content.is_empty() || !thinking.is_empty() {
            return StreamEvent::Content(content); // tail tokens flush before Done
        }
        return StreamEvent::Done(String::new(), None);
    }

    if !thinking.is_empty() {
        StreamEvent::Thinking(thinking)
    } else if !content.is_empty() {
        StreamEvent::Content(content)
    } else {
        // Keepalive or empty line; ignore.
        StreamEvent::Content(String::new())
    }
}

#[derive(Debug, Deserialize)]
struct StreamDelta {
    choices: Vec<StreamChoice>,
}

#[derive(Debug, Deserialize)]
struct StreamChoice {
    delta: StreamDeltaBody,
}

#[derive(Debug, Deserialize)]
struct StreamDeltaBody {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
}
