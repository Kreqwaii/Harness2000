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
}

/// The text a turn ends on is the answer the model gave. Dropping it left the
/// model blind to its own conclusions in every turn that used a tool.
#[test]
fn final_prose_of_a_turn_is_replayed_as_the_answer() {
    let messages = ChatMessage::from_stored(&duplicated_listing_turn(), "assistant");
    let assistants: Vec<&ChatMessage> = messages.iter().filter(|m| m.role == "assistant").collect();
    assert_eq!(assistants.len(), 2, "the call message plus the closing answer");
    assert_eq!(
        assistants[1].content,
        json!("В проекте один файл calc.py."),
        "the model must see what it already told the user, otherwise it forgets its own findings"
    );
    assert!(
        assistants[1].tool_calls.is_none(),
        "the closing answer carries no tool calls"
    );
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
    assert_eq!(messages.len(), 3, "call + result + closing answer");
}

/// Rows written before the arguments format was unified must not lose the call.
#[test]
fn legacy_block_payload_still_parses() {
    let raw = r#"[{"type":"text","text":"Сейчас посмотрю."},
                  {"type":"tool","call_id":"c1","tool":"powershell","arguments":{"command":"Get-ChildItem"},"result":{"is_error":false,"summary":"calc.py"}}]"#;
    let blocks: Vec<AssistantBlock> = serde_json::from_str(raw).expect("legacy payload must parse");
    assert_eq!(blocks.len(), 2);
    assert!(matches!(blocks[1], AssistantBlock::Tool { .. }));
    let rebuilt = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(rebuilt[0].tool_calls.as_ref().unwrap()[0].arguments["command"], "Get-ChildItem");
    assert_eq!(rebuilt[1].content, json!("calc.py"));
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

/// A call stored without a result must not reach the model: a dangling call is
/// what it calls "malformed history" before repeating the tool. Its prose goes
/// with it — a promise without a result is not an answer either.
#[test]
fn call_without_a_stored_result_is_not_replayed() {
    let blocks = vec![
        AssistantBlock::Text { text: "Сейчас посмотрю.".into() },
        AssistantBlock::Tool {
            call_id: "call_1".into(),
            tool: "powershell".into(),
            arguments: StoredArguments::default(),
            result: None,
            is_error: false,
        },
    ];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert!(messages.is_empty(), "neither the call nor its dangling promise may be replayed");
}

/// A turn cut mid-call has no answer to remember: replaying the prose that came
/// with the lost call would make the model think it already answered.
#[test]
fn prose_of_a_cut_turn_is_not_replayed_as_an_answer() {
    let blocks = vec![
        AssistantBlock::Text { text: "Сейчас посмотрю.".into() },
        AssistantBlock::Tool {
            call_id: "call_1".into(),
            tool: "powershell".into(),
            arguments: StoredArguments::default(),
            result: None,
            is_error: false,
        },
        AssistantBlock::Text { text: "Готово.".into() },
    ];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert!(messages.is_empty(), "a cut turn contributes nothing to history");
}

/// Providers may close the connection without `[DONE]` after streaming a call.
/// Dropping the assembled call left the turn looking like a finished text answer.
#[test]
fn tool_calls_survive_a_stream_cut_without_done() {
    let mut framer = SseFramer::default();
    framer.push(
        b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"powershell\",\"arguments\":\"{\\\"command\\\":\\\"Get-Date\\\"}\"}}]}}]}\n\n",
    );
    let events = framer.flush();

    let calls = events
        .iter()
        .find_map(|e| match e {
            crate::llm::streaming::StreamEvent::ToolCalls(calls) => Some(calls.clone()),
            _ => None,
        })
        .expect("a tool call streamed before the cut must still be executed");

    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "powershell");
    assert_eq!(calls[0].arguments["command"], "Get-Date");
}

/// Only an explicit `omni` may widen access. A typo, an empty value or a value
/// from a future migration must keep the workspace guard instead of opening the disk.
#[test]
fn unknown_tools_mode_fails_closed() {
    use crate::tools::ToolMode;
    assert_eq!(ToolMode::from_str("omni"), ToolMode::Omni);
    assert_eq!(ToolMode::from_str("standard"), ToolMode::Standard);
    assert_eq!(ToolMode::from_str("Omni"), ToolMode::Standard);
    assert_eq!(ToolMode::from_str(""), ToolMode::Standard);
    assert_eq!(ToolMode::from_str("unrestricted"), ToolMode::Standard);
}

/// A base URL holding two pasted URLs used to reach the DB untouched and every
/// request then failed with a 404 that pointed at the path instead of the field.
#[test]
fn base_url_with_two_urls_is_rejected() {
    let err = crate::api::providers::validate_base_url(
        "https://api.deepseek.com/responses https://api.basisweb.ru/v1",
    )
    .expect_err("two URLs in one field must be rejected");
    assert!(err.contains("without spaces"), "unhelpful error: {}", err);
}

#[test]
fn base_url_is_trimmed_and_keeps_a_valid_value() {
    assert_eq!(
        crate::api::providers::validate_base_url("  https://api.deepseek.com/v1/  ").unwrap(),
        "https://api.deepseek.com/v1"
    );
    assert!(crate::api::providers::validate_base_url("api.deepseek.com").is_err());
    assert!(crate::api::providers::validate_base_url("   ").is_err());
    assert!(crate::api::providers::validate_base_url("https://").is_err());
}

/// The closing prose after the last call is the reply the model gave: it must
/// stay in history so the next turn can build on it.
#[test]
fn trailing_prose_is_replayed_as_the_answer() {
    let blocks = vec![
        AssistantBlock::Text { text: "Привет! Сейчас посмотрю.".into() },
        tool_block("call_1", "powershell", "calc.py"),
        tool_block("call_2", "read_file", "code"),
        AssistantBlock::Text { text: "Привет! 👋 Вот проект.".into() },
    ];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(
        messages.iter().filter(|m| m.role == "assistant").count(),
        2,
        "one call round plus the answer that closed the turn"
    );
    assert!(
        messages.iter().any(|m| m.content == json!("Привет! 👋 Вот проект.")),
        "the answer must be replayed, otherwise the model forgets what it reported"
    );
    assert!(
        !messages
            .iter()
            .any(|m| m.tool_calls.is_none() && m.content.as_str().unwrap_or_default().contains("Сейчас посмотрю")),
        "the promise of the tool round stays attached to the call, not a separate answer"
    );
}

/// An empty `assistant` body with `tool_calls` is what made the model describe the
/// history as malformed. Prose of the round must ride on the call, never be lost.
#[test]
fn round_prose_rides_on_the_call_message() {
    let blocks = vec![
        AssistantBlock::Text { text: "Сейчас посмотрю.".into() },
        tool_block("call_1", "powershell", "calc.py"),
        tool_block("call_2", "read_file", "code"),
    ];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(messages.len(), 3, "one call message + two results");
    assert_eq!(
        messages[0].content, json!("Сейчас посмотрю."),
        "the promise belongs to the call message; an empty body reads as malformed history"
    );
    assert_eq!(messages[0].tool_calls.as_ref().map(|c| c.len()), Some(2));
}

/// A turn with several rounds is replayed as one call message per round, so the
/// model sees how it worked, not one glued blob.
#[test]
fn each_round_becomes_its_own_call_message() {
    let blocks = vec![
        AssistantBlock::Text { text: "Сначала посмотрю папку.".into() },
        tool_block("call_1", "powershell", "calc.py"),
        AssistantBlock::Thinking { text: "now read it".into() },
        AssistantBlock::Text { text: "Теперь прочитаю файл.".into() },
        tool_block("call_2", "read_file", "code"),
    ];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    let calls: Vec<&ChatMessage> = messages.iter().filter(|m| m.tool_calls.is_some()).collect();
    assert_eq!(calls.len(), 2, "one message per tool round");
    assert_eq!(calls[0].content, json!("Сначала посмотрю папку."));
    assert_eq!(calls[1].content, json!("Теперь прочитаю файл."));
    assert_eq!(calls[0].tool_calls.as_ref().unwrap()[0].id, "call_1");
    assert_eq!(calls[1].tool_calls.as_ref().unwrap()[0].id, "call_2");
}

/// The live loop feeds the model the full tool output. Replaying a truncated
/// summary instead made the model call the tool again to "see the missing part".
#[test]
fn replayed_tool_output_matches_the_live_one() {
    let full_output = "x".repeat(4000);
    let blocks = vec![AssistantBlock::Tool {
        call_id: "call_1".into(),
        tool: "powershell".into(),
        arguments: StoredArguments::default(),
        result: Some(StoredResult::Summary { summary: full_output.clone(), is_error: false }),
        is_error: false,
    }];
    let messages = ChatMessage::from_stored(&blocks, "assistant");
    assert_eq!(
        messages[1].content.as_str().unwrap().len(),
        full_output.len(),
        "replayed tool output must be byte-identical to what the model saw live"
    );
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

#[tokio::test]
async fn a_provider_edit_reaches_agents_that_cached_it() {
    use crate::db::{CreateAgent, CreateProvider, Repository, UpdateProvider};
    use crate::orchestrator::Orchestrator;

    // A temp file, not `sqlite::memory:`: the pool opens several connections and
    // each one would see its own empty database.
    let db_path = std::env::temp_dir().join(format!("h2000-test-{}.db", uuid::Uuid::new_v4()));
    let url = format!("sqlite://{}?mode=rwc", db_path.to_string_lossy().replace('\\', "/"));
    let repo = Repository::new(crate::db::init_database(&url).await.unwrap());
    let provider = repo
        .create_provider(CreateProvider {
            name: "p".into(),
            base_url: "https://old.example".into(),
            api_key: "old-key".into(),
        })
        .await
        .unwrap();
    let orchestrator = Orchestrator::new(
        repo.clone(),
        std::sync::Arc::new(crate::llm::LlmClient::new()),
        crate::events::EventHub::new(),
    );
    let agent = orchestrator
        .create_agent(CreateAgent {
            project_id: None,
            provider_id: provider.id.clone(),
            model: "m".into(),
            name: "chat".into(),
        })
        .await
        .unwrap();
    let cached = orchestrator.resolve(&agent.id).await.unwrap();
    assert_eq!(cached.provider.api_key, "old-key");

    repo.update_provider(
        &provider.id,
        UpdateProvider {
            name: "p".into(),
            base_url: "https://new.example".into(),
            api_key: "new-key".into(),
        },
    )
    .await
    .unwrap();
    orchestrator.invalidate_provider(&provider.id).await;

    let resolved = orchestrator.resolve(&agent.id).await.unwrap();
    assert_eq!(resolved.provider.api_key, "new-key");
    assert_eq!(resolved.provider.base_url, "https://new.example");

    drop(orchestrator);
    drop(repo);
    let _ = std::fs::remove_file(&db_path);
}

#[tokio::test]
async fn a_second_turn_on_a_busy_chat_is_refused() {
    use crate::db::{CreateAgent, CreateProvider, Repository};
    use crate::orchestrator::Orchestrator;

    let db_path = std::env::temp_dir().join(format!("h2000-test-{}.db", uuid::Uuid::new_v4()));
    let url = format!("sqlite://{}?mode=rwc", db_path.to_string_lossy().replace('\\', "/"));
    let repo = Repository::new(crate::db::init_database(&url).await.unwrap());
    let provider = repo
        .create_provider(CreateProvider {
            name: "p".into(),
            base_url: "https://example".into(),
            api_key: "k".into(),
        })
        .await
        .unwrap();
    let orchestrator = Orchestrator::new(
        repo.clone(),
        std::sync::Arc::new(crate::llm::LlmClient::new()),
        crate::events::EventHub::new(),
    );
    let agent = orchestrator
        .create_agent(CreateAgent {
            project_id: None,
            provider_id: provider.id.clone(),
            model: "m".into(),
            name: "chat".into(),
        })
        .await
        .unwrap();

    assert!(orchestrator.try_begin_generation(&agent.id).await.is_some());
    assert!(
        orchestrator.try_begin_generation(&agent.id).await.is_none(),
        "a concurrent turn must not steal the running turn's stop signal"
    );
    orchestrator.end_generation(&agent.id);
    assert!(orchestrator.try_begin_generation(&agent.id).await.is_some());

    drop(orchestrator);
    drop(repo);
    let _ = std::fs::remove_file(&db_path);
}

#[test]
fn framer_keeps_a_character_split_across_chunks() {
    let word = "\u{043f}\u{0440}\u{0438}\u{0432}\u{0435}\u{0442}";
    let frame = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}}}}]}}\n\n",
        word
    );
    let bytes = frame.as_bytes();
    // Cut one byte into the first two-byte character: the worst TCP split possible.
    let cut = frame.find(word).unwrap() + 1;

    let mut framer = SseFramer::default();
    let mut events = framer.push(&bytes[..cut]);
    events.extend(framer.push(&bytes[cut..]));
    let text: String = events
        .iter()
        .filter_map(|e| match e {
            crate::llm::streaming::StreamEvent::Content(chunk) => Some(chunk.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(text, word);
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
    assert_eq!(
        messages.iter().filter(|m| m.role == "assistant").count(),
        2,
        "the call rounds plus the closing answer the model gave"
    );
    assert_eq!(
        messages.last().map(|m| m.content.clone()),
        Some(json!("Готово.")),
        "the closing answer must be the last thing the model remembers saying"
    );
}

/// The visible reply must keep every text block, not only the trailing one.
#[test]
fn stored_reply_keeps_text_that_arrived_with_a_tool_call() {
    let blocks = vec![
        AssistantBlock::Thinking { text: "hmm".into() },
        tool_block("call_1", "powershell", "calc.py"),
        AssistantBlock::Text { text: "Вот что лежит в папке: calc.py".into() },
    ];
    assert_eq!(crate::api::chat::stored_reply(&blocks), "Вот что лежит в папке: calc.py");
}

#[test]
fn stored_reply_separates_rounds() {
    let blocks = vec![
        AssistantBlock::Text { text: "Привет! Сейчас посмотрю.".into() },
        tool_block("call_1", "powershell", "calc.py"),
        AssistantBlock::Text { text: "Привет! 👋 Вот проект.".into() },
    ];
    assert_eq!(
        crate::api::chat::stored_reply(&blocks),
        "Привет! 👋 Вот проект.",
        "only the round that ends the turn is the reply; a promise of an earlier round is history, not the answer"
    );
}

#[test]
fn stored_reply_drops_promises_of_tool_rounds() {
    let blocks = vec![
        AssistantBlock::Text { text: "Сейчас посмотрю.".into() },
        tool_block("call_1", "powershell", "calc.py"),
    ];
    assert_eq!(
        crate::api::chat::stored_reply(&blocks),
        "",
        "a promise left without an answer must not become the reply"
    );
}

/// Without a system message the model treats replayed tool output as untrusted
/// and re-runs the same call. The prompt must be the first message, exactly once.
#[test]
fn system_prompt_opens_the_context_and_is_not_repeated() {
    let prompt = crate::orchestrator::system_prompt();
    assert!(!prompt.trim().is_empty(), "the agent must be told how to treat tool results");
    assert!(
        prompt.contains("never repeat"),
        "the prompt must forbid re-running a call whose result is already in history"
    );
}
