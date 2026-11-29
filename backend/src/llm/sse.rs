use serde_json::Value;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolCallDelta {
    pub index: usize,
    pub id: Option<String>,
    pub name: Option<String>,
    pub arguments_delta: Option<String>,
    pub extra_content: Option<Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct StreamDelta {
    pub thinking: Option<String>,
    pub content: Option<String>,
    pub images: Vec<String>,
    pub tool_calls: Vec<ToolCallDelta>,
    pub usage: Option<TokenUsage>,
    pub finish_reason: Option<String>,
    pub raw_finish_reason: Option<String>,
    pub finish_message: Option<String>,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseChunkError {
    pub message: String,
    pub retryable: bool,
}

impl std::fmt::Display for SseChunkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn is_retryable_sse_error_field(raw: Option<&str>) -> bool {
    let Some(val) = raw.map(|s| s.trim().to_ascii_lowercase()) else {
        return false;
    };
    matches!(
        val.as_str(),
        "server_error"
            | "timeout_error"
            | "rate_limit_error"
            | "overloaded_error"
            | "upstream_error"
            | "gateway_timeout"
            | "rate_limit_exceeded"
            | "server_restarting"
            | "service_unavailable"
            | "overloaded"
            | "internal_error"
    )
}

/// Parses an OpenAI-compatible SSE payload into thinking/content deltas, returning `None` on `[DONE]`.
pub fn parse_openai_chunk(data: &str) -> Result<Option<StreamDelta>, SseChunkError> {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return Ok(None);
    }

    let value: Value = serde_json::from_str(trimmed).map_err(|e| SseChunkError {
        message: format!("Invalid SSE JSON chunk: {e}"),
        retryable: false,
    })?;

    if let Some(err_val) = value.get("error").filter(|v| !v.is_null()) {
        let msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| err_val.to_string());
        let err_type = err_val.get("type").and_then(Value::as_str);
        let err_code = err_val.get("code").and_then(Value::as_str);
        let retryable = is_retryable_sse_error_field(err_type)
            || is_retryable_sse_error_field(err_code);
        return Err(SseChunkError {
            message: msg,
            retryable,
        });
    }

    let usage = value
        .get("usage")
        .filter(|v| v.is_object())
        .and_then(extract_token_usage);

    let Some(choice) = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    else {
        return Ok(Some(StreamDelta {
            usage,
            ..Default::default()
        }));
    };

    let delta_obj = choice.get("delta");
    let msg_obj = choice.get("message");

    let mut result = delta_obj.map(extract_delta_fields).unwrap_or_default();

    // Fall back to `choices[0].message` if the provider emits non-delta fields on a final frame.
    if result.thinking.is_none()
        && result.content.is_none()
        && result.images.is_empty()
        && result.tool_calls.is_empty()
    {
        if let Some(msg) = msg_obj {
            result = extract_delta_fields(msg);
        }
    }

    result.usage = usage;
    result.finish_reason = non_empty_str(choice.get("finish_reason"));
    result.raw_finish_reason = non_empty_str(choice.get("raw_finish_reason"));
    result.finish_message = non_empty_str(choice.get("finish_message"))
        .or_else(|| non_empty_str(choice.get("finishMessage")));

    Ok(Some(result))
}

fn extract_token_usage(usage_obj: &Value) -> Option<TokenUsage> {
    let prompt_tokens = usage_obj
        .get("prompt_tokens")
        .or_else(|| usage_obj.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = usage_obj
        .get("completion_tokens")
        .or_else(|| usage_obj.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let raw_total = usage_obj
        .get("total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sum = prompt_tokens.saturating_add(completion_tokens);
    let total_tokens = if raw_total == 0 && sum > 0 {
        sum
    } else {
        raw_total
    };

    if prompt_tokens == 0 && completion_tokens == 0 && total_tokens == 0 {
        return None;
    }

    Some(TokenUsage {
        prompt_tokens,
        completion_tokens,
        total_tokens,
    })
}

fn extract_delta_fields(obj: &Value) -> StreamDelta {
    let thinking =
        non_empty_str(obj.get("reasoning_content")).or_else(|| non_empty_str(obj.get("reasoning")));

    let mut content_buf = String::new();
    let mut raw_images: Vec<String> = Vec::new();

    match obj.get("content") {
        Some(Value::String(s)) if !s.is_empty() => {
            content_buf.push_str(s);
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                let part_type = part.get("type").and_then(Value::as_str);
                match part_type {
                    Some("text") => {
                        if let Some(text) = non_empty_str(part.get("text")) {
                            content_buf.push_str(&text);
                        }
                    }
                    Some("image_url") => {
                        if let Some(url) = extract_image_entry_url(part) {
                            raw_images.push(url);
                        }
                    }
                    Some("inline_data") | Some("inlineData") => {
                        if let Some(url) = extract_inline_data_url(
                            part.get("inline_data")
                                .or_else(|| part.get("inlineData"))
                                .unwrap_or(part),
                        ) {
                            raw_images.push(url);
                        }
                    }
                    _ => {
                        if let Some(inline) =
                            part.get("inline_data").or_else(|| part.get("inlineData"))
                        {
                            if let Some(url) = extract_inline_data_url(inline) {
                                raw_images.push(url);
                            }
                        } else if let Some(url) = extract_image_entry_url(part) {
                            raw_images.push(url);
                        } else if part_type.is_none() {
                            if let Some(text) = non_empty_str(part.get("text")) {
                                content_buf.push_str(&text);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }

    if let Some(images_arr) = obj.get("images").and_then(Value::as_array) {
        for item in images_arr {
            if let Some(url) = extract_image_entry_url(item) {
                raw_images.push(url);
            }
        }
    }

    let content = (!content_buf.is_empty()).then_some(content_buf);

    // Deduplicate images within the chunk and avoid re-emitting URLs already embedded in `content`.
    let mut images: Vec<String> = Vec::new();
    for url in raw_images {
        if content.as_deref().is_some_and(|text| text.contains(&url)) {
            continue;
        }
        if !images.contains(&url) {
            images.push(url);
        }
    }

    let tool_calls = obj
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .map(|(fallback_idx, item)| {
                    let index = item
                        .get("index")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(fallback_idx);
                    let id = non_empty_str(item.get("id"));
                    let name = non_empty_str(item.get("function").and_then(|f| f.get("name")));
                    let arguments_delta = item
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let extra_content = item.get("extra_content").cloned();
                    ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                        extra_content,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    StreamDelta {
        thinking,
        content,
        images,
        tool_calls,
        usage: None,
        finish_reason: None,
        raw_finish_reason: None,
        finish_message: None,
    }
}

fn extract_image_entry_url(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    let obj = val.as_object()?;
    if let Some(inline) = obj.get("inline_data").or_else(|| obj.get("inlineData")) {
        if let Some(url) = extract_inline_data_url(inline) {
            return Some(url);
        }
    }
    if let Some(iu) = obj.get("image_url") {
        if let Some(url) = non_empty_str(iu.get("url")) {
            return Some(url);
        }
        if let Some(url) = non_empty_str(Some(iu)) {
            return Some(url);
        }
    }
    if let Some(url) = non_empty_str(obj.get("url")) {
        return Some(url);
    }
    if let Some(b64) = non_empty_str(obj.get("b64_json")) {
        let mime = non_empty_str(obj.get("mime_type"))
            .or_else(|| non_empty_str(obj.get("mimeType")))
            .unwrap_or_else(|| "image/png".to_string());
        return Some(format!("data:{mime};base64,{b64}"));
    }
    None
}

fn extract_inline_data_url(val: &Value) -> Option<String> {
    let data = non_empty_str(val.get("data"))?;
    let mime = non_empty_str(val.get("mime_type"))
        .or_else(|| non_empty_str(val.get("mimeType")))
        .unwrap_or_else(|| "image/png".to_string());
    Some(format!("data:{mime};base64,{data}"))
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
        assert_eq!(err.message, "Rate limit exceeded");
        assert!(!err.retryable);

        let retryable_err = parse_openai_chunk(
            r#"{"error":{"type":"server_error","code":"upstream_error","message":"incomplete response from Gemini Web"}}"#,
        )
        .expect_err("expected retryable error");
        assert_eq!(retryable_err.message, "incomplete response from Gemini Web");
        assert!(retryable_err.retryable);

        let non_retryable = parse_openai_chunk(
            r#"{"error":{"type":"invalid_request_error","code":"invalid_request_error","message":"bad prompt"}}"#,
        )
        .expect_err("expected non-retryable error");
        assert!(!non_retryable.retryable);
    }

    #[test]
    fn message_fallback_on_non_delta_frame() {
        let raw = r#"{"choices":[{"delta":{},"message":{"reasoning_content":"thought","content":"answer"}}]}"#;
        let delta = parse_openai_chunk(raw).unwrap().unwrap();
        assert_eq!(delta.thinking.as_deref(), Some("thought"));
        assert_eq!(delta.content.as_deref(), Some("answer"));
        assert!(delta.tool_calls.is_empty());
    }

    #[test]
    fn multi_chunk_tool_calls_and_extra_content_preserved() {
        let chunk1 = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"Read_File","arguments":"{\"path\":"},"extra_content":{"google":{"thought_signature":"sig_123"}}}]}}]}"#;
        let chunk2 = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"src/main.rs\"}"}},{"index":1,"id":"","function":{"name":"Powershell","arguments":"{\"command\":\"pwd\"}"}}]}}]}"#;

        let d1 = parse_openai_chunk(chunk1).unwrap().unwrap();
        assert_eq!(d1.tool_calls.len(), 1);
        assert_eq!(d1.tool_calls[0].index, 0);
        assert_eq!(d1.tool_calls[0].id.as_deref(), Some("call_abc"));
        assert_eq!(d1.tool_calls[0].name.as_deref(), Some("Read_File"));
        assert_eq!(
            d1.tool_calls[0].arguments_delta.as_deref(),
            Some("{\"path\":")
        );
        assert_eq!(
            d1.tool_calls[0].extra_content,
            Some(serde_json::json!({"google": {"thought_signature": "sig_123"}}))
        );

        let d2 = parse_openai_chunk(chunk2).unwrap().unwrap();
        assert_eq!(d2.tool_calls.len(), 2);
        assert_eq!(d2.tool_calls[0].index, 0);
        assert_eq!(d2.tool_calls[0].id, None);
        assert_eq!(d2.tool_calls[0].name, None);
        assert_eq!(
            d2.tool_calls[0].arguments_delta.as_deref(),
            Some("\"src/main.rs\"}")
        );
        assert_eq!(d2.tool_calls[0].extra_content, None);

        assert_eq!(d2.tool_calls[1].index, 1);
        assert_eq!(d2.tool_calls[1].id, None);
        assert_eq!(d2.tool_calls[1].name.as_deref(), Some("Powershell"));
        assert_eq!(
            d2.tool_calls[1].arguments_delta.as_deref(),
            Some("{\"command\":\"pwd\"}")
        );
    }

    #[test]
    fn usage_extracted_on_empty_choices_and_computes_fallback_total() {
        let final_chunk = r#"{"choices":[],"usage":{"prompt_tokens":4200,"completion_tokens":350,"total_tokens":0}}"#;
        let delta = parse_openai_chunk(final_chunk).unwrap().unwrap();
        assert_eq!(
            delta.usage,
            Some(TokenUsage {
                prompt_tokens: 4200,
                completion_tokens: 350,
                total_tokens: 4550,
            })
        );
    }

    #[test]
    fn finish_reason_extracted_when_present() {
        let stop_chunk = r#"{"choices":[{"delta":{},"finish_reason":"MALFORMED_FUNCTION_CALL"}]}"#;
        let delta = parse_openai_chunk(stop_chunk).unwrap().unwrap();
        assert_eq!(delta.finish_reason.as_deref(), Some("MALFORMED_FUNCTION_CALL"));

        let null_chunk = r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}"#;
        let delta2 = parse_openai_chunk(null_chunk).unwrap().unwrap();
        assert_eq!(delta2.finish_reason, None);

        let raw_chunk = r#"{"choices":[{"delta":{},"finish_reason":"content_filter","raw_finish_reason":"MODEL_ARMOR","finish_message":"Blocked by Model Armor"}]}"#;
        let delta3 = parse_openai_chunk(raw_chunk).unwrap().unwrap();
        assert_eq!(delta3.finish_reason.as_deref(), Some("content_filter"));
        assert_eq!(delta3.raw_finish_reason.as_deref(), Some("MODEL_ARMOR"));
        assert_eq!(delta3.finish_message.as_deref(), Some("Blocked by Model Armor"));
    }

    #[test]
    fn delta_and_message_images_parsed_and_deduplicated_against_content() {
        // 1. delta.images with image_url.url, url, and b64_json
        let chunk = r#"{"choices":[{"delta":{"images":[{"type":"image_url","image_url":{"url":"https://cdn.example.com/a.png"}},{"url":"data:image/jpeg;base64,/9j/4AA="},{"b64_json":"iVBORw0K","mime_type":"image/png"}]}}]}"#;
        let d = parse_openai_chunk(chunk).unwrap().unwrap();
        assert_eq!(d.content, None);
        assert_eq!(
            d.images,
            vec![
                "https://cdn.example.com/a.png",
                "data:image/jpeg;base64,/9j/4AA=",
                "data:image/png;base64,iVBORw0K",
            ]
        );

        // 2. Deduplication when delta.content already contains the same image URL
        let agy_chunk = r#"{"choices":[{"delta":{"content":"Here it is:\n![image](data:image/png;base64,iVBORw0K)","images":[{"type":"image_url","image_url":{"url":"data:image/png;base64,iVBORw0K"}},{"type":"image_url","image_url":{"url":"data:image/webp;base64,UklGRg=="}}]}}]}"#;
        let d_dedup = parse_openai_chunk(agy_chunk).unwrap().unwrap();
        assert_eq!(
            d_dedup.content.as_deref(),
            Some("Here it is:\n![image](data:image/png;base64,iVBORw0K)")
        );
        assert_eq!(d_dedup.images, vec!["data:image/webp;base64,UklGRg=="]);

        // 3. Multimodal content parts array (text + image_url + inline_data/inlineData)
        let parts_chunk = r#"{"choices":[{"delta":{"content":[{"type":"text","text":"Hello "},{"type":"text","text":"world"},{"type":"image_url","image_url":{"url":"https://img.test/1.png"}},{"inlineData":{"mimeType":"image/webp","data":"UklGRg=="}},{"type":"inline_data","inline_data":{"mime_type":"image/gif","data":"R0lGOD=="}}]}}]}"#;
        let d_parts = parse_openai_chunk(parts_chunk).unwrap().unwrap();
        assert_eq!(d_parts.content.as_deref(), Some("Hello world"));
        assert_eq!(
            d_parts.images,
            vec![
                "https://img.test/1.png",
                "data:image/webp;base64,UklGRg==",
                "data:image/gif;base64,R0lGOD==",
            ]
        );

        // 4. Fallback to choices[0].message.images when delta is empty
        let msg_chunk = r#"{"choices":[{"delta":{},"message":{"images":[{"image_url":{"url":"data:image/png;base64,QUJD"}}] }}]}"#;
        let d_msg = parse_openai_chunk(msg_chunk).unwrap().unwrap();
        assert_eq!(d_msg.images, vec!["data:image/png;base64,QUJD"]);
    }
}
