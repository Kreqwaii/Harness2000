use serde_json::Value;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StreamDelta {
    pub thinking: Option<String>,
    pub content: Option<String>,
}

/// Byte-buffered SSE frame extractor that preserves multi-byte UTF-8 sequences across chunk boundaries.
pub struct SseFramer {
    buf: Vec<u8>,
}

impl Default for SseFramer {
    fn default() -> Self {
        Self::new()
    }
}

impl SseFramer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Appends raw bytes and returns all complete SSE `data:` payloads extracted so far.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(bytes);
        let mut frames = Vec::new();

        while let Some((frame_end, delim_len)) = find_frame_delimiter(&self.buf) {
            let raw_frame = self.buf[..frame_end].to_vec();
            self.buf.drain(..frame_end + delim_len);

            if let Some(payload) = extract_frame_data(&raw_frame) {
                frames.push(payload);
            }
        }

        frames
    }

    /// Drains any trailing unterminated frame when the stream reaches EOF.
    pub fn flush(&mut self) -> Vec<String> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let raw_frame = std::mem::take(&mut self.buf);
        extract_frame_data(&raw_frame).into_iter().collect()
    }
}

fn find_frame_delimiter(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        let rest = &buf[i..];
        if rest.starts_with(b"\r\n\r\n") {
            return Some((i, 4));
        }
        if rest.starts_with(b"\r\n\n") || rest.starts_with(b"\n\r\n") {
            return Some((i, 3));
        }
        if rest.starts_with(b"\n\n") {
            return Some((i, 2));
        }
    }
    None
}

fn extract_frame_data(raw_frame: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw_frame);
    let mut data_lines = Vec::new();

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            data_lines.push(value);
        }
    }

    if data_lines.is_empty() {
        return None;
    }

    let joined = data_lines.join("\n");
    if joined.is_empty() {
        return None;
    }

    Some(joined)
}

/// Parses an OpenAI-compatible SSE payload into thinking/content deltas, returning `None` on `[DONE]`.
pub fn parse_openai_chunk(data: &str) -> Result<Option<StreamDelta>, String> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }

    let value: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("Invalid SSE JSON chunk: {e}"))?;

    if let Some(err_val) = value.get("error").filter(|v| !v.is_null()) {
        let msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| err_val.to_string());
        return Err(msg);
    }

    let Some(choice) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    else {
        return Ok(Some(StreamDelta::default()));
    };

    let delta_obj = choice.get("delta");
    let msg_obj = choice.get("message");

    let mut result = delta_obj.map(extract_delta_fields).unwrap_or_default();

    // Fall back to `choices[0].message` if the provider emits non-delta fields on a final frame.
    if result.thinking.is_none() && result.content.is_none() {
        if let Some(msg) = msg_obj {
            result = extract_delta_fields(msg);
        }
    }

    Ok(Some(result))
}

fn extract_delta_fields(obj: &Value) -> StreamDelta {
    let thinking =
        non_empty_str(obj.get("reasoning_content")).or_else(|| non_empty_str(obj.get("reasoning")));
    let content = non_empty_str(obj.get("content"));
    StreamDelta { thinking, content }
}

fn non_empty_str(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cyrillic_split_across_tcp_chunks_preserves_utf8() {
        let mut framer = SseFramer::new();
        let payload = "data: {\"choices\":[{\"delta\":{\"content\":\"Привет мир 🚀\"}}]}\n\n";
        let bytes = payload.as_bytes();

        // Split right inside the 2-byte Cyrillic character 'П' (first byte at index 39).
        let cyrillic_start = payload.find('П').expect("cyrillic char must exist");
        let split_point = cyrillic_start + 1;

        assert!(framer.push(&bytes[..split_point]).is_empty());
        let frames = framer.push(&bytes[split_point..]);
        assert_eq!(frames.len(), 1);

        let delta = parse_openai_chunk(&frames[0])
            .expect("valid JSON")
            .expect("not [DONE]");
        assert_eq!(delta.content.as_deref(), Some("Привет мир 🚀"));
        assert_eq!(delta.thinking, None);
    }

    #[test]
    fn crlf_and_multiline_data_frames() {
        let mut framer = SseFramer::new();
        let chunk = b": keep-alive\r\n\r\ndata: line1\r\ndata: line2\r\n\r\n";
        let frames = framer.push(chunk);
        assert_eq!(frames, vec!["line1\nline2".to_string()]);
    }

    #[test]
    fn trailing_flush_without_done() {
        let mut framer = SseFramer::new();
        let trailing = b"data: {\"choices\":[{\"delta\":{\"reasoning\":\"step 1\"}}]}";
        assert!(framer.push(trailing).is_empty());

        let flushed = framer.flush();
        assert_eq!(flushed.len(), 1);
        assert!(framer.flush().is_empty());

        let delta = parse_openai_chunk(&flushed[0])
            .expect("valid JSON")
            .expect("delta present");
        assert_eq!(delta.thinking.as_deref(), Some("step 1"));
    }

    #[test]
    fn done_and_error_handling() {
        assert_eq!(parse_openai_chunk("[DONE]").unwrap(), None);
        assert_eq!(parse_openai_chunk("  [DONE]  ").unwrap(), None);

        let err = parse_openai_chunk(r#"{"error":{"message":"Rate limit exceeded"}}"#)
            .expect_err("expected error");
        assert_eq!(err, "Rate limit exceeded");
    }

    #[test]
    fn message_fallback_on_non_delta_frame() {
        let raw = r#"{"choices":[{"delta":{},"message":{"reasoning_content":"thought","content":"answer"}}]}"#;
        let delta = parse_openai_chunk(raw).unwrap().unwrap();
        assert_eq!(delta.thinking.as_deref(), Some("thought"));
        assert_eq!(delta.content.as_deref(), Some("answer"));
    }
}
