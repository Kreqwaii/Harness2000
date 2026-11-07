//! Stress suite for the chat pipeline: history rebuilding, SSE framing and
//! concurrent turn handling. A failing test must reproduce a real bug — never a
//! hard-coded `is_error = true`.

use crate::llm::client::{AssistantBlock, ChatMessage, StoredArguments, StoredResult};
use crate::llm::streaming::{parse_sse_frame, SseFramer, ToolCallAssembler};
use serde_json::json;

/// The exact stored shape of the turn that made the model list the folder twice:
/// a promise, the listing, then the answer, then a second listing + read.
fn duplicated_listing_turn() -> Vec<AssistantBlock> {
    vec![
        AssistantBlock::Thinking {
            text: "The user asks what I see in the project. Let me list files.".into(),
        },
        AssistantBlock::Text {
            text: "Привет! Сейчас посмотрю структуру проекта.".into(),
        },
        AssistantBlock::Tool {
            call_id: "call_1".into(),
            tool: "powershell".into(),
            arguments: StoredArguments::Text("{\"command\":\"Get-ChildItem\"}".into()),
            result: Some(StoredResult::Text("calc.py".into())),
            is_error: false,
        },
        AssistantBlock::Text {
            text: "В проекте один файл calc.py.".into(),
        },
    ]
}

fn tool_block(call_id: &str, tool: &str, result: &str) -> AssistantBlock {
    AssistantBlock::Tool {
        call_id: call_id.into(),
        tool: tool.into(),
        arguments: StoredArguments::default(),
        result: Some(StoredResult::Text(result.into())),
        is_error: false,
    }
}

#[test]
fn history_keeps_tool_calls_and_results() {
    let messages = ChatMessage::from_stored(&duplicated_listing_turn(), "assistant");

    let roles: Vec<&str> = messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        vec!["assistant", "tool", "assistant"],
        "tool call + result must be replayed, otherwise the model sees an unfinished promise and re-runs the call"
    );
    assert_eq!(messages[1].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(messages[1].content, json!("calc.py"));
    assert_eq!(messages[2].content, json!("В проекте один файл calc.py."));
}

#[test]
fn history_keeps_the_round_prose_inside_the_tool_call() {
    let messages = ChatMessage::from_stored(&duplicated_listing_turn(), "assistant");
    assert_eq!(
        messages[0].content,
        json!("Привет! Сейчас посмотрю структуру проекта."),
        "prose of the tool round belongs to the call message, not to a separate answer"
    );
    assert_eq!(messages[0].tool_calls.as_ref().map(|c| c.len()), Some(1));
}

#[test]
fn empty_history_is_empty() {
    assert!(ChatMessage::from_stored(&[], "assistant").is_empty());
}

#[test]
fn only_thinking_blocks_produce_no_history() {
    let blocks = vec![AssistantBlock::Thinking { text: "hmm".into() }];
    assert!(ChatMessage::from_stored(&blocks, "assistant").is_empty());
}

/// History is rebuilt from the DB column, so the round trip must survive.
#[test]
fn stored_json_rebuilds_tool_pairs() {
    let raw = serde_json::to_string(&duplicated_listing_turn()).unwrap();
    let blocks: Vec<AssistantBlock> = serde_json::from_str(&raw).unwrap();
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(messages.len(), 3);
}

/// Rows written before the arguments format was unified must not lose the call.
#[test]
fn legacy_block_payload_still_parses() {
    let raw = r#"[{"type":"text","text":"Сейчас посмотрю."},
                  {"type":"tool","call_id":"c1","tool":"powershell","arguments":{"command":"Get-ChildItem"}}]"#;
    let blocks: Vec<AssistantBlock> = serde_json::from_str(raw).expect("legacy payload must parse");
    assert_eq!(blocks.len(), 2);
    assert!(matches!(blocks[1], AssistantBlock::Tool { .. }));
    let rebuilt = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(rebuilt[0].tool_calls.as_ref().unwrap()[0].arguments["command"], "Get-ChildItem");
}

#[test]
fn repeated_tool_calls_produce_one_history_pair_each() {
    let blocks = vec![tool_block("a", "powershell", "calc.py"), tool_block("b", "read_file", "code")];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(messages.len(), 3, "one assistant message with two calls, then two results");
    assert_eq!(messages[0].tool_calls.as_ref().map(|c| c.len()), Some(2));
    assert_eq!(messages[1].tool_call_id.as_deref(), Some("a"));
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("b"));
}

#[test]
fn statement_prose_after_a_round_is_kept() {
    let blocks = vec![
        AssistantBlock::Thinking { text: "let me greet and list".into() },
        AssistantBlock::Text { text: "Привет! Сейчас посмотрю.".into() },
        tool_block("call_1", "powershell", "calc.py"),
        AssistantBlock::Text { text: "В папке лежит calc.py.".into() },
    ];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2].content, json!("В папке лежит calc.py."));
}

#[test]
fn framer_flushes_tail_frame_without_trailing_blank_line() {
    let mut framer = SseFramer::default();
    let mut events = framer.push(
        b"data: {\"choices\":[{\"delta\":{\"content\":\"\xd0\xa5\xd0\xbe\xd1\x82\xd0\xb8\xd1\x82\xd0\xb5, \xd1\x87\xd1\x82\xd0\xbe\xd0\xb1\xd1\x8b \xd1\x8f \"}}]}\n\n",
    );
    events.extend(framer.push(
        b"data: {\"choices\":[{\"delta\":{\"content\":\"\xd0\xbf\xd0\xbe\xd1\x81\xd0\xbc\xd0\xbe\xd1\x82\xd1\x80\xd0\xb5\xd0\xbb \xd1\x81\xd0\xbe\xd0\xb4\xd0\xb5\xd1\x80\xd0\xb6\xd0\xb8\xd0\xbc\xd0\xbe\xd0\xb5?\"}}]}",
    ));
    events.extend(framer.flush());

    let text: String = events
        .iter()
        .filter_map(|e| match e {
            crate::llm::streaming::StreamEvent::Content(chunk) => Some(chunk.clone()),
            _ => None,
        })
        .collect();

    assert_eq!(text, "Хотите, чтобы я посмотрел содержимое?");
}

#[test]
fn framer_reassembles_frames_split_across_tcp_chunks() {
    let mut framer = SseFramer::default();
    let mut events = framer.push(b"data: {\"choices\":[{\"delta\":{\"cont");
    events.extend(framer.push(
        b"ent\":\"\xd0\xbf\xd1\x80\xd0\xb8\xd0\xb2\xd0\xb5\xd1\x82\"}}]}\n\n",
    ));
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            crate::llm::streaming::StreamEvent::Content(chunk) => Some(chunk.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "привет");
}

#[test]
fn stream_tail_must_not_be_lost_without_done() {
    let mut assembler = ToolCallAssembler::default();
    let events = parse_sse_frame(
        r#"data: {"choices":[{"delta":{"content":"Хотите, чтобы я посмотрел содержимое?"}}]}"#,
        &mut assembler,
    );
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            crate::llm::streaming::StreamEvent::Content(chunk) => Some(chunk.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        text, "Хотите, чтобы я посмотрел содержимое?",
        "a frame arriving without [DONE] must still reach the reply, otherwise the tail is dropped"
    );
}

#[test]
fn tool_call_deltas_split_into_arguments_are_glued() {
    let mut assembler = ToolCallAssembler::default();
    let first = parse_sse_frame(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"powershell","arguments":"{\"comm"}}]}}]}"#,
        &mut assembler,
    );
    assert!(first.iter().all(|e| !matches!(e, crate::llm::streaming::StreamEvent::ToolCalls(_))));

    let last = parse_sse_frame(
        r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"and\":\"Get-ChildItem\"}"}}]}}]}
data: [DONE]"#,
        &mut assembler,
    );
    let calls: Vec<String> = last
        .iter()
        .filter_map(|e| match e {
            crate::llm::streaming::StreamEvent::ToolCalls(calls) => Some(
                calls
                    .iter()
                    .map(|c| format!("{}|{}|{}", c.id, c.name, c.arguments["command"].as_str().unwrap_or_default()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(calls, vec!["call_1|powershell|Get-ChildItem".to_string()]);
}

#[test]
fn concurrent_framers_do_not_share_state() {
    let handles: Vec<_> = (0..200)
        .map(|i| {
            std::thread::spawn(move || {
                let mut framer = SseFramer::default();
                let frame = format!(
                    "data: {{\"choices\":[{{\"delta\":{{\"content\":\"chunk-{}\"}}}}]}}\n\n",
                    i
                );
                let text: String = framer
                    .push(frame.as_bytes())
                    .iter()
                    .filter_map(|e| match e {
                        crate::llm::streaming::StreamEvent::Content(chunk) => Some(chunk.clone()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(text, format!("chunk-{}", i));
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("worker panicked");
    }
}

/// A long multi-round turn must keep every tool result, so the model sees the
/// whole trail instead of re-running the first call it remembers.
#[test]
fn long_turn_keeps_every_round() {
    let mut blocks = vec![AssistantBlock::Text { text: "Проверю папку.".into() }];
    for i in 0..40 {
        blocks.push(tool_block(&format!("c{}", i), "powershell", "calc.py"));
        blocks.push(AssistantBlock::Thinking { text: "next".into() });
    }
    blocks.push(AssistantBlock::Text { text: "Готово.".into() });

    let messages = ChatMessage::from_stored(&blocks, "assistant");
    let tool_messages = messages.iter().filter(|m| m.role == "tool").count();
    assert_eq!(tool_messages, 40, "every executed tool call must be replayed exactly once");
    assert_eq!(messages.last().unwrap().content, json!("Готово."));
}
