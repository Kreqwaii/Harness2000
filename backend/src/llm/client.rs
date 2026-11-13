use std::collections::BTreeSet;
use std::time::Duration;

use futures::StreamExt;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::error::AppError;
use crate::llm::sse::{parse_openai_chunk, SseFramer};
use crate::models::{ReasoningLevel, StageName};

const MODELS_TIMEOUT_SECS: u64 = 15;
const TITLE_TIMEOUT_SECS: u64 = 6;
const ERROR_BODY_LIMIT_BYTES: usize = 1024;
const TITLE_FALLBACK_MAX_CHARS: usize = 42;
const TITLE_MAX_CHARS: usize = 60;

#[derive(Debug, Clone, Serialize)]
pub struct LlmMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug)]
pub enum LlmStreamEvent {
    StageEntered(StageName),
    ThinkingDelta(String),
    ContentDelta(String),
    Finished { stopped: bool },
    Failed(String),
}

enum FrameOutcome {
    Continue,
    Done,
    Failed(String),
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

/// Streams an OpenAI-compatible chat completion, emitting stage transitions and deltas.
#[allow(clippy::too_many_arguments)]
pub async fn stream_chat(
    http: Client,
    base_url: String,
    api_key: String,
    model: String,
    reasoning: ReasoningLevel,
    messages: Vec<LlmMessage>,
    mut cancel_rx: watch::Receiver<bool>,
    tx: mpsc::Sender<LlmStreamEvent>,
) {
    if *cancel_rx.borrow() {
        let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
        return;
    }

    let normalized = match normalize_base_url(&base_url) {
        Ok(url) => url,
        Err(err) => {
            let _ = tx.send(LlmStreamEvent::Failed(err.to_string())).await;
            return;
        }
    };

    let url = build_completions_url(&normalized);
    let mut payload = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    if let Some(effort) = reasoning.to_openai_effort() {
        payload["reasoning_effort"] = Value::String(effort.to_string());
    }

    tracing::info!(
        url = %url,
        model = %model,
        message_count = messages.len(),
        reasoning = reasoning.as_str(),
        "Starting chat completion stream"
    );

    let response = tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => {
            let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
            return;
        }
        res = http.post(&url).bearer_auth(&api_key).json(&payload).send() => {
            match res {
                Ok(resp) => resp,
                Err(err) => {
                    tracing::error!(error = %err, url = %url, "Chat completion request failed");
                    let _ = tx.send(LlmStreamEvent::Failed(format!("Request failed: {err}"))).await;
                    return;
                }
            }
        }
    };

    if !response.status().is_success() {
        let status = response.status();
        let snippet = read_error_snippet(response, ERROR_BODY_LIMIT_BYTES).await;
        let msg = format!("Upstream HTTP {}: {}", status.as_u16(), snippet);
        tracing::error!(status = status.as_u16(), url = %url, "Upstream chat completion error");
        let _ = tx.send(LlmStreamEvent::Failed(msg)).await;
        return;
    }

    if tx
        .send(LlmStreamEvent::StageEntered(StageName::WaitingResponse))
        .await
        .is_err()
    {
        return;
    }

    let mut stream = response.bytes_stream();
    let mut framer = SseFramer::new();
    let mut entered_thinking = false;
    let mut entered_streaming = false;

    loop {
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
                            match process_frame(&frame, &mut entered_thinking, &mut entered_streaming, &tx).await {
                                FrameOutcome::Continue => {}
                                FrameOutcome::Done => {
                                    let _ = tx.send(LlmStreamEvent::Finished { stopped: false }).await;
                                    return;
                                }
                                FrameOutcome::Failed(err) => {
                                    let _ = tx.send(LlmStreamEvent::Failed(err)).await;
                                    return;
                                }
                            }
                        }
                    }
                    Some(Err(err)) => {
                        tracing::error!(error = %err, "Upstream SSE stream read error");
                        let _ = tx.send(LlmStreamEvent::Failed(format!("Stream read error: {err}"))).await;
                        return;
                    }
                    None => {
                        for frame in framer.flush() {
                            match process_frame(&frame, &mut entered_thinking, &mut entered_streaming, &tx).await {
                                FrameOutcome::Continue => {}
                                FrameOutcome::Done => {
                                    let _ = tx.send(LlmStreamEvent::Finished { stopped: false }).await;
                                    return;
                                }
                                FrameOutcome::Failed(err) => {
                                    let _ = tx.send(LlmStreamEvent::Failed(err)).await;
                                    return;
                                }
                            }
                        }
                        let _ = tx.send(LlmStreamEvent::Finished { stopped: false }).await;
                        return;
                    }
                }
            }
        }
    }
}

/// Generates a concise 3-5 word chat title, falling back deterministically on any failure.
pub async fn generate_title(
    http: &Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    user_prompt: &str,
) -> String {
    let fallback = fallback_title(user_prompt);
    let Ok(normalized) = normalize_base_url(base_url) else {
        return fallback;
    };

    let url = build_completions_url(&normalized);
    let payload = serde_json::json!({
        "model": model,
        "stream": false,
        "max_tokens": 32,
        "temperature": 0.2,
        "messages": [
            {
                "role": "system",
                "content": "Generate a concise 3 to 5 word English title for the user prompt. Return only the title with no quotes, markdown, or trailing punctuation."
            },
            {
                "role": "user",
                "content": user_prompt
            }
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
            tracing::warn!(
                status = resp.status().as_u16(),
                "Title generation returned non-2xx"
            );
            return fallback;
        }
        Err(err) => {
            tracing::warn!(error = %err, "Title generation request failed");
            return fallback;
        }
    };

    let Ok(json) = resp.json::<Value>().await else {
        return fallback;
    };

    let raw_title = json
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or_default();

    let cleaned = sanitize_title(raw_title);
    if cleaned.is_empty() {
        fallback
    } else {
        cleaned
    }
}

async fn process_frame(
    frame: &str,
    entered_thinking: &mut bool,
    entered_streaming: &mut bool,
    tx: &mpsc::Sender<LlmStreamEvent>,
) -> FrameOutcome {
    let delta = match parse_openai_chunk(frame) {
        Ok(Some(delta)) => delta,
        Ok(None) => return FrameOutcome::Done,
        Err(err) => return FrameOutcome::Failed(err),
    };

    if let Some(thinking) = delta.thinking {
        if !*entered_thinking {
            *entered_thinking = true;
            if tx
                .send(LlmStreamEvent::StageEntered(StageName::Thinking))
                .await
                .is_err()
            {
                return FrameOutcome::Done;
            }
        }
        if tx
            .send(LlmStreamEvent::ThinkingDelta(thinking))
            .await
            .is_err()
        {
            return FrameOutcome::Done;
        }
    }

    if let Some(content) = delta.content {
        if !*entered_streaming {
            *entered_streaming = true;
            if tx
                .send(LlmStreamEvent::StageEntered(StageName::Streaming))
                .await
                .is_err()
            {
                return FrameOutcome::Done;
            }
        }
        if tx
            .send(LlmStreamEvent::ContentDelta(content))
            .await
            .is_err()
        {
            return FrameOutcome::Done;
        }
    }

    FrameOutcome::Continue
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

fn fallback_title(user_prompt: &str) -> String {
    let collapsed = user_prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "New Chat".to_string();
    }
    truncate_chars(&collapsed, TITLE_FALLBACK_MAX_CHARS)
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
}
