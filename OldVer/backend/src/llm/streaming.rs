use anyhow::Result;
use futures::StreamExt;
use serde::Deserialize;
use serde_json::Value;

use super::client::{completions_url, ChatMessage, ChatRequest, LlmClient, ProviderConfig, ToolCallRequest};

/// A frame ends at a blank line; the bytes are matched before any decoding.
const FRAME_SEPARATOR: &[u8] = b"\n\n";

/// Events emitted while a completion streams in.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    /// Reasoning/thinking token chunk.
    Thinking(String),
    /// Content token chunk.
    Content(String),
    /// Model requested tool calls (assembled from stream deltas, emitted on [DONE]).
    ToolCalls(Vec<ToolCallRequest>),
    /// Stream finished, full assembled (content, thinking).
    Done(String, Option<String>),
    /// API or parse error; stream terminates.
    Error(String),
}

/// POST a streaming chat completion and map the SSE byte stream into StreamEvents.
pub async fn stream_completion(
    client: &LlmClient,
    provider: &ProviderConfig,
    model: &str,
    reasoning_effort: Option<&str>,
    messages: Vec<ChatMessage>,
    tools: Option<Vec<Value>>,
) -> Result<impl futures::Stream<Item = StreamEvent>> {
    let request = ChatRequest {
        model: model.to_string(),
        messages,
        stream: true,
        tools,
        temperature: None,
        max_tokens: None,
        reasoning_effort: reasoning_effort.map(|s| s.to_string()),
    };

    // Log the exact request going upstream: enough to replay it manually byte-for-byte.
    tracing::info!("LLM request: url={}, model={}, messages={}", completions_url(&provider.base_url), model, serde_json::to_string(&request.messages).unwrap_or_default());

    // No total timeout here: a streaming reply legitimately runs for minutes. A
    // silent provider is interrupted by the client-side Stop, not by a clock.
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
        tracing::error!("LLM API error {}: {}", status, body);
        anyhow::bail!("LLM API error {}: {}", status, body);
    }

    // Buffer partial SSE frames: TCP chunks may split `data: {...}` mid-frame.
    // A tail frame without a trailing blank line is flushed when the stream ends,
    // otherwise the last words of the reply are lost.
    let framer = std::sync::Arc::new(std::sync::Mutex::new(SseFramer::default()));
    let tail_framer = framer.clone();
    let stream = response
        .bytes_stream()
        .scan(framer, |framer, chunk| {
            let mut framer = framer.lock().unwrap_or_else(|e| e.into_inner());
            let out = match chunk {
                Ok(bytes) => framer.push(&bytes),
                Err(e) => vec![StreamEvent::Error(e.to_string())],
            };
            futures::future::ready(Some(futures::stream::iter(out)))
        })
        .flatten()
        // Stream ended: replay the buffered tail frame, else the last words are lost.
        .chain(
            futures::stream::iter(std::iter::once(()))
                .flat_map(move |_| {
                    let events = tail_framer.lock().unwrap_or_else(|e| e.into_inner()).flush();
                    futures::stream::iter(events)
                }),
        );

    Ok(stream)
}

/// Splits an SSE byte stream into complete frames and keeps the remainder.
/// Bytes are buffered, not text: a Cyrillic character split across two TCP
/// chunks previously decoded into two replacement marks.
#[derive(Default)]
pub struct SseFramer {
    buffer: Vec<u8>,
    assembler: ToolCallAssembler,
}

impl SseFramer {
    /// Parses every complete frame inside `bytes`, keeping the trailing partial one.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<StreamEvent> {
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(pos) = frame_end(&self.buffer) {
            let frame = String::from_utf8_lossy(&self.buffer[..pos]).into_owned();
            self.buffer.drain(..pos + FRAME_SEPARATOR.len());
            events.extend(parse_sse_frame(frame.trim(), &mut self.assembler));
        }
        events
    }

    /// Parses the last frame even without the closing blank line, then releases any
    /// tool calls the provider streamed before closing without a `[DONE]`.
    pub fn flush(&mut self) -> Vec<StreamEvent> {
        let tail = std::mem::take(&mut self.buffer);
        let mut events = if tail.iter().all(|b| b.is_ascii_whitespace()) {
            Vec::new()
        } else {
            let frame = String::from_utf8_lossy(&tail).into_owned();
            parse_sse_frame(frame.trim(), &mut self.assembler)
        };

        // [DONE] already drained the assembler; anything left was cut off by the
        // connection closing. Emitting it beats losing a call the model made.
        let assembled = self.assembler.take_all();
        if !assembled.is_empty() {
            events.push(StreamEvent::ToolCalls(assembled));
        }
        events
    }
}

/// Offset of the first `\n\n` frame separator.
fn frame_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(FRAME_SEPARATOR.len())
        .position(|window| window == FRAME_SEPARATOR)
}

/// Parse one complete SSE frame (may hold multiple `data:` lines) into events.
pub(crate) fn parse_sse_frame(frame: &str, assembler: &mut ToolCallAssembler) -> Vec<StreamEvent> {
    let mut events: Vec<StreamEvent> = Vec::new();
    let mut content = String::new();
    let mut thinking = String::new();
    let mut done = false;

    for line in frame.lines() {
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
            // Provider-side error object or unknown payload — surface it instead of swallowing.
            if serde_json::from_str::<SseError>(payload).map(|e| e.error.is_some()).unwrap_or(false) {
                return vec![StreamEvent::Error(payload.to_string())];
            }
            tracing::warn!("Unparseable SSE payload skipped: {}", payload);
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
        if let Some(tool_calls) = delta.tool_calls {
            for tc in tool_calls {
                assembler.feed(tc);
            }
        }
    }

    if !thinking.is_empty() {
        events.push(StreamEvent::Thinking(thinking));
    }
    if !content.is_empty() {
        events.push(StreamEvent::Content(content));
    }

    if done {
        // [DONE] flush: assembled tool calls win over a plain Done.
        // Done is emitted in both cases so the consumer can tell a normal
        // completion from a stream cut mid-way.
        let assembled = assembler.take_all();
        if !assembled.is_empty() {
            events.push(StreamEvent::ToolCalls(assembled));
        }
        events.push(StreamEvent::Done(String::new(), None));
    } else if events.is_empty() {
        // Keepalive or empty line; ignore.
        events.push(StreamEvent::Content(String::new()));
    }

    events
}

/// Glues streamed tool_call deltas (split id/name/argument fragments) into
/// complete ToolCallRequests.
#[derive(Default)]
pub(crate) struct ToolCallAssembler {
    calls: Vec<PartialToolCall>,
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCallAssembler {
    fn feed(&mut self, delta: StreamToolCallDelta) {
        let index = delta.index.unwrap_or(0) as usize;
        while self.calls.len() <= index {
            self.calls.push(PartialToolCall::default());
        }
        let slot = &mut self.calls[index];
        if let Some(id) = &delta.id {
            slot.id = id.clone();
        }
        if let Some(func) = &delta.function {
            if let Some(name) = &func.name {
                slot.name.push_str(name);
            }
            if let Some(args) = &func.arguments {
                slot.arguments.push_str(args);
            }
        }
    }

    fn take_all(&mut self) -> Vec<ToolCallRequest> {
        self.calls
            .drain(..)
            .map(|partial| {
                let arguments: Value = if partial.arguments.trim().is_empty() {
                    Value::Object(serde_json::Map::new())
                } else {
                    serde_json::from_str(&partial.arguments)
                        .unwrap_or(Value::String(partial.arguments.clone()))
                };
                ToolCallRequest { id: partial.id, name: partial.name, arguments }
            })
            .collect()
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
    #[serde(default)]
    tool_calls: Option<Vec<StreamToolCallDelta>>,
}

#[derive(Debug, Deserialize)]
struct StreamToolCallDelta {
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<StreamToolFunctionDelta>,
}

#[derive(Debug, Deserialize)]
struct StreamToolFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SseError {
    #[serde(default)]
    error: Option<serde_json::Value>,
}
