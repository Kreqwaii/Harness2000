use serde_json::Value;
use tokio::sync::{mpsc, watch};

use crate::llm::client::{self, LlmContent, LlmContentPart, LlmMessage, LlmStreamEvent};
use crate::models::{MessageDto, ReasoningLevel, StageName, TurnBlock};

pub const COMPACTED_TAG_OPEN: &str = "<context_compacted>";
pub const COMPACTED_TAG_CLOSE: &str = "</context_compacted>";
pub const SELF_HANDOFF_TAG_OPEN: &str = "<self_handoff>";
pub const SELF_HANDOFF_TAG_CLOSE: &str = "</self_handoff>";

/// Synthetic assistant acknowledgement inserted after a compacted user handoff message
/// whenever subsequent chat messages follow, preserving strict `user -> assistant -> user` turn alternation.
pub const COMPACT_HANDOFF_ACK: &str = "Self-handoff loaded into active working memory.";

const ACTIVE_AGENTS_TAG_OPEN: &str = "<active_agents>";
const ACTIVE_AGENTS_TAG_CLOSE: &str = "</active_agents>";
const CONTEXT_WINDOW_TAG_OPEN: &str = "<context_window>";
const CONTEXT_WINDOW_TAG_CLOSE: &str = "</context_window>";
const INLINE_CONTEXT_WINDOW_PREFIX: &str = "[context_window:";
const INLINE_CONTEXT_SHORT_PREFIX: &str = "[context:";
const STREAM_EVENT_CHANNEL_CAPACITY: usize = 128;

/// Input parameters required to stream and assemble a full session Self-Handoff.
pub struct CompactionRunParams {
    pub http: reqwest::Client,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning: ReasoningLevel,
    pub session_id: Option<String>,
    pub active_messages: Vec<LlmMessage>,
    pub tools_for_token_estimate: Option<Vec<Value>>,
    pub focus: String,
}

/// Completed or user-cancelled result of a compaction Self-Handoff run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionRunOutput {
    pub summary: String,
    pub thinking: String,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub stopped: bool,
}

/// Strips transient runtime blocks (`<active_agents>...</active_agents>`,
/// `<context_window>...</context_window>`, and inline `[context_window: ...]` / `[context: ...]` meters)
/// from a cloned slice of `LlmMessage`s prior to generating a compaction handoff so ephemeral
/// telemetry does not pollute the handoff summary. System messages are never modified.
pub fn strip_transient_context_tails(messages: &mut [LlmMessage]) {
    for msg in messages.iter_mut() {
        if msg.role == "system" {
            continue;
        }
        let Some(content) = &mut msg.content else {
            continue;
        };
        match content {
            LlmContent::Text(text) => {
                *text = strip_transient_from_str(text);
            }
            LlmContent::Parts(parts) => {
                for part in parts.iter_mut() {
                    if let LlmContentPart::Text { text } = part {
                        *text = strip_transient_from_str(text);
                    }
                }
            }
        }
    }
}

fn strip_transient_from_str(input: &str) -> String {
    let mut current = input.to_string();

    loop {
        let mut changed = false;

        if strip_one_transient_xml_block(
            &mut current,
            ACTIVE_AGENTS_TAG_OPEN,
            ACTIVE_AGENTS_TAG_CLOSE,
        ) {
            changed = true;
        }

        if strip_one_transient_xml_block(
            &mut current,
            CONTEXT_WINDOW_TAG_OPEN,
            CONTEXT_WINDOW_TAG_CLOSE,
        ) {
            changed = true;
        }

        if strip_one_transient_inline_meter(&mut current, INLINE_CONTEXT_WINDOW_PREFIX) {
            changed = true;
        }

        if strip_one_transient_inline_meter(&mut current, INLINE_CONTEXT_SHORT_PREFIX) {
            changed = true;
        }

        if !changed {
            break;
        }
    }

    current
}

fn strip_one_transient_xml_block(text: &mut String, open_tag: &str, close_tag: &str) -> bool {
    let mut search_from = 0;
    while let Some(rel_open) = text[search_from..].find(open_tag) {
        let open_idx = search_from + rel_open;
        let content_start = open_idx + open_tag.len();
        let Some(rel_close) = text[content_start..].find(close_tag) else {
            return false;
        };
        let close_end = content_start + rel_close + close_tag.len();

        let is_line_anchored = open_idx == 0 || text.as_bytes()[open_idx - 1] == b'\n';
        let is_tail_anchored = text[close_end..].trim().is_empty();

        if is_line_anchored || is_tail_anchored {
            splice_out_transient_span(text, open_idx, close_end);
            return true;
        }

        search_from = content_start;
    }
    false
}

fn strip_one_transient_inline_meter(text: &mut String, prefix: &str) -> bool {
    let mut search_from = 0;
    while let Some(rel_open) = text[search_from..].find(prefix) {
        let open_idx = search_from + rel_open;
        let after_prefix = open_idx + prefix.len();
        let Some(rel_bracket) = text[after_prefix..].find(']') else {
            return false;
        };
        let close_end = after_prefix + rel_bracket + 1;
        let inner = &text[after_prefix..close_end - 1];

        if !inner.contains('\n') {
            let bytes = text.as_bytes();
            let starts_line = open_idx == 0 || bytes[open_idx - 1] == b'\n';
            let ends_line = close_end == bytes.len()
                || bytes[close_end] == b'\n'
                || bytes[close_end] == b'\r';
            let is_standalone_line = starts_line && ends_line;
            let is_tail_anchored = text[close_end..].trim().is_empty();

            if is_standalone_line || is_tail_anchored {
                splice_out_transient_span(text, open_idx, close_end);
                return true;
            }
        }

        search_from = after_prefix;
    }
    false
}

fn splice_out_transient_span(text: &mut String, open_idx: usize, close_end: usize) {
    let before = text[..open_idx].trim_end_matches([' ', '\t', '\r', '\n']);
    let after = text[close_end..].trim_start_matches([' ', '\t', '\r']);
    let after_clean = after.strip_prefix('\n').unwrap_or(after);

    let mut rebuilt = String::with_capacity(before.len() + after_clean.len() + 2);
    rebuilt.push_str(before);
    if !before.is_empty() && !after_clean.trim().is_empty() {
        rebuilt.push_str("\n\n");
    }
    if !after_clean.trim().is_empty() {
        rebuilt.push_str(after_clean);
    }
    *text = rebuilt;
}

/// Builds the second-person Self-Handoff prompt instructing the model to transfer its complete
/// working consciousness, technical anchors, recent exchange, dead ends, runtime state, and
/// multi-step forward roadmap into a clean replacement context window.
pub fn build_self_handoff_prompt(focus: &str, has_prior_handoff: bool) -> String {
    let mut prompt = String::with_capacity(6_144);

    prompt.push_str(
        "You are about to compact and reset your active context window — transferring your entire working consciousness, technical memory, and execution state to yourself in a clean continuation of this exact session.\n\n\
         CRITICAL CONTEXT-REPLACEMENT REALITY:\n\
         - Immediately after you finish writing this response, EVERY prior user message, assistant turn, reasoning trace, and raw tool output in this window will be permanently purged from your active prompt.\n\
         - NO \"last N raw messages\" are carried over automatically. When you wake up on the very next turn, your active window will contain ONLY the system prompt and the `<self_handoff>` document you author right now.\n\
         - Anything you omit, compress into vague abstractions, or leave implicit will be completely gone from your working memory. Write for your own future self waking up mid-task so you can continue at full velocity without re-reading files you already inspected or re-discovering facts you already proved.\n\n\
         NON-NEGOTIABLE QUALITY RULES:\n\
         1. ZERO LAZY GENERALIZATIONS: Never write useless filler like \"inspected backend files\", \"updated UI styles\", \"fixed several issues\", or \"discussed architecture\". Record exact file paths, 1-based line numbers/ranges, exact function/struct/enum/type signatures, database table & column names, HTTP/WS/SSE routes & payload fields, CSS selectors/classes, CLI commands, ports, IDs, constants, and concrete values.\n\
         2. PRESERVE USER LANGUAGE & PERSONA: Write all narrative explanations, user rules, status notes, and roadmap plans in the EXACT human language the user has been speaking in this session (for example, if the user communicates in Russian, write your prose and plans in Russian while keeping file paths, code identifiers, signatures, commands, and Markdown section titles exact). Preserve your active persona, tone, and formatting obligations (such as required message prefixes or conciseness rules).\n\
         3. VERBATIM FIDELITY ON USER CORRECTIONS: Never soften, merge away, or drop small user corrections, scope limits, \"do NOT touch X\" prohibitions, or naming/style mandates.",
    );

    if has_prior_handoff {
        prompt.push_str(
            "\n\nPRIOR HANDOFF MERGE PROTOCOL (MULTI-COMPACTION CONTINUITY):\n\
             This session already contains an earlier `<self_handoff>` block from a previous compaction cycle. You MUST perform a lossless, state-aware merge between that earlier `<self_handoff>` and everything that transpired after it:\n\
             - CARRY FORWARD INTACT: Every enduring user requirement, rule, preference, scope constraint, untouched codebase anchor, and historical dead end/trap from the prior handoff so zero long-range constraints degrade across multiple compactions.\n\
             - UPDATE & SUPERSEDE: Move newly completed items from the old roadmap into Completed Work, refresh line numbers and signatures for files modified since the prior handoff, remove closed transient state (finished/deleted subagents, killed terminals), and replace obsolete next steps with your current forward roadmap.",
        );
    }

    let trimmed_focus = focus.trim();
    if !trimmed_focus.is_empty() {
        prompt.push_str("\n\n<compaction_focus>\nUSER / AGENT COMPACTION FOCUS (HIGHEST PRIORITY):\n");
        prompt.push_str(trimmed_focus);
        prompt.push_str(
            "\n</compaction_focus>\n\
             Give maximum technical depth, exact file/line anchors, verbatim findings, and step-by-step continuity to everything highlighted inside `<compaction_focus>` above.",
        );
    }

    prompt.push_str(
        "\n\nREQUIRED SELF-HANDOFF STRUCTURE (emit all 7 sections in this exact order):\n\n\
         ## 1. Mission, Persona & Explicit User Rules\n\
         - Core mission and end-state deliverable of this session.\n\
         - Complete, itemized list of EVERY explicit user instruction, constraint, correction, scope boundary (e.g., forbidden files/commands/processes), UI/code style preference, and workflow rule established so far.\n\
         - Active conversation language, persona/voice markers, and communication rules you must maintain on wake.\n\n\
         ## 2. Completed Work & Verified State\n\
         - Exact ledger of files created, edited, moved, or deleted on disk (path, purpose, key functions/types added or changed).\n\
         - Database migrations, config edits, or state changes applied.\n\
         - Exact verification status: which build, lint, test, or runtime commands were actually executed (with exact pass/fail output), and explicitly what code on disk has NOT yet been compiled, tested, or committed.\n\n\
         ## 3. Codebase Map & Technical Anchors\n\
         - High-density technical map so your future self does NOT need to re-read already-inspected files:\n\
           - Exact file paths + 1-based line numbers/ranges.\n\
           - Key struct/enum/trait/function signatures, state ownership, DB schemas/queries, API/SSE contracts, and frontend component/store wiring.\n\
           - Non-obvious invariants, subtle coupling, locking/concurrency rules, or platform quirks discovered in the codebase.\n\n\
         ## 4. Immediate Context & Latest Exchange\n\
         - High-resolution reconstruction of the final messages and actions right before compaction (since zero raw turns remain after reset):\n\
           - What the user (or parent/teammate agent) said or requested most recently, preserving exact intent and nuances.\n\
           - The most recent tool calls / subagent reports and their concrete findings or side effects.\n\
           - Any open question awaiting an answer, or the exact mid-turn point where you paused to compact.\n\n\
         ## 5. Solved Bugs, Dead Ends & Traps\n\
         - Root causes and fixes of bugs already resolved in this session.\n\
         - Hypotheses that failed, approaches rejected (and why), compiler/borrow-checker/SQL/UI pitfalls hit, and traps your future self must NOT step into again.\n\n\
         ## 6. Live Runtime State\n\
         - Active managed background terminals (`terminal_id`, command, cwd, whether still running or watching).\n\
         - Active or background subagents (`@handle`, `id`, model, task, status) and relevant sibling/side chats.\n\
         - Current working directory, `git status` / branch / uncommitted changes, and any running servers, daemons, or live executables/ports that must NOT be killed or overwritten. (State `None` explicitly for any category that is empty.)\n\n\
         ## 7. Full Intentions, Mental Model & Next Steps Roadmap\n\
         - Transfer your complete forward mental model to yourself — NOT just one next step, but the entire ordered sequence of remaining steps to finish the mission cleanly:\n\
           - Step-by-step roadmap in execution order, explaining *why* it is sequenced this way and the architectural design of each upcoming piece.\n\
           - Exact target files, functions, types, UI components, and tests each upcoming step will create or modify.\n\
           - Edge cases, cross-module contracts, and regression checks you were holding in mind.\n\
           - **First Action on Wake**: The single concrete, immediate action (exact tool call batch or direct user reply) to execute in the very first second after waking up.\n\n\
         OUTPUT CONTRACT:\n\
         - Do NOT invoke any tools.\n\
         - Do NOT wrap your response in `<self_handoff>` or `<context_compacted>` tags or an outer markdown code fence (the harness wraps your text automatically).\n\
         - Do NOT include preambles like \"Here is the self-handoff\" or closing remarks. Begin your first line directly with `## 1. Mission, Persona & Explicit User Rules`.",
    );

    prompt
}

/// Cleans outer wrapper tags if the model redundantly emitted `<context_compacted>` or `<self_handoff>`.
pub fn normalize_handoff_summary(raw: &str) -> String {
    let mut trimmed = raw.trim();

    if let Some(inner) = trimmed
        .strip_prefix(COMPACTED_TAG_OPEN)
        .and_then(|s| s.trim().strip_suffix(COMPACTED_TAG_CLOSE))
    {
        trimmed = inner.trim();
    }

    if let Some(inner) = trimmed
        .strip_prefix(SELF_HANDOFF_TAG_OPEN)
        .and_then(|s| s.trim().strip_suffix(SELF_HANDOFF_TAG_CLOSE))
    {
        trimmed = inner.trim();
    }

    trimmed.to_string()
}

/// Wraps a persisted compaction summary into the canonical `<context_compacted>` user message
/// that replaces all pre-compaction messages in the model's active context window.
pub fn format_compacted_handoff_user_message(summary: &str) -> String {
    let clean_summary = normalize_handoff_summary(summary);
    format!(
        "{COMPACTED_TAG_OPEN}\n\
         Your earlier session history was compacted into the self-handoff below, written by your own prior instance immediately before resetting the 256,000-token context window. Treat every user rule, file path, line number, signature, dead end, live runtime resource, and roadmap step inside the self-handoff block below as your own verified working memory. Continue seamlessly without re-reading files whose relevant code anchors are already captured below unless you need lines outside those anchors or need to verify external modifications.\n\n\
         {SELF_HANDOFF_TAG_OPEN}\n\
         {clean_summary}\n\
         {SELF_HANDOFF_TAG_CLOSE}\n\
         {COMPACTED_TAG_CLOSE}"
    )
}

/// Builds the fresh `[system, user]` message list used immediately after the agent calls the
/// `Compact` tool mid-turn so the agent loop can continue its turn seamlessly in the clean window.
pub fn build_post_compaction_continuation_messages(
    system_prompt: String,
    summary: &str,
    tokens_before: u64,
    tokens_after: u64,
    tail_context: &str,
) -> Vec<LlmMessage> {
    let mut user_body = format_compacted_handoff_user_message(summary);
    user_body.push_str(&format!(
        "\n\nContext compaction complete ({} -> {} tokens). You invoked `Compact` mid-turn; resume execution immediately from your roadmap in `## 7. Full Intentions, Mental Model & Next Steps Roadmap` without repeating completed steps or narrating the compaction unless reporting final results to the user.",
        format_tokens_grouped(tokens_before),
        format_tokens_grouped(tokens_after),
    ));

    let trimmed_tail = tail_context.trim();
    if !trimmed_tail.is_empty() {
        user_body.push_str("\n\n");
        user_body.push_str(trimmed_tail);
    }

    vec![LlmMessage::system(system_prompt), LlmMessage::user(user_body)]
}

/// Estimates the post-compaction token footprint of `[system_msg, compacted_handoff_user_msg]` plus active tool schemas.
pub fn estimate_compacted_context_tokens(
    system_message: Option<&LlmMessage>,
    summary: &str,
    tools: Option<&[Value]>,
) -> u64 {
    let mut post_messages = Vec::with_capacity(2);
    if let Some(sys) = system_message {
        post_messages.push(sys.clone());
    }
    post_messages.push(LlmMessage::user(format_compacted_handoff_user_message(
        summary,
    )));
    client::estimate_llm_context_tokens(&post_messages, tools)
}

/// Slices an assistant `MessageDto` to retain only blocks from `start_block_idx..`,
/// reconstructing `thinking`, `content`, and referenced `images` from the remaining blocks.
/// Returns `None` if no blocks remain at or after `start_block_idx`.
pub fn slice_message_blocks_from(mut msg: MessageDto, start_block_idx: usize) -> Option<MessageDto> {
    let clamped = start_block_idx.min(msg.blocks.len());
    let tail_blocks = msg.blocks[clamped..].to_vec();
    if tail_blocks.is_empty() {
        return None;
    }

    let mut thinking = String::new();
    let mut content_parts: Vec<&str> = Vec::new();
    let mut kept_image_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();

    for block in &tail_blocks {
        match block {
            TurnBlock::Thinking { content } => {
                thinking.push_str(content);
            }
            TurnBlock::Content { content } => {
                if !content.is_empty() {
                    content_parts.push(content.as_str());
                }
            }
            TurnBlock::ToolCall { image, images, .. } => {
                if let Some(img) = image {
                    kept_image_ids.insert(img.id.as_str());
                }
                for img in images {
                    kept_image_ids.insert(img.id.as_str());
                }
            }
            TurnBlock::Wakeup { .. } | TurnBlock::Retry { .. } => {}
        }
    }

    msg.thinking = thinking;
    msg.content = content_parts.join("\n\n");
    msg.images.retain(|img| kept_image_ids.contains(img.id.as_str()));
    msg.blocks = tail_blocks;
    Some(msg)
}

/// Runs an asynchronous streaming LLM call (`tools: None`) to generate a complete Self-Handoff
/// document from `params.active_messages`, reporting `StageName::Compacting` and accurate token counts.
pub async fn generate_compaction_handoff(
    params: CompactionRunParams,
    cancel_rx: watch::Receiver<bool>,
    mut on_stage: impl FnMut(StageName) + Send,
) -> Result<CompactionRunOutput, String> {
    let has_non_system = params.active_messages.iter().any(|msg| msg.role != "system");
    if !has_non_system {
        return Err("Nothing to compact yet: chat history is empty".to_string());
    }

    let mut tokens_before = client::estimate_llm_context_tokens(
        &params.active_messages,
        params.tools_for_token_estimate.as_deref(),
    );

    let system_msg = params
        .active_messages
        .iter()
        .find(|msg| msg.role == "system")
        .cloned();

    let mut compaction_messages = params.active_messages;
    strip_transient_context_tails(&mut compaction_messages);

    let has_prior_handoff = messages_contain_prior_handoff(&compaction_messages);
    let handoff_prompt = build_self_handoff_prompt(&params.focus, has_prior_handoff);
    compaction_messages.push(LlmMessage::user(handoff_prompt));

    let (tx, mut rx) = mpsc::channel(STREAM_EVENT_CHANNEL_CAPACITY);
    let stream_task = tokio::spawn(client::stream_chat_with_tools_and_session(
        params.http,
        params.base_url,
        params.api_key,
        params.model,
        params.reasoning,
        compaction_messages,
        None,
        params.session_id,
        cancel_rx,
        tx,
    ));

    let mut raw_summary = String::new();
    let mut thinking = String::new();
    let mut stopped = false;
    let mut stream_error: Option<String> = None;

    while let Some(event) = rx.recv().await {
        match event {
            LlmStreamEvent::StageEntered(_) => {
                on_stage(StageName::Compacting);
            }
            LlmStreamEvent::ThinkingDelta(delta) => {
                thinking.push_str(&delta);
            }
            LlmStreamEvent::ContentDelta(delta) => {
                raw_summary.push_str(&delta);
            }
            LlmStreamEvent::Usage(usage) => {
                if usage.prompt_tokens > 0 {
                    tokens_before = usage.prompt_tokens;
                }
            }
            LlmStreamEvent::ToolCallsReady(_) | LlmStreamEvent::GeneratedImage(_) => {}
            LlmStreamEvent::RetryReset { .. } => {
                raw_summary.clear();
                thinking.clear();
            }
            LlmStreamEvent::Finished {
                stopped: was_stopped,
            } => {
                stopped = was_stopped;
            }
            LlmStreamEvent::Failed(err) => {
                stream_error = Some(err);
            }
        }
    }

    let _ = stream_task.await;

    if let Some(err) = stream_error {
        return Err(err);
    }

    let summary = normalize_handoff_summary(&raw_summary);

    if stopped {
        let tokens_after = if summary.is_empty() {
            0
        } else {
            estimate_compacted_context_tokens(
                system_msg.as_ref(),
                &summary,
                params.tools_for_token_estimate.as_deref(),
            )
        };
        return Ok(CompactionRunOutput {
            summary,
            thinking,
            tokens_before,
            tokens_after,
            stopped: true,
        });
    }

    if summary.trim().is_empty() {
        return Err("Model returned an empty compaction summary".to_string());
    }

    let tokens_after = estimate_compacted_context_tokens(
        system_msg.as_ref(),
        &summary,
        params.tools_for_token_estimate.as_deref(),
    );

    Ok(CompactionRunOutput {
        summary,
        thinking,
        tokens_before,
        tokens_after,
        stopped: false,
    })
}

fn messages_contain_prior_handoff(messages: &[LlmMessage]) -> bool {
    for msg in messages {
        if msg.role == "system" {
            continue;
        }
        let Some(content) = &msg.content else {
            continue;
        };
        match content {
            LlmContent::Text(text) => {
                if text.contains(SELF_HANDOFF_TAG_OPEN) || text.contains(COMPACTED_TAG_OPEN) {
                    return true;
                }
            }
            LlmContent::Parts(parts) => {
                if parts.iter().any(|part| match part {
                    LlmContentPart::Text { text } => {
                        text.contains(SELF_HANDOFF_TAG_OPEN) || text.contains(COMPACTED_TAG_OPEN)
                    }
                    LlmContentPart::ImageUrl { .. } => false,
                }) {
                    return true;
                }
            }
        }
    }
    false
}

fn format_tokens_grouped(n: u64) -> String {
    let digits = n.to_string();
    let len = digits.len();
    let mut out = String::with_capacity(len + len / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn strip_transient_context_tails_cleans_tags_and_inline_meters_without_touching_system_or_code()
    {
        let mut messages = vec![
            LlmMessage::system(
                "System rules mention <context_window> and <active_agents> in prose.",
            ),
            LlmMessage::user(
                "Реализуй фичу компакта\n\n<active_agents>\nActive agents in this session:\n- `@main` [YOU]\n</active_agents>\n\n<context_window>\nCurrent context window: 84,200 / 256,000 tokens (32.9%).\n</context_window>",
            ),
            LlmMessage::tool(
                "call-1",
                "10: let tag = \"<active_agents>\";\n11: let close = \"</active_agents>\";\n\n[context_window: 91,000 / 256,000 tokens (35.5%)]",
            ),
            LlmMessage::user_with_images(
                "Check screenshot\n[context: 95,000 / 256,000 tokens]",
                &["data:image/png;base64,AAAA".to_string()],
            ),
        ];

        strip_transient_context_tails(&mut messages);

        assert_eq!(
            messages[0].text_content(),
            Some("System rules mention <context_window> and <active_agents> in prose.")
        );
        assert_eq!(messages[1].text_content(), Some("Реализуй фичу компакта"));
        assert_eq!(
            messages[2].text_content(),
            Some("10: let tag = \"<active_agents>\";\n11: let close = \"</active_agents>\";")
        );
        assert_eq!(messages[3].text_content(), Some("Check screenshot"));
    }

    #[test]
    fn build_self_handoff_prompt_toggles_focus_and_prior_handoff_merge_sections() {
        let base_prompt = build_self_handoff_prompt("", false);
        assert!(!base_prompt.contains("<compaction_focus>"));
        assert!(!base_prompt.contains("PRIOR HANDOFF MERGE PROTOCOL"));
        for header in [
            "## 1. Mission, Persona & Explicit User Rules",
            "## 2. Completed Work & Verified State",
            "## 3. Codebase Map & Technical Anchors",
            "## 4. Immediate Context & Latest Exchange",
            "## 5. Solved Bugs, Dead Ends & Traps",
            "## 6. Live Runtime State",
            "## 7. Full Intentions, Mental Model & Next Steps Roadmap",
        ] {
            assert!(
                base_prompt.contains(header),
                "missing mandatory section header: {header}"
            );
        }

        let focused_merge_prompt =
            build_self_handoff_prompt("  Preserve SQLite migration 010 and SSE payloads  ", true);
        assert!(focused_merge_prompt.contains("<compaction_focus>"));
        assert!(
            focused_merge_prompt.contains("Preserve SQLite migration 010 and SSE payloads")
        );
        assert!(focused_merge_prompt.contains("PRIOR HANDOFF MERGE PROTOCOL"));
    }

    #[test]
    fn formatting_helpers_avoid_double_wrapping_and_assemble_continuation_messages() {
        let wrapped_by_model = "<self_handoff>\n## 1. Mission, Persona & Explicit User Rules\nKeep Russian.\n</self_handoff>";
        let formatted = format_compacted_handoff_user_message(wrapped_by_model);
        assert!(formatted.starts_with(COMPACTED_TAG_OPEN));
        assert!(formatted.ends_with(COMPACTED_TAG_CLOSE));
        assert_eq!(formatted.matches(SELF_HANDOFF_TAG_OPEN).count(), 1);
        assert_eq!(formatted.matches(SELF_HANDOFF_TAG_CLOSE).count(), 1);

        let cont = build_post_compaction_continuation_messages(
            "SYS_PROMPT".to_string(),
            "## 1. Mission, Persona & Explicit User Rules\nShip it.",
            212_400,
            6_850,
            "<context_window>\nCurrent context window: 6,850 / 256,000 tokens (2.7%).\n</context_window>",
        );
        assert_eq!(cont.len(), 2);
        assert_eq!(cont[0].role, "system");
        assert_eq!(cont[0].text_content(), Some("SYS_PROMPT"));
        assert_eq!(cont[1].role, "user");
        let user_text = cont[1].text_content().expect("user text");
        assert!(user_text.contains(COMPACTED_TAG_OPEN));
        assert!(user_text.contains("212,400 -> 6,850 tokens"));
        assert!(user_text.contains("<context_window>"));
    }

    #[tokio::test]
    async fn generate_compaction_handoff_rejects_empty_history_and_streams_clean_handoff() {
        let (_cancel_tx, cancel_rx) = watch::channel(false);

        let empty_err = generate_compaction_handoff(
            CompactionRunParams {
                http: reqwest::Client::new(),
                base_url: "http://127.0.0.1:9/v1".to_string(),
                api_key: "test-key".to_string(),
                model: "test-model".to_string(),
                reasoning: ReasoningLevel::Medium,
                session_id: None,
                active_messages: vec![LlmMessage::system("Only system")],
                tools_for_token_estimate: None,
                focus: String::new(),
            },
            cancel_rx.clone(),
            |_| {},
        )
        .await
        .expect_err("system-only context must fail");
        assert_eq!(empty_err, "Nothing to compact yet: chat history is empty");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock SSE server");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept request");
            let mut buf = Vec::new();
            let mut temp = [0_u8; 4096];
            let header_end = loop {
                let n = socket.read(&mut temp).await.expect("read headers");
                assert!(n > 0, "unexpected EOF reading headers");
                buf.extend_from_slice(&temp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let content_len = headers
                .lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    if k.eq_ignore_ascii_case("content-length") {
                        v.trim().parse::<usize>().ok()
                    } else {
                        None
                    }
                })
                .expect("content-length header");
            while buf.len() < header_end + content_len {
                let n = socket.read(&mut temp).await.expect("read body");
                assert!(n > 0, "unexpected EOF reading body");
                buf.extend_from_slice(&temp[..n]);
            }
            let body_json: Value =
                serde_json::from_slice(&buf[header_end..header_end + content_len])
                    .expect("parse request JSON");

            assert!(
                body_json.get("tools").is_none(),
                "compaction request must never expose tool definitions"
            );
            let sent_msgs = body_json["messages"].as_array().expect("messages array");
            assert_eq!(sent_msgs.len(), 3);
            assert_eq!(sent_msgs[1]["content"], "Build Compact module");
            assert!(sent_msgs[2]["content"]
                .as_str()
                .expect("handoff prompt")
                .contains("Preserve migration 010"));

            let sse_body = concat!(
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Organizing anchors...\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"## 1. Mission, Persona & Explicit User Rules\\n\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"Ship full context compaction.\"}}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":48200,\"completion_tokens\":310,\"total_tokens\":48510}}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write SSE response");
        });

        let mut observed_stages = Vec::new();
        let output = generate_compaction_handoff(
            CompactionRunParams {
                http: reqwest::Client::new(),
                base_url: format!("http://{addr}/v1"),
                api_key: "test-key".to_string(),
                model: "gemini-4-carbon-high".to_string(),
                reasoning: ReasoningLevel::High,
                session_id: Some("sess-1".to_string()),
                active_messages: vec![
                    LlmMessage::system("System prompt"),
                    LlmMessage::user(
                        "Build Compact module\n\n<context_window>\nCurrent context window: 48,000 / 256,000 tokens (18.8%).\n</context_window>",
                    ),
                ],
                tools_for_token_estimate: None,
                focus: "Preserve migration 010".to_string(),
            },
            cancel_rx,
            |stage| observed_stages.push(stage),
        )
        .await
        .expect("compaction run must succeed");

        server.await.expect("mock server task");

        assert!(!output.stopped);
        assert!(observed_stages.contains(&StageName::Compacting));
        assert_eq!(output.thinking, "Organizing anchors...");
        assert_eq!(
            output.summary,
            "## 1. Mission, Persona & Explicit User Rules\nShip full context compaction."
        );
        assert_eq!(output.tokens_before, 48_200);
        assert!(output.tokens_after > 0 && output.tokens_after < output.tokens_before);
    }
}
