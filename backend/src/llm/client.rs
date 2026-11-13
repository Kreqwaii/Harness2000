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
const TITLE_TIMEOUT_SECS: u64 = 25;
const ERROR_BODY_LIMIT_BYTES: usize = 1024;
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

/// Serializes an OpenAI-compatible streaming chat completion request payload.
pub fn build_chat_payload(
    model: &str,
    reasoning: ReasoningLevel,
    messages: &[LlmMessage],
) -> Result<Vec<u8>, String> {
    let mut payload = serde_json::json!({
        "model": model,
        "messages": messages,
        "stream": true,
    });
    if let Some(effort) = reasoning.to_openai_effort() {
        payload["reasoning_effort"] = Value::String(effort.to_string());
    }
    serde_json::to_vec(&payload)
        .map_err(|err| format!("Failed to serialize chat request payload: {err}"))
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
    let payload_bytes = match build_chat_payload(&model, reasoning, &messages) {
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
        reasoning = reasoning.as_str(),
        body_bytes = payload_bytes.len(),
        "Starting chat completion stream"
    );

    let waiting_sent = Arc::new(AtomicBool::new(false));
    let body_len = payload_bytes.len();
    let body = reqwest::Body::wrap_stream(RequestBodyStream::new(
        payload_bytes,
        tx.clone(),
        waiting_sent.clone(),
    ));

    let response = tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => {
            let _ = tx.send(LlmStreamEvent::Finished { stopped: true }).await;
            return;
        }
        res = http
            .post(&url)
            .bearer_auth(&api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::CONTENT_LENGTH, body_len)
            .body(body)
            .send() => {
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

/// Generates a concise 2-5 word chat title without capping thinking tokens.
pub async fn generate_title(
    http: &Client,
    base_url: &str,
    api_key: &str,
    model: &str,
    user_prompt: &str,
) -> Option<String> {
    let normalized = match normalize_base_url(base_url) {
        Ok(url) => url,
        Err(err) => {
            tracing::warn!(error = %err, "Invalid base URL for title generation");
            return None;
        }
    };

    let url = build_completions_url(&normalized);
    let payload = serde_json::json!({
        "model": model,
        "stream": false,
        "temperature": 0.2,
        "messages": [
            {
                "role": "system",
                "content": "Generate a concise 2 to 5 word title for this chat in the same language as the user's message. Return only the title with no quotes, markdown, or trailing punctuation."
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

    let cleaned = sanitize_title(raw_title);
    if cleaned.is_empty() {
        tracing::warn!("Title generation returned empty content");
        None
    } else {
        Some(cleaned)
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
        let messages = vec![LlmMessage {
            role: "user".to_string(),
            content: "hello".to_string(),
        }];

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
}
