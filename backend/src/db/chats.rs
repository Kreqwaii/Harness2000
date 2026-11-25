use std::collections::{HashMap, HashSet};

use chrono::Utc;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::attachments::{AttachmentStore, PreparedImage};
use crate::error::AppError;
use crate::llm::client::estimate_text_tokens;
use crate::models::{
    AccessMode, ChatSummary, CompactionDto, MessageDto, MessageImageDto, MessageSegment,
    ReasoningLevel, RewindResponse, RuleOverrides, ToolCallDetailResponse, TurnBlock, TurnTimings,
    UpdateChatRequest,
};

#[derive(sqlx::FromRow)]
pub(crate) struct ChatRow {
    pub id: String,
    pub title: String,
    pub provider_id: Option<String>,
    pub model: String,
    pub reasoning: String,
    pub project_id: Option<String>,
    pub status: String,
    pub root_chat_id: Option<String>,
    pub parent_chat_id: Option<String>,
    pub agent_name: Option<String>,
    pub agent_role: String,
    pub read_only: i64,
    pub access_mode: String,
    pub can_spawn: i64,
    pub can_create_chat: i64,
    pub include_rules: i64,
    pub rule_profile: Option<String>,
    pub rule_overrides_json: Option<String>,
    pub allowed_tools_json: Option<String>,
    pub denied_tools_json: Option<String>,
    pub enabled_mcp_servers_json: String,
    pub spawned_on_root_seq: Option<i64>,
    pub spawned_on_tool_call_id: Option<String>,
    pub is_side_chat: i64,
    pub auto_delete_on_finish: i64,
    pub no_tools: i64,
    pub context_tokens: i64,
    pub pinned_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

pub(crate) const CHAT_SELECT_COLUMNS: &str =
    "id, title, provider_id, model, reasoning, project_id, status, root_chat_id, parent_chat_id, agent_name, agent_role, read_only, access_mode, can_spawn, can_create_chat, include_rules, rule_profile, rule_overrides_json, allowed_tools_json, denied_tools_json, enabled_mcp_servers_json, spawned_on_root_seq, spawned_on_tool_call_id, is_side_chat, auto_delete_on_finish, no_tools, context_tokens, pinned_at, created_at, updated_at";

pub(crate) fn normalize_rule_profile(raw: Option<String>) -> Option<String> {
    raw.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

pub(crate) fn normalize_rule_overrides(raw: Option<RuleOverrides>) -> Option<RuleOverrides> {
    let ov = raw?;
    let clean_vec = |items: Vec<String>| -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in items {
            let trimmed = item.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
        out
    };
    let cleaned = RuleOverrides {
        add: clean_vec(ov.add),
        exclude: clean_vec(ov.exclude),
    };
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

pub(crate) fn parse_rule_overrides(raw: Option<&str>) -> Option<RuleOverrides> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = serde_json::from_str::<RuleOverrides>(trimmed).ok()?;
    normalize_rule_overrides(Some(parsed))
}

pub(crate) fn serialize_rule_overrides(
    overrides: &Option<RuleOverrides>,
) -> Result<Option<String>, AppError> {
    match overrides {
        Some(ov) if !ov.is_empty() => serde_json::to_string(ov)
            .map(Some)
            .map_err(|e| AppError::Internal(format!("Failed to serialize rule_overrides: {e}"))),
        _ => Ok(None),
    }
}

#[derive(sqlx::FromRow)]
struct ChatOriginMetaRow {
    parent_chat_id: Option<String>,
    spawned_on_root_seq: Option<i64>,
    is_side_chat: i64,
}

#[derive(sqlx::FromRow)]
struct MessageRow {
    id: String,
    chat_id: String,
    seq: i64,
    role: String,
    thinking: String,
    content: String,
    segments_json: Option<String>,
    blocks_json: Option<String>,
    wakeup_source: Option<String>,
    origin_root_seq: Option<i64>,
    timings_json: Option<String>,
    stopped: i64,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct MessageAttachmentRow {
    id: String,
    message_id: String,
    filename: String,
    mime_type: String,
}

#[derive(sqlx::FromRow)]
struct RewindAttachmentRow {
    message_seq: i64,
    filename: String,
    mime_type: String,
    storage_rel_path: String,
}

#[derive(sqlx::FromRow)]
struct RewindTargetRow {
    role: String,
    content: String,
    segments_json: Option<String>,
}

#[derive(sqlx::FromRow)]
struct CompactionRow {
    id: String,
    chat_id: String,
    after_seq: i64,
    after_block_idx: Option<i64>,
    focus: String,
    summary: String,
    tokens_before: i64,
    tokens_after: i64,
    created_at: String,
}

impl From<CompactionRow> for CompactionDto {
    fn from(row: CompactionRow) -> Self {
        Self {
            id: row.id,
            chat_id: row.chat_id,
            after_seq: row.after_seq,
            after_block_idx: row
                .after_block_idx
                .and_then(|idx| usize::try_from(idx).ok()),
            focus: row.focus,
            summary: row.summary,
            tokens_before: row.tokens_before.max(0) as u64,
            tokens_after: row.tokens_after.max(0) as u64,
            created_at: row.created_at,
        }
    }
}

impl From<ChatRow> for ChatSummary {
    fn from(row: ChatRow) -> Self {
        let allowed_tools = row
            .allowed_tools_json
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok());
        let denied_tools = row
            .denied_tools_json
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok());
        let enabled_mcp_servers = serde_json::from_str::<Vec<String>>(
            row.enabled_mcp_servers_json.trim(),
        )
        .unwrap_or_default();
        let rule_profile = normalize_rule_profile(row.rule_profile);
        let rule_overrides = parse_rule_overrides(row.rule_overrides_json.as_deref());

        Self {
            id: row.id,
            title: row.title,
            provider_id: row.provider_id,
            model: row.model,
            reasoning: ReasoningLevel::from_db(&row.reasoning),
            project_id: row.project_id,
            status: row.status,
            root_chat_id: row.root_chat_id,
            parent_chat_id: row.parent_chat_id,
            agent_name: row.agent_name,
            agent_role: row.agent_role,
            read_only: row.read_only != 0,
            access_mode: AccessMode::from_str_lossy(&row.access_mode),
            can_spawn: row.can_spawn != 0,
            can_create_chat: row.can_create_chat != 0,
            include_rules: row.include_rules != 0,
            rule_profile,
            rule_overrides,
            allowed_tools,
            denied_tools,
            enabled_mcp_servers,
            spawned_on_root_seq: row.spawned_on_root_seq,
            spawned_on_tool_call_id: row.spawned_on_tool_call_id,
            is_side_chat: row.is_side_chat != 0,
            auto_delete_on_finish: row.auto_delete_on_finish != 0,
            no_tools: row.no_tools != 0,
            context_tokens: row.context_tokens.max(0) as u64,
            pinned_at: row.pinned_at,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

fn row_to_message_dto(
    row: MessageRow,
    images: Vec<MessageImageDto>,
) -> Result<MessageDto, AppError> {
    let segments = match row.segments_json {
        Some(ref raw) if !raw.trim().is_empty() => {
            serde_json::from_str::<Vec<MessageSegment>>(raw).map_err(|e| {
                AppError::Internal(format!(
                    "Failed to deserialize segments for message '{}': {e}",
                    row.id
                ))
            })?
        }
        _ => Vec::new(),
    };

    let blocks = match row.blocks_json {
        Some(ref raw) if !raw.trim().is_empty() => {
            serde_json::from_str::<Vec<TurnBlock>>(raw).map_err(|e| {
                AppError::Internal(format!(
                    "Failed to deserialize blocks for message '{}': {e}",
                    row.id
                ))
            })?
        }
        _ => Vec::new(),
    };

    let timings = match row.timings_json {
        Some(ref raw) if !raw.trim().is_empty() => {
            let parsed = serde_json::from_str::<TurnTimings>(raw).map_err(|e| {
                AppError::Internal(format!(
                    "Failed to deserialize timings for message '{}': {e}",
                    row.id
                ))
            })?;
            Some(parsed)
        }
        _ => None,
    };

    Ok(MessageDto {
        id: row.id,
        chat_id: row.chat_id,
        seq: row.seq,
        role: row.role,
        thinking: row.thinking,
        content: row.content,
        segments,
        images,
        blocks,
        wakeup_source: row.wakeup_source,
        origin_root_seq: row.origin_root_seq,
        timings,
        stopped: row.stopped != 0,
        file_changes: Vec::new(),
        created_at: row.created_at,
    })
}

async fn load_chat_images_map(
    executor: impl sqlx::Executor<'_, Database = sqlx::Sqlite>,
    chat_id: &str,
) -> Result<HashMap<String, Vec<MessageImageDto>>, AppError> {
    let rows = sqlx::query_as::<_, MessageAttachmentRow>(
        "SELECT ma.id, ma.message_id, ma.filename, ma.mime_type
         FROM message_attachments ma
         JOIN messages m ON m.id = ma.message_id
         WHERE ma.chat_id = ? AND m.role = 'user'
         ORDER BY ma.message_seq ASC, ma.sort_order ASC",
    )
    .bind(chat_id)
    .fetch_all(executor)
    .await?;

    let mut map: HashMap<String, Vec<MessageImageDto>> = HashMap::new();
    for row in rows {
        let dto = MessageImageDto {
            url: AttachmentStore::attachment_url(&row.id),
            id: row.id,
            filename: row.filename,
            mime_type: row.mime_type,
        };
        map.entry(row.message_id).or_default().push(dto);
    }
    Ok(map)
}

async fn ensure_project_exists(pool: &SqlitePool, project_id: &str) -> Result<(), AppError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM projects WHERE id = ?")
        .bind(project_id)
        .fetch_optional(pool)
        .await?;

    if exists.is_none() {
        return Err(AppError::NotFound(format!(
            "Project '{project_id}' not found"
        )));
    }

    Ok(())
}

/// Lists all main root chats with pinned chats first (most recently pinned on top), then most recently active.
pub async fn list_chats(pool: &SqlitePool) -> Result<Vec<ChatSummary>, AppError> {
    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         WHERE parent_chat_id IS NULL AND is_side_chat = 0
         ORDER BY (pinned_at IS NOT NULL) DESC, pinned_at DESC, updated_at DESC, created_at DESC"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query).fetch_all(pool).await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

const SEARCH_PROMPT_MIN_CHARS: usize = 3;
const SEARCH_SNIPPET_BEFORE_CHARS: usize = 36;
const SEARCH_SNIPPET_AFTER_CHARS: usize = 84;
const SEARCH_DEFAULT_LIMIT: usize = 50;
const SEARCH_MAX_LIMIT: usize = 100;

#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatSearchResult {
    pub id: String,
    pub title: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub is_side_chat: bool,
    pub root_chat_id: Option<String>,
    pub root_chat_title: Option<String>,
    pub status: String,
    pub updated_at: String,
    pub created_at: String,
    pub match_source: String,
    pub matched_snippet: Option<String>,
}

#[derive(sqlx::FromRow)]
struct SearchChatRow {
    id: String,
    title: String,
    project_id: Option<String>,
    project_name: Option<String>,
    is_side_chat: i64,
    root_chat_id: Option<String>,
    root_chat_title: Option<String>,
    status: String,
    updated_at: String,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct SearchPromptRow {
    chat_id: String,
    content: String,
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(512));
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn find_first_token_char_index(text: &str, tokens: &[String]) -> Option<usize> {
    let mut lowered = String::with_capacity(text.len());
    let mut byte_to_char: Vec<usize> = Vec::with_capacity(text.len());
    for (char_idx, ch) in text.chars().enumerate() {
        for lower_ch in ch.to_lowercase() {
            lowered.push(lower_ch);
            byte_to_char.resize(lowered.len(), char_idx);
        }
    }

    let mut best_byte: Option<usize> = None;
    for token in tokens {
        if token.is_empty() {
            continue;
        }
        if let Some(pos) = lowered.find(token.as_str()) {
            best_byte = Some(match best_byte {
                Some(prev) => prev.min(pos),
                None => pos,
            });
        }
    }
    best_byte.and_then(|b| byte_to_char.get(b).copied())
}

fn extract_match_snippet(content: &str, tokens: &[String]) -> String {
    let collapsed = collapse_whitespace(content);
    if collapsed.is_empty() {
        return String::new();
    }

    let char_starts: Vec<usize> = collapsed.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_starts.len();
    let match_char = find_first_token_char_index(&collapsed, tokens).unwrap_or(0);

    let mut start_char = match_char.saturating_sub(SEARCH_SNIPPET_BEFORE_CHARS);
    let mut end_char = (match_char + SEARCH_SNIPPET_AFTER_CHARS).min(total_chars);

    if start_char > 0 {
        let search_limit = (start_char + 12).min(match_char);
        let bytes = collapsed.as_bytes();
        for idx in start_char..search_limit {
            if bytes[char_starts[idx]] == b' ' && idx + 1 < match_char {
                start_char = idx + 1;
                break;
            }
        }
    }

    if end_char < total_chars {
        let min_end = (match_char + 16).min(end_char);
        let search_floor = end_char.saturating_sub(12).max(min_end);
        let bytes = collapsed.as_bytes();
        for idx in (search_floor..end_char).rev() {
            if bytes[char_starts[idx]] == b' ' {
                end_char = idx;
                break;
            }
        }
    }

    let start_byte = char_starts.get(start_char).copied().unwrap_or(0);
    let end_byte = char_starts.get(end_char).copied().unwrap_or(collapsed.len());
    let slice = collapsed[start_byte..end_byte].trim();

    let mut out = String::with_capacity(slice.len() + 6);
    if start_char > 0 {
        out.push('…');
    }
    out.push_str(slice);
    if end_char < total_chars {
        out.push('…');
    }
    out
}

fn title_has_prefix_match(title_lower: &str, query_lower: &str, first_token: &str) -> bool {
    if title_lower.starts_with(query_lower) {
        return true;
    }
    title_lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| !word.is_empty() && word.starts_with(first_token))
}

fn score_chat_match(
    title_lower: &str,
    query_lower: &str,
    tokens: &[String],
    search_prompts: bool,
    prompts: &[String],
) -> Option<(u8, &'static str, Option<String>)> {
    let first_token = tokens.first()?.as_str();
    let mut title_matched = vec![false; tokens.len()];
    for (idx, token) in tokens.iter().enumerate() {
        if title_lower.contains(token.as_str()) {
            title_matched[idx] = true;
        }
    }

    let title_all = title_matched.iter().all(|&m| m);
    let title_any = title_matched.iter().any(|&m| m);
    let prefix = title_has_prefix_match(title_lower, query_lower, first_token);

    if title_all {
        let rank = if prefix { 0 } else { 1 };
        return Some((rank, "title", None));
    }

    if !search_prompts || prompts.is_empty() {
        return None;
    }

    let missing_tokens: Vec<String> = tokens
        .iter()
        .enumerate()
        .filter(|(i, _)| !title_matched[*i])
        .map(|(_, t)| t.clone())
        .collect();

    let mut covered = title_matched.clone();
    let mut best_single_all: Option<&str> = None;
    let mut best_missing_all: Option<&str> = None;
    let mut best_partial: Option<(&str, usize)> = None;

    for prompt in prompts {
        let prompt_lower = prompt.to_lowercase();
        let mut hit_all_tokens = true;
        let mut hit_all_missing = true;
        let mut hit_missing_count = 0usize;

        for (idx, token) in tokens.iter().enumerate() {
            let contains = prompt_lower.contains(token.as_str());
            if contains {
                covered[idx] = true;
                if !title_matched[idx] {
                    hit_missing_count += 1;
                }
            } else {
                hit_all_tokens = false;
                if !title_matched[idx] {
                    hit_all_missing = false;
                }
            }
        }

        if hit_all_tokens && best_single_all.is_none() {
            best_single_all = Some(prompt.as_str());
        }
        if hit_all_missing && best_missing_all.is_none() {
            best_missing_all = Some(prompt.as_str());
        }
        if hit_missing_count > 0 {
            let replace = match best_partial {
                Some((_, best_cnt)) => hit_missing_count > best_cnt,
                None => true,
            };
            if replace {
                best_partial = Some((prompt.as_str(), hit_missing_count));
            }
        }
    }

    if !covered.iter().all(|&m| m) {
        return None;
    }

    let chosen_prompt = best_single_all
        .or(best_missing_all)
        .or_else(|| best_partial.map(|(p, _)| p))?;
    let snippet_tokens = if missing_tokens.is_empty() {
        tokens
    } else {
        &missing_tokens
    };
    let snippet = extract_match_snippet(chosen_prompt, snippet_tokens);

    if title_any {
        Some((2, "both", Some(snippet)))
    } else if best_single_all.is_some() {
        Some((3, "prompt", Some(snippet)))
    } else {
        Some((4, "prompt", Some(snippet)))
    }
}

/// Searches main chats and `/btw` side chats by title and (for queries >= 3 chars) user prompts.
pub async fn search_chats(
    pool: &SqlitePool,
    raw_query: &str,
    limit: Option<usize>,
) -> Result<Vec<ChatSearchResult>, AppError> {
    let max_results = limit
        .unwrap_or(SEARCH_DEFAULT_LIMIT)
        .clamp(1, SEARCH_MAX_LIMIT);
    let trimmed = raw_query.trim();

    let rows = sqlx::query_as::<_, SearchChatRow>(
        "SELECT c.id,
                c.title,
                COALESCE(c.project_id, root.project_id) AS project_id,
                p.name AS project_name,
                c.is_side_chat,
                c.root_chat_id,
                root.title AS root_chat_title,
                c.status,
                c.updated_at,
                c.created_at
         FROM chats c
         LEFT JOIN chats root ON root.id = c.root_chat_id
         LEFT JOIN projects p ON p.id = COALESCE(c.project_id, root.project_id)
         WHERE (c.parent_chat_id IS NULL AND c.is_side_chat = 0)
            OR c.is_side_chat = 1
         ORDER BY c.updated_at DESC, c.created_at DESC",
    )
    .fetch_all(pool)
    .await?;

    if trimmed.is_empty() {
        return Ok(rows
            .into_iter()
            .take(max_results)
            .map(|r| ChatSearchResult {
                id: r.id,
                title: r.title,
                project_id: r.project_id,
                project_name: r.project_name,
                is_side_chat: r.is_side_chat != 0,
                root_chat_id: r.root_chat_id,
                root_chat_title: r.root_chat_title,
                status: r.status,
                updated_at: r.updated_at,
                created_at: r.created_at,
                match_source: "recent".to_string(),
                matched_snippet: None,
            })
            .collect());
    }

    let query_lower = trimmed.to_lowercase();
    let tokens: Vec<String> = query_lower
        .split_whitespace()
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect();
    if tokens.is_empty() {
        return Ok(Vec::new());
    }

    let search_prompts = trimmed.chars().count() >= SEARCH_PROMPT_MIN_CHARS;
    let mut prompts_by_chat: HashMap<String, Vec<String>> = HashMap::new();
    if search_prompts {
        let prompt_rows = sqlx::query_as::<_, SearchPromptRow>(
            "SELECT m.chat_id, m.content
             FROM messages m
             INNER JOIN chats c ON c.id = m.chat_id
             WHERE m.role = 'user'
               AND m.wakeup_source IS NULL
               AND ((c.parent_chat_id IS NULL AND c.is_side_chat = 0) OR c.is_side_chat = 1)
             ORDER BY m.chat_id, m.seq DESC",
        )
        .fetch_all(pool)
        .await?;

        for row in prompt_rows {
            if !row.content.trim().is_empty() {
                prompts_by_chat
                    .entry(row.chat_id)
                    .or_default()
                    .push(row.content);
            }
        }
    }

    let mut ranked: Vec<(u8, usize, ChatSearchResult)> = Vec::new();
    for (order_idx, r) in rows.into_iter().enumerate() {
        let display_title = if r.title.trim().is_empty() {
            if r.is_side_chat != 0 {
                "Side Chat"
            } else {
                "New Chat"
            }
        } else {
            r.title.as_str()
        };
        let title_lower = display_title.to_lowercase();
        let prompts = prompts_by_chat
            .get(&r.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        if let Some((tier, source, snippet)) =
            score_chat_match(&title_lower, &query_lower, &tokens, search_prompts, prompts)
        {
            ranked.push((
                tier,
                order_idx,
                ChatSearchResult {
                    id: r.id,
                    title: r.title,
                    project_id: r.project_id,
                    project_name: r.project_name,
                    is_side_chat: r.is_side_chat != 0,
                    root_chat_id: r.root_chat_id,
                    root_chat_title: r.root_chat_title,
                    status: r.status,
                    updated_at: r.updated_at,
                    created_at: r.created_at,
                    match_source: source.to_string(),
                    matched_snippet: snippet,
                },
            ));
        }
    }

    ranked.sort_by_key(|(tier, order_idx, _)| (*tier, *order_idx));
    Ok(ranked
        .into_iter()
        .take(max_results)
        .map(|(_, _, item)| item)
        .collect())
}

/// Loads the frozen context snapshot messages stored on a `/btw` side chat (empty for regular chats).
pub async fn get_chat_snapshot_messages(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Vec<MessageDto>, AppError> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT snapshot_messages_json FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(pool)
            .await?
            .flatten();

    let Some(json_str) = raw.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(Vec::new());
    };

    serde_json::from_str::<Vec<MessageDto>>(json_str).map_err(|e| {
        AppError::Internal(format!(
            "Failed to deserialize snapshot_messages_json for chat '{chat_id}': {e}"
        ))
    })
}

/// Fetches a single chat summary (root or subagent) by ID.
pub async fn get_chat(pool: &SqlitePool, id: &str) -> Result<ChatSummary, AppError> {
    let query = format!("SELECT {CHAT_SELECT_COLUMNS} FROM chats WHERE id = ?");
    let row = sqlx::query_as::<_, ChatRow>(&query)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Chat '{id}' not found")))?;

    Ok(ChatSummary::from(row))
}

/// Creates a new idle chat with the specified provider, model, reasoning level, and optional project.
#[allow(dead_code)]
pub async fn create_chat(
    pool: &SqlitePool,
    provider_id: Option<String>,
    model: String,
    reasoning: ReasoningLevel,
    project_id: Option<String>,
) -> Result<ChatSummary, AppError> {
    create_chat_with_options(pool, "", provider_id, model, reasoning, project_id, None, None).await
}

/// Creates a new idle standalone chat with an explicit initial title (empty for auto-titled UI chats).
#[allow(dead_code)]
pub async fn create_chat_with_title(
    pool: &SqlitePool,
    title: &str,
    provider_id: Option<String>,
    model: String,
    reasoning: ReasoningLevel,
    project_id: Option<String>,
) -> Result<ChatSummary, AppError> {
    create_chat_with_options(
        pool,
        title,
        provider_id,
        model,
        reasoning,
        project_id,
        None,
        None,
    )
    .await
}

/// Creates a new idle standalone chat with explicit initial title, rule profile, and rule overrides.
#[allow(clippy::too_many_arguments)]
pub async fn create_chat_with_options(
    pool: &SqlitePool,
    title: &str,
    provider_id: Option<String>,
    model: String,
    reasoning: ReasoningLevel,
    project_id: Option<String>,
    rule_profile: Option<String>,
    rule_overrides: Option<RuleOverrides>,
) -> Result<ChatSummary, AppError> {
    create_chat_with_access_mode(
        pool,
        title,
        provider_id,
        model,
        reasoning,
        project_id,
        rule_profile,
        rule_overrides,
        AccessMode::All,
    )
    .await
}

/// Creates a new idle standalone chat with explicit initial title, rule profile, rule overrides, and access mode.
#[allow(clippy::too_many_arguments)]
pub async fn create_chat_with_access_mode(
    pool: &SqlitePool,
    title: &str,
    provider_id: Option<String>,
    model: String,
    reasoning: ReasoningLevel,
    project_id: Option<String>,
    rule_profile: Option<String>,
    rule_overrides: Option<RuleOverrides>,
    access_mode: AccessMode,
) -> Result<ChatSummary, AppError> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let title = title.trim().to_string();
    let provider_id = provider_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = model.trim().to_string();
    let project_id = project_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let rule_profile = normalize_rule_profile(rule_profile);
    let rule_overrides = normalize_rule_overrides(rule_overrides);
    let rule_overrides_json = serialize_rule_overrides(&rule_overrides)?;

    if let Some(ref pid) = project_id {
        ensure_project_exists(pool, pid).await?;
    }

    let _write_guard = crate::db::acquire_write_guard().await;
    sqlx::query(
        "INSERT INTO chats (id, title, provider_id, model, reasoning, project_id, status, access_mode, can_create_chat, rule_profile, rule_overrides_json, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, 'idle', ?, 1, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&title)
    .bind(&provider_id)
    .bind(&model)
    .bind(reasoning.as_str())
    .bind(&project_id)
    .bind(access_mode.as_str())
    .bind(&rule_profile)
    .bind(&rule_overrides_json)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;

    Ok(ChatSummary {
        id,
        title,
        provider_id,
        model,
        reasoning,
        project_id,
        status: "idle".to_string(),
        root_chat_id: None,
        parent_chat_id: None,
        agent_name: None,
        agent_role: String::new(),
        read_only: false,
        access_mode,
        can_spawn: true,
        can_create_chat: true,
        include_rules: true,
        rule_profile,
        rule_overrides,
        allowed_tools: None,
        denied_tools: None,
        enabled_mcp_servers: Vec::new(),
        spawned_on_root_seq: None,
        spawned_on_tool_call_id: None,
        is_side_chat: false,
        auto_delete_on_finish: false,
        no_tools: false,
        context_tokens: 0,
        pinned_at: None,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Updates chat metadata without altering `updated_at` so model/title tweaks do not reorder chats.
pub async fn update_chat(
    pool: &SqlitePool,
    id: &str,
    req: &UpdateChatRequest,
) -> Result<ChatSummary, AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let mut chat = get_chat(pool, id).await?;

    if let Some(ref title) = req.title {
        chat.title = title.trim().to_string();
    }
    if let Some(ref pid) = req.provider_id {
        let trimmed = pid.trim();
        chat.provider_id = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
    }
    if let Some(ref model) = req.model {
        chat.model = model.trim().to_string();
    }
    if let Some(reasoning) = req.reasoning {
        chat.reasoning = reasoning;
    }
    if let Some(ref pid) = req.project_id {
        let trimmed = pid.trim();
        if trimmed.is_empty() {
            chat.project_id = None;
        } else {
            ensure_project_exists(pool, trimmed).await?;
            chat.project_id = Some(trimmed.to_string());
        }
    }

    if let Some(pinned) = req.pinned {
        if pinned && !chat.is_root_chat() && !chat.is_side_chat {
            return Err(AppError::BadRequest(
                "Only root chats and /btw side chats can be pinned".to_string(),
            ));
        }
        chat.pinned_at = if pinned {
            chat.pinned_at.or_else(|| Some(Utc::now().to_rfc3339()))
        } else {
            None
        };
    }

    if let Some(ref profile) = req.rule_profile {
        chat.rule_profile = normalize_rule_profile(Some(profile.clone()));
    }
    if let Some(ref overrides) = req.rule_overrides {
        chat.rule_overrides = normalize_rule_overrides(Some(overrides.clone()));
    }
    if let Some(access_mode) = req.access_mode {
        chat.access_mode = access_mode;
    }
    let rule_overrides_json = serialize_rule_overrides(&chat.rule_overrides)?;

    sqlx::query(
        "UPDATE chats SET title = ?, provider_id = ?, model = ?, reasoning = ?, project_id = ?, pinned_at = ?, rule_profile = ?, rule_overrides_json = ?, access_mode = ? WHERE id = ?",
    )
    .bind(&chat.title)
    .bind(&chat.provider_id)
    .bind(&chat.model)
    .bind(chat.reasoning.as_str())
    .bind(&chat.project_id)
    .bind(&chat.pinned_at)
    .bind(&chat.rule_profile)
    .bind(&rule_overrides_json)
    .bind(chat.access_mode.as_str())
    .bind(id)
    .execute(pool)
    .await?;

    Ok(chat)
}

/// Reads a chat's persisted access mode (`all` or `read_only`).
pub async fn get_chat_access_mode(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<AccessMode, AppError> {
    let raw: Option<String> = sqlx::query_scalar("SELECT access_mode FROM chats WHERE id = ?")
        .bind(chat_id)
        .fetch_optional(pool)
        .await?;

    let Some(raw) = raw else {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    };
    Ok(AccessMode::from_str_lossy(&raw))
}

/// Sets a chat's generation status (`'idle'` or `'generating'`).
pub async fn set_chat_status(pool: &SqlitePool, id: &str, status: &str) -> Result<(), AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let result = sqlx::query("UPDATE chats SET status = ? WHERE id = ?")
        .bind(status)
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{id}' not found")));
    }

    Ok(())
}

/// Sets the chat title only when the current title is empty or whitespace.
pub async fn set_chat_title_if_empty(
    pool: &SqlitePool,
    id: &str,
    title: &str,
) -> Result<bool, AppError> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }

    let _write_guard = crate::db::acquire_write_guard().await;
    let result = sqlx::query("UPDATE chats SET title = ? WHERE id = ? AND TRIM(title) = ''")
        .bind(trimmed)
        .bind(id)
        .execute(pool)
        .await?;

    Ok(result.rows_affected() > 0)
}

/// Deletes a chat and its cascaded messages by ID.
pub async fn delete_chat(pool: &SqlitePool, id: &str) -> Result<(), AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let result = sqlx::query("DELETE FROM chats WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{id}' not found")));
    }

    Ok(())
}

/// Updates the persisted context token estimate on a chat without altering `updated_at`.
pub async fn update_chat_context_tokens(
    pool: &SqlitePool,
    chat_id: &str,
    context_tokens: u64,
) -> Result<(), AppError> {
    let clamped = context_tokens.min(i64::MAX as u64) as i64;
    let _write_guard = crate::db::acquire_write_guard().await;
    sqlx::query("UPDATE chats SET context_tokens = ? WHERE id = ?")
        .bind(clamped)
        .bind(chat_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Reads the persisted per-chat enabled MCP server IDs list (empty by default).
pub async fn get_chat_enabled_mcp_servers(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Vec<String>, AppError> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT enabled_mcp_servers_json FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(pool)
            .await?;

    let Some(raw) = raw else {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    };
    Ok(serde_json::from_str::<Vec<String>>(raw.trim()).unwrap_or_default())
}

/// Replaces a chat's enabled MCP server IDs list (deduplicated, order-preserving) and returns the updated summary.
pub async fn update_chat_enabled_mcp_servers(
    pool: &SqlitePool,
    chat_id: &str,
    servers: &[String],
) -> Result<ChatSummary, AppError> {
    let mut seen = std::collections::HashSet::new();
    let cleaned: Vec<String> = servers
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && seen.insert((*s).to_string()))
        .map(str::to_string)
        .collect();
    let encoded = serde_json::to_string(&cleaned).map_err(|e| {
        AppError::Internal(format!("Failed to serialize enabled_mcp_servers: {e}"))
    })?;
    let now = Utc::now().to_rfc3339();
    {
        let _write_guard = crate::db::acquire_write_guard().await;
        let res = sqlx::query(
            "UPDATE chats SET enabled_mcp_servers_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&encoded)
        .bind(&now)
        .bind(chat_id)
        .execute(pool)
        .await?;
        if res.rows_affected() == 0 {
            return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
        }
    }
    get_chat(pool, chat_id).await
}

/// Inserts a context compaction checkpoint in a transaction and updates `chats.context_tokens` and `chats.updated_at`.
#[allow(clippy::too_many_arguments)]
pub async fn insert_compaction(
    pool: &SqlitePool,
    chat_id: &str,
    after_seq: i64,
    after_block_idx: Option<usize>,
    focus: &str,
    summary: &str,
    tokens_before: u64,
    tokens_after: u64,
) -> Result<CompactionDto, AppError> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let focus_trimmed = focus.trim().to_string();
    let summary_trimmed = summary.trim().to_string();
    let block_idx_db = after_block_idx.map(|idx| idx.min(i64::MAX as usize) as i64);
    let before_db = tokens_before.min(i64::MAX as u64) as i64;
    let after_db = tokens_after.min(i64::MAX as u64) as i64;

    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let updated = sqlx::query(
        "UPDATE chats SET context_tokens = ?, updated_at = ? WHERE id = ?",
    )
    .bind(after_db)
    .bind(&now)
    .bind(chat_id)
    .execute(&mut *tx)
    .await?;

    if updated.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    sqlx::query(
        "INSERT INTO chat_compactions
            (id, chat_id, after_seq, after_block_idx, focus, summary, tokens_before, tokens_after, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(chat_id)
    .bind(after_seq)
    .bind(block_idx_db)
    .bind(&focus_trimmed)
    .bind(&summary_trimmed)
    .bind(before_db)
    .bind(after_db)
    .bind(&now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(CompactionDto {
        id,
        chat_id: chat_id.to_string(),
        after_seq,
        after_block_idx,
        focus: focus_trimmed,
        summary: summary_trimmed,
        tokens_before,
        tokens_after,
        created_at: now,
    })
}

/// Lists all compactions for `chat_id` in chronological application order (mid-message block compactions precede full-message compactions at the same `after_seq`).
pub async fn list_compactions(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Vec<CompactionDto>, AppError> {
    let rows = sqlx::query_as::<_, CompactionRow>(
        "SELECT id, chat_id, after_seq, after_block_idx, focus, summary, tokens_before, tokens_after, created_at
         FROM chat_compactions
         WHERE chat_id = ?
         ORDER BY after_seq ASC, COALESCE(after_block_idx, 2147483647) ASC, created_at ASC, rowid ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(CompactionDto::from).collect())
}

/// Returns the most recent compaction checkpoint for `chat_id`, if any.
pub async fn get_latest_compaction(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Option<CompactionDto>, AppError> {
    let row = sqlx::query_as::<_, CompactionRow>(
        "SELECT id, chat_id, after_seq, after_block_idx, focus, summary, tokens_before, tokens_after, created_at
         FROM chat_compactions
         WHERE chat_id = ?
         ORDER BY after_seq DESC, COALESCE(after_block_idx, 2147483647) DESC, created_at DESC, rowid DESC
         LIMIT 1",
    )
    .bind(chat_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(CompactionDto::from))
}

fn estimate_turn_block_tokens(block: &TurnBlock) -> u64 {
    match block {
        TurnBlock::Thinking { content } | TurnBlock::Content { content } => {
            estimate_text_tokens(content)
        }
        TurnBlock::ToolCall {
            name,
            arguments,
            result,
            ..
        } => {
            let mut sum = estimate_text_tokens(name).saturating_add(estimate_text_tokens(arguments));
            if let Some(res) = result {
                sum = sum.saturating_add(estimate_text_tokens(res));
            }
            sum.saturating_add(8)
        }
        TurnBlock::Wakeup { content, .. } => estimate_text_tokens(content).saturating_add(4),
        TurnBlock::Retry { .. } => 0,
    }
}

fn estimate_message_dto_tokens(msg: &MessageDto) -> u64 {
    let mut sum = 4_u64;
    if !msg.blocks.is_empty() {
        for block in &msg.blocks {
            sum = sum.saturating_add(estimate_turn_block_tokens(block));
        }
    } else {
        sum = sum
            .saturating_add(estimate_text_tokens(&msg.thinking))
            .saturating_add(estimate_text_tokens(&msg.content));
    }
    sum = sum.saturating_add((msg.images.len() as u64) * 1_000);
    sum
}

const BASE_SYSTEM_AND_TOOLS_TOKENS: u64 = 3_200;

pub(crate) fn estimate_persisted_chat_tokens(
    messages: &[MessageDto],
    compactions: &[CompactionDto],
) -> u64 {
    estimate_persisted_chat_tokens_with_snapshot(&[], messages, compactions)
}

pub(crate) fn estimate_persisted_chat_tokens_with_snapshot(
    snapshot_messages: &[MessageDto],
    messages: &[MessageDto],
    compactions: &[CompactionDto],
) -> u64 {
    if snapshot_messages.is_empty() && messages.is_empty() && compactions.is_empty() {
        return 0;
    }

    if let Some(latest) = compactions.last() {
        let mut total = if latest.tokens_after > 0 {
            latest.tokens_after
        } else {
            BASE_SYSTEM_AND_TOOLS_TOKENS.saturating_add(estimate_text_tokens(&latest.summary))
        };

        for msg in messages {
            if msg.seq < latest.after_seq {
                continue;
            }
            if msg.seq == latest.after_seq {
                if let Some(after_idx) = latest.after_block_idx {
                    for block in msg.blocks.iter().skip(after_idx) {
                        total = total.saturating_add(estimate_turn_block_tokens(block));
                    }
                }
                continue;
            }
            total = total.saturating_add(estimate_message_dto_tokens(msg));
        }
        return total;
    }

    let snapshot_tokens = snapshot_messages
        .iter()
        .fold(0_u64, |acc, msg| acc.saturating_add(estimate_message_dto_tokens(msg)));
    let msg_tokens = messages
        .iter()
        .fold(0_u64, |acc, msg| acc.saturating_add(estimate_message_dto_tokens(msg)));
    BASE_SYSTEM_AND_TOOLS_TOKENS
        .saturating_add(snapshot_tokens)
        .saturating_add(msg_tokens)
}

/// Backfills `chats.context_tokens` for any existing non-empty chats (including `/btw` side chats)
/// whose `context_tokens` is still `0` (e.g. after the `010_context_compact.sql` migration).
pub async fn backfill_missing_context_tokens(pool: &SqlitePool) -> Result<usize, AppError> {
    let candidate_ids: Vec<String> = sqlx::query_scalar(
        "SELECT c.id
         FROM chats c
         WHERE c.context_tokens <= 0
           AND (
               EXISTS (SELECT 1 FROM messages m WHERE m.chat_id = c.id)
               OR EXISTS (SELECT 1 FROM chat_compactions cc WHERE cc.chat_id = c.id)
               OR (
                   c.snapshot_messages_json IS NOT NULL
                   AND TRIM(c.snapshot_messages_json) != ''
                   AND TRIM(c.snapshot_messages_json) != '[]'
               )
           )",
    )
    .fetch_all(pool)
    .await?;

    if candidate_ids.is_empty() {
        return Ok(0);
    }

    let mut updates: Vec<(String, u64)> = Vec::with_capacity(candidate_ids.len());
    for chat_id in candidate_ids {
        let snapshot_messages = get_chat_snapshot_messages(pool, &chat_id)
            .await
            .unwrap_or_default();
        let messages = list_messages(pool, &chat_id).await?;
        let compactions = list_compactions(pool, &chat_id).await?;
        let tokens =
            estimate_persisted_chat_tokens_with_snapshot(&snapshot_messages, &messages, &compactions);
        if tokens > 0 {
            updates.push((chat_id, tokens));
        }
    }

    if updates.is_empty() {
        return Ok(0);
    }

    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;
    let mut updated_count = 0_usize;
    for (chat_id, tokens) in updates {
        let clamped = tokens.min(i64::MAX as u64) as i64;
        let res = sqlx::query(
            "UPDATE chats SET context_tokens = ? WHERE id = ? AND context_tokens <= 0",
        )
        .bind(clamped)
        .bind(&chat_id)
        .execute(&mut *tx)
        .await?;
        if res.rows_affected() > 0 {
            updated_count += 1;
        }
    }
    tx.commit().await?;

    if updated_count > 0 {
        tracing::info!(
            updated_chats = updated_count,
            "Backfilled missing context_tokens for existing chats"
        );
    }

    Ok(updated_count)
}

fn attach_file_changes_to_messages(
    messages: &mut [MessageDto],
    mut changes_by_turn: HashMap<i64, Vec<crate::models::FileChangeDto>>,
) {
    if changes_by_turn.is_empty() {
        return;
    }

    let mut targets: Vec<(i64, usize)> = Vec::new();
    let mut current_user_seq: Option<i64> = None;
    let mut last_assistant_idx: Option<usize> = None;

    for (idx, msg) in messages.iter().enumerate() {
        if msg.role == "user" {
            if let (Some(u_seq), Some(a_idx)) = (current_user_seq, last_assistant_idx) {
                targets.push((u_seq, a_idx));
            }
            current_user_seq = Some(msg.seq);
            last_assistant_idx = None;
        } else if msg.role == "assistant" && current_user_seq.is_some() {
            last_assistant_idx = Some(idx);
        }
    }

    if let (Some(u_seq), Some(a_idx)) = (current_user_seq, last_assistant_idx) {
        targets.push((u_seq, a_idx));
    }

    for (u_seq, a_idx) in targets {
        if let Some(changes) = changes_by_turn.remove(&u_seq) {
            messages[a_idx].file_changes = changes;
        }
    }
}

/// Lists all messages for a chat ordered by ascending sequence number.
pub async fn list_messages(pool: &SqlitePool, chat_id: &str) -> Result<Vec<MessageDto>, AppError> {
    let rows = sqlx::query_as::<_, MessageRow>(
        "SELECT id, chat_id, seq, role, thinking, content, segments_json, blocks_json, wakeup_source, origin_root_seq, timings_json, stopped, created_at
         FROM messages
         WHERE chat_id = ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    let mut images_map = if rows.is_empty() {
        HashMap::new()
    } else {
        load_chat_images_map(pool, chat_id).await?
    };

    let mut messages = rows
        .into_iter()
        .map(|row| {
            let images = images_map.remove(&row.id).unwrap_or_default();
            row_to_message_dto(row, images)
        })
        .collect::<Result<Vec<_>, _>>()?;

    if !messages.is_empty() {
        let changes_by_turn = crate::db::file_changes::list_grouped_by_turn(pool, chat_id).await?;
        attach_file_changes_to_messages(&mut messages, changes_by_turn);
    }

    Ok(messages)
}

/// Fetches untrimmed `arguments` and `result` for a single `ToolCall` block inside a persisted message.
pub async fn get_message_tool_call(
    pool: &SqlitePool,
    chat_id: &str,
    message_id: &str,
    tool_call_id: &str,
) -> Result<Option<ToolCallDetailResponse>, AppError> {
    let blocks_json: Option<Option<String>> = sqlx::query_scalar(
        "SELECT blocks_json FROM messages WHERE id = ? AND chat_id = ?",
    )
    .bind(message_id)
    .bind(chat_id)
    .fetch_optional(pool)
    .await?;

    let Some(Some(raw)) = blocks_json else {
        return Ok(None);
    };
    if raw.trim().is_empty() {
        return Ok(None);
    }

    let blocks = serde_json::from_str::<Vec<TurnBlock>>(&raw).map_err(|e| {
        AppError::Internal(format!(
            "Failed to deserialize blocks for message '{message_id}': {e}"
        ))
    })?;

    for block in blocks {
        if let TurnBlock::ToolCall {
            id,
            arguments,
            result,
            ..
        } = block
        {
            if id == tool_call_id {
                return Ok(Some(ToolCallDetailResponse {
                    id,
                    arguments,
                    result,
                }));
            }
        }
    }

    Ok(None)
}

/// Appends a message with optional structured turn blocks, wakeup metadata, and explicit `origin_root_seq`.
#[allow(clippy::too_many_arguments)]
pub async fn insert_message_with_origin(
    pool: &SqlitePool,
    chat_id: &str,
    role: &str,
    thinking: &str,
    content: &str,
    blocks: Option<&[TurnBlock]>,
    wakeup_source: Option<&str>,
    origin_root_seq: Option<i64>,
    timings: Option<&TurnTimings>,
    stopped: bool,
) -> Result<MessageDto, AppError> {
    insert_message_inner(
        pool,
        chat_id,
        role,
        thinking,
        content,
        None,
        &[],
        blocks,
        wakeup_source,
        origin_root_seq,
        timings,
        stopped,
    )
    .await
}

/// Appends a message with optional structured turn blocks and wakeup metadata inside a transaction.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub async fn insert_message_full(
    pool: &SqlitePool,
    chat_id: &str,
    role: &str,
    thinking: &str,
    content: &str,
    blocks: Option<&[TurnBlock]>,
    wakeup_source: Option<&str>,
    timings: Option<&TurnTimings>,
    stopped: bool,
) -> Result<MessageDto, AppError> {
    insert_message_inner(
        pool,
        chat_id,
        role,
        thinking,
        content,
        None,
        &[],
        blocks,
        wakeup_source,
        None,
        timings,
        stopped,
    )
    .await
}

#[derive(sqlx::FromRow)]
struct CheckpointMetaRow {
    seq: i64,
    origin_root_seq: Option<i64>,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct InterruptedAssistantRow {
    id: String,
    blocks_json: Option<String>,
}

/// Inserts or updates an in-flight assistant message checkpoint and commits any newly produced tool attachments.
#[allow(clippy::too_many_arguments)]
pub async fn upsert_assistant_checkpoint(
    pool: &SqlitePool,
    chat_id: &str,
    existing_message_id: Option<&str>,
    thinking: &str,
    content: &str,
    blocks: Option<&[TurnBlock]>,
    new_attachments: &[PreparedImage],
    timings: Option<&TurnTimings>,
    stopped: bool,
) -> Result<MessageDto, AppError> {
    let Some(msg_id) = existing_message_id.filter(|s| !s.is_empty()) else {
        return insert_assistant_message_with_attachments(
            pool,
            chat_id,
            thinking,
            content,
            blocks,
            new_attachments,
            timings,
            stopped,
        )
        .await;
    };

    let blocks_json = match blocks {
        Some(slice) if !slice.is_empty() => Some(serde_json::to_string(slice).map_err(|e| {
            AppError::Internal(format!("Failed to serialize turn blocks: {e}"))
        })?),
        _ => None,
    };

    let timings_json = match timings {
        Some(value) => Some(serde_json::to_string(value).map_err(|e| {
            AppError::Internal(format!("Failed to serialize turn timings: {e}"))
        })?),
        None => None,
    };

    let now = Utc::now().to_rfc3339();
    let stopped_int: i64 = if stopped { 1 } else { 0 };

    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let updated_chat = sqlx::query("UPDATE chats SET updated_at = ? WHERE id = ?")
        .bind(&now)
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    if updated_chat.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let existing_meta = sqlx::query_as::<_, CheckpointMetaRow>(
        "SELECT seq, origin_root_seq, created_at FROM messages WHERE id = ? AND chat_id = ?",
    )
    .bind(msg_id)
    .bind(chat_id)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(meta) = existing_meta else {
        tx.rollback().await?;
        drop(_write_guard);
        return insert_assistant_message_with_attachments(
            pool,
            chat_id,
            thinking,
            content,
            blocks,
            new_attachments,
            timings,
            stopped,
        )
        .await;
    };

    let max_seq: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM messages WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_one(&mut *tx)
            .await?;

    let final_seq = if max_seq > meta.seq {
        max_seq + 1
    } else {
        meta.seq
    };

    sqlx::query(
        "UPDATE messages
         SET seq = ?, thinking = ?, content = ?, blocks_json = ?, timings_json = ?, stopped = ?
         WHERE id = ? AND chat_id = ?",
    )
    .bind(final_seq)
    .bind(thinking)
    .bind(content)
    .bind(&blocks_json)
    .bind(&timings_json)
    .bind(stopped_int)
    .bind(msg_id)
    .bind(chat_id)
    .execute(&mut *tx)
    .await?;

    if final_seq != meta.seq {
        sqlx::query("UPDATE message_attachments SET message_seq = ? WHERE message_id = ?")
            .bind(final_seq)
            .bind(msg_id)
            .execute(&mut *tx)
            .await?;

        sqlx::query(
            "UPDATE chat_compactions SET after_seq = ? WHERE chat_id = ? AND after_seq = ? AND after_block_idx IS NOT NULL",
        )
        .bind(final_seq)
        .bind(chat_id)
        .bind(meta.seq)
        .execute(&mut *tx)
        .await?;
    }

    if !new_attachments.is_empty() {
        let base_order: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(sort_order), -1) + 1 FROM message_attachments WHERE message_id = ?",
        )
        .bind(msg_id)
        .fetch_one(&mut *tx)
        .await?;

        for (offset, item) in new_attachments.iter().enumerate() {
            let sort_order = base_order + offset as i64;
            let byte_size = item.bytes.len() as i64;
            sqlx::query(
                "INSERT INTO message_attachments
                    (id, chat_id, message_id, message_seq, filename, mime_type, storage_rel_path, byte_size, sort_order, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&item.id)
            .bind(chat_id)
            .bind(msg_id)
            .bind(final_seq)
            .bind(&item.filename)
            .bind(&item.mime_type)
            .bind(&item.storage_rel_path)
            .bind(byte_size)
            .bind(sort_order)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        }
    }

    tx.commit().await?;

    Ok(MessageDto {
        id: msg_id.to_string(),
        chat_id: chat_id.to_string(),
        seq: final_seq,
        role: "assistant".to_string(),
        thinking: thinking.to_string(),
        content: content.to_string(),
        segments: Vec::new(),
        images: Vec::new(),
        blocks: blocks.map(|b| b.to_vec()).unwrap_or_default(),
        wakeup_source: None,
        origin_root_seq: meta.origin_root_seq,
        timings: timings.cloned(),
        stopped,
        file_changes: Vec::new(),
        created_at: meta.created_at,
    })
}

/// Deletes an in-flight assistant checkpoint message when a step rollback leaves the turn empty
/// (e.g. an upstream content-filter placeholder stub rolled back before completion).
pub async fn delete_assistant_checkpoint(
    pool: &SqlitePool,
    chat_id: &str,
    message_id: &str,
) -> Result<bool, AppError> {
    if message_id.trim().is_empty() {
        return Ok(false);
    }
    let _write_guard = crate::db::acquire_write_guard().await;
    let res = sqlx::query(
        "DELETE FROM messages WHERE id = ? AND chat_id = ? AND role = 'assistant'",
    )
    .bind(message_id)
    .bind(chat_id)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Finalizes any in-flight assistant messages left unclosed by a previous unexpected process exit.
pub async fn recover_interrupted_assistant_messages(pool: &SqlitePool) -> Result<usize, AppError> {
    let rows = sqlx::query_as::<_, InterruptedAssistantRow>(
        "SELECT id, blocks_json FROM messages WHERE role = 'assistant' AND timings_json IS NULL",
    )
    .fetch_all(pool)
    .await?;

    if rows.is_empty() {
        return Ok(0);
    }

    let empty_timings_json = serde_json::to_string(&TurnTimings {
        total_ms: 0,
        stages: Vec::new(),
    })
    .map_err(|e| AppError::Internal(format!("Failed to serialize recovery timings: {e}")))?;

    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;
    let count = rows.len();

    for row in rows {
        let updated_blocks_json = match row.blocks_json.as_deref().filter(|s| !s.trim().is_empty())
        {
            Some(raw) => {
                if let Ok(mut blocks) = serde_json::from_str::<Vec<TurnBlock>>(raw) {
                    for block in &mut blocks {
                        if let TurnBlock::ToolCall {
                            result, is_error, ..
                        } = block
                        {
                            if result.is_none() {
                                *result = Some("[Interrupted by backend restart]".to_string());
                                *is_error = true;
                            }
                        }
                    }
                    serde_json::to_string(&blocks).ok().or(row.blocks_json)
                } else {
                    row.blocks_json
                }
            }
            None => None,
        };

        sqlx::query(
            "UPDATE messages
             SET blocks_json = ?, timings_json = ?, stopped = 1
             WHERE id = ?",
        )
        .bind(&updated_blocks_json)
        .bind(&empty_timings_json)
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(count)
}

/// Appends an assistant message together with persisted `View_Image` tool attachments inside one transaction.
#[allow(clippy::too_many_arguments)]
pub async fn insert_assistant_message_with_attachments(
    pool: &SqlitePool,
    chat_id: &str,
    thinking: &str,
    content: &str,
    blocks: Option<&[TurnBlock]>,
    attachments: &[PreparedImage],
    timings: Option<&TurnTimings>,
    stopped: bool,
) -> Result<MessageDto, AppError> {
    let mut msg = insert_message_inner(
        pool,
        chat_id,
        "assistant",
        thinking,
        content,
        None,
        attachments,
        blocks,
        None,
        None,
        timings,
        stopped,
    )
    .await?;
    msg.images.clear();
    Ok(msg)
}

/// Appends a user message together with optional inline segments and persisted image attachments inside one transaction.
pub async fn insert_user_message_with_attachments(
    pool: &SqlitePool,
    chat_id: &str,
    content: &str,
    segments: Option<&[MessageSegment]>,
    attachments: &[PreparedImage],
) -> Result<MessageDto, AppError> {
    insert_message_inner(
        pool,
        chat_id,
        "user",
        "",
        content,
        segments,
        attachments,
        None,
        None,
        None,
        None,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_message_inner(
    pool: &SqlitePool,
    chat_id: &str,
    role: &str,
    thinking: &str,
    content: &str,
    segments: Option<&[MessageSegment]>,
    attachments: &[PreparedImage],
    blocks: Option<&[TurnBlock]>,
    wakeup_source: Option<&str>,
    explicit_origin_root_seq: Option<i64>,
    timings: Option<&TurnTimings>,
    stopped: bool,
) -> Result<MessageDto, AppError> {
    let segments_json = match segments {
        Some(slice) if !slice.is_empty() => Some(serde_json::to_string(slice).map_err(|e| {
            AppError::Internal(format!("Failed to serialize message segments: {e}"))
        })?),
        _ => None,
    };

    let blocks_json = match blocks {
        Some(slice) if !slice.is_empty() => Some(serde_json::to_string(slice).map_err(|e| {
            AppError::Internal(format!("Failed to serialize turn blocks: {e}"))
        })?),
        _ => None,
    };

    let wakeup_source = wakeup_source
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let timings_json =
        match timings {
            Some(value) => Some(serde_json::to_string(value).map_err(|e| {
                AppError::Internal(format!("Failed to serialize turn timings: {e}"))
            })?),
            None => None,
        };

    let id = Uuid::new_v4().to_string();
    let created_at = Utc::now().to_rfc3339();
    let stopped_int: i64 = if stopped { 1 } else { 0 };

    // Serialize async writers in Tokio before acquiring the SQLite WAL write lock.
    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let updated = sqlx::query("UPDATE chats SET updated_at = ? WHERE id = ?")
        .bind(&created_at)
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    if updated.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let seq: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_one(&mut *tx)
            .await?;

    let origin_meta = sqlx::query_as::<_, ChatOriginMetaRow>(
        "SELECT parent_chat_id, spawned_on_root_seq, is_side_chat FROM chats WHERE id = ?",
    )
    .bind(chat_id)
    .fetch_one(&mut *tx)
    .await?;

    let origin_root_seq: Option<i64> = if origin_meta.is_side_chat != 0 {
        None
    } else if let Some(explicit) = explicit_origin_root_seq {
        Some(explicit)
    } else if origin_meta.parent_chat_id.is_none() {
        if role == "user" && wakeup_source.is_none() {
            Some(seq)
        } else {
            sqlx::query_scalar::<_, Option<i64>>(
                "SELECT MAX(seq) FROM messages WHERE chat_id = ? AND role = 'user' AND wakeup_source IS NULL",
            )
            .bind(chat_id)
            .fetch_one(&mut *tx)
            .await?
        }
    } else {
        let prev_sub_origin: Option<i64> = sqlx::query_scalar(
            "SELECT origin_root_seq FROM messages WHERE chat_id = ? AND origin_root_seq IS NOT NULL ORDER BY seq DESC LIMIT 1",
        )
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?
        .flatten();

        if prev_sub_origin.is_some() {
            prev_sub_origin
        } else {
            origin_meta.spawned_on_root_seq
        }
    };

    sqlx::query(
        "INSERT INTO messages (id, chat_id, seq, role, thinking, content, segments_json, blocks_json, wakeup_source, origin_root_seq, timings_json, stopped, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(chat_id)
    .bind(seq)
    .bind(role)
    .bind(thinking)
    .bind(content)
    .bind(&segments_json)
    .bind(&blocks_json)
    .bind(&wakeup_source)
    .bind(origin_root_seq)
    .bind(&timings_json)
    .bind(stopped_int)
    .bind(&created_at)
    .execute(&mut *tx)
    .await?;

    let mut image_dtos = Vec::with_capacity(attachments.len());
    for (idx, item) in attachments.iter().enumerate() {
        let sort_order = idx as i64;
        let byte_size = item.bytes.len() as i64;
        sqlx::query(
            "INSERT INTO message_attachments
                (id, chat_id, message_id, message_seq, filename, mime_type, storage_rel_path, byte_size, sort_order, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&item.id)
        .bind(chat_id)
        .bind(&id)
        .bind(seq)
        .bind(&item.filename)
        .bind(&item.mime_type)
        .bind(&item.storage_rel_path)
        .bind(byte_size)
        .bind(sort_order)
        .bind(&created_at)
        .execute(&mut *tx)
        .await?;

        image_dtos.push(MessageImageDto {
            id: item.id.clone(),
            filename: item.filename.clone(),
            mime_type: item.mime_type.clone(),
            url: AttachmentStore::attachment_url(&item.id),
        });
    }

    if role == "user" {
        crate::db::tasks::snapshot_chat_tasks_tx(&mut tx, chat_id, seq, &created_at).await?;
    }

    tx.commit().await?;

    Ok(MessageDto {
        id,
        chat_id: chat_id.to_string(),
        seq,
        role: role.to_string(),
        thinking: thinking.to_string(),
        content: content.to_string(),
        segments: segments.map(|s| s.to_vec()).unwrap_or_default(),
        images: image_dtos,
        blocks: blocks.map(|b| b.to_vec()).unwrap_or_default(),
        wakeup_source,
        origin_root_seq,
        timings: timings.cloned(),
        stopped,
        file_changes: Vec::new(),
        created_at,
    })
}

/// Appends a message to a chat inside a transaction and updates `chats.updated_at`.
#[cfg(test)]
pub async fn insert_message(
    pool: &SqlitePool,
    chat_id: &str,
    role: &str,
    thinking: &str,
    content: &str,
    timings: Option<&TurnTimings>,
    stopped: bool,
) -> Result<MessageDto, AppError> {
    insert_message_full(
        pool,
        chat_id,
        role,
        thinking,
        content,
        None,
        None,
        timings,
        stopped,
    )
    .await
}

/// Validates that `chat_id` exists and `message_seq` points to a user message eligible for rewind.
pub async fn validate_rewind_target(
    pool: &SqlitePool,
    chat_id: &str,
    message_seq: i64,
) -> Result<(), AppError> {
    let chat_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM chats WHERE id = ?")
        .bind(chat_id)
        .fetch_optional(pool)
        .await?;

    if chat_exists.is_none() {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let target = sqlx::query_as::<_, RewindTargetRow>(
        "SELECT role, content, segments_json FROM messages WHERE chat_id = ? AND seq = ?",
    )
    .bind(chat_id)
    .bind(message_seq)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| {
        AppError::NotFound(format!(
            "Message with seq {message_seq} not found in chat '{chat_id}'"
        ))
    })?;

    if target.role != "user" {
        return Err(AppError::BadRequest(
            "Can only rewind to a user message".to_string(),
        ));
    }

    Ok(())
}

/// Collects attachment records for `seq >= message_seq`:
/// returns `(target_entries_for_restore, all_rel_paths_for_cleanup)`.
pub async fn collect_rewind_attachments(
    pool: &SqlitePool,
    chat_id: &str,
    message_seq: i64,
) -> Result<(Vec<(String, String, String)>, Vec<String>), AppError> {
    let rows = sqlx::query_as::<_, RewindAttachmentRow>(
        "SELECT message_seq, filename, mime_type, storage_rel_path
         FROM message_attachments
         WHERE chat_id = ? AND message_seq >= ?
         ORDER BY message_seq ASC, sort_order ASC",
    )
    .bind(chat_id)
    .bind(message_seq)
    .fetch_all(pool)
    .await?;

    let mut target_entries = Vec::new();
    let mut all_rel_paths = Vec::with_capacity(rows.len());

    for row in rows {
        if row.message_seq == message_seq {
            target_entries.push((row.filename, row.mime_type, row.storage_rel_path.clone()));
        }
        all_rel_paths.push(row.storage_rel_path);
    }

    Ok((target_entries, all_rel_paths))
}

/// Deletes the target user message and all subsequent messages/snapshots, returning remaining history and restored text.
pub async fn rewind_messages(
    pool: &SqlitePool,
    chat_id: &str,
    message_seq: i64,
) -> Result<RewindResponse, AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let updated = sqlx::query("UPDATE chats SET updated_at = updated_at WHERE id = ?")
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    if updated.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let target = sqlx::query_as::<_, RewindTargetRow>(
        "SELECT role, content, segments_json FROM messages WHERE chat_id = ? AND seq = ?",
    )
    .bind(chat_id)
    .bind(message_seq)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| {
        AppError::NotFound(format!(
            "Message with seq {message_seq} not found in chat '{chat_id}'"
        ))
    })?;

    if target.role != "user" {
        return Err(AppError::BadRequest(
            "Can only rewind to a user message".to_string(),
        ));
    }

    let restored_segments = match target.segments_json {
        Some(ref raw) if !raw.trim().is_empty() => {
            serde_json::from_str::<Vec<MessageSegment>>(raw).map_err(|e| {
                AppError::Internal(format!(
                    "Failed to deserialize rewind segments for seq {message_seq}: {e}"
                ))
            })?
        }
        _ => Vec::new(),
    };

    archive_rewound_branch_tx(&mut tx, chat_id, message_seq).await?;

    sqlx::query("DELETE FROM message_attachments WHERE chat_id = ? AND message_seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM messages WHERE chat_id = ? AND seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM turn_snapshots WHERE chat_id = ? AND seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM turn_file_backups WHERE chat_id = ? AND seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM tool_snapshots WHERE chat_id = ? AND turn_seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM tool_file_backups WHERE chat_id = ? AND turn_seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM turn_file_changes WHERE chat_id = ? AND turn_seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    sqlx::query("DELETE FROM chat_compactions WHERE chat_id = ? AND after_seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    let remaining_compaction_rows = sqlx::query_as::<_, CompactionRow>(
        "SELECT id, chat_id, after_seq, after_block_idx, focus, summary, tokens_before, tokens_after, created_at
         FROM chat_compactions
         WHERE chat_id = ?
         ORDER BY after_seq ASC, COALESCE(after_block_idx, 2147483647) ASC, created_at ASC, rowid ASC",
    )
    .bind(chat_id)
    .fetch_all(&mut *tx)
    .await?;

    let compactions: Vec<CompactionDto> = remaining_compaction_rows
        .into_iter()
        .map(CompactionDto::from)
        .collect();

    let remaining_rows = sqlx::query_as::<_, MessageRow>(
        "SELECT id, chat_id, seq, role, thinking, content, segments_json, blocks_json, wakeup_source, origin_root_seq, timings_json, stopped, created_at
         FROM messages
         WHERE chat_id = ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut images_map = if remaining_rows.is_empty() {
        HashMap::new()
    } else {
        load_chat_images_map(&mut *tx, chat_id).await?
    };

    if remaining_rows.is_empty() {
        sqlx::query("UPDATE chats SET title = '' WHERE id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
    }

    let mut messages = remaining_rows
        .into_iter()
        .map(|row| {
            let images = images_map.remove(&row.id).unwrap_or_default();
            row_to_message_dto(row, images)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let raw_snapshot: Option<String> =
        sqlx::query_scalar("SELECT snapshot_messages_json FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let snapshot_messages = raw_snapshot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Vec<MessageDto>>(s).ok())
        .unwrap_or_default();

    let context_tokens =
        estimate_persisted_chat_tokens_with_snapshot(&snapshot_messages, &messages, &compactions);
    let context_tokens_db = context_tokens.min(i64::MAX as u64) as i64;
    sqlx::query("UPDATE chats SET context_tokens = ? WHERE id = ?")
        .bind(context_tokens_db)
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    if !messages.is_empty() {
        let changes_by_turn = crate::db::file_changes::list_grouped_by_turn(pool, chat_id).await?;
        attach_file_changes_to_messages(&mut messages, changes_by_turn);
    }

    Ok(RewindResponse {
        restored_text: target.content,
        restored_segments,
        restored_images: Vec::new(),
        messages,
        compactions,
        context_tokens,
    })
}

/// Computed plan for rewinding a chat to a specific `tool_call_id` inside an assistant message.
#[derive(Debug, Clone)]
pub struct ToolRewindPlan {
    pub target_idx: usize,
    pub keep_target_message: bool,
    pub kept_blocks: Vec<TurnBlock>,
    pub removed_blocks: Vec<TurnBlock>,
    pub removed_tool_ids: Vec<String>,
}

#[derive(sqlx::FromRow)]
struct ToolRewindTargetRow {
    role: String,
    blocks_json: Option<String>,
    stopped: i64,
}

fn extract_text_from_blocks(blocks: &[TurnBlock]) -> (String, String) {
    let mut thinking_parts = Vec::new();
    let mut content_parts = Vec::new();
    for block in blocks {
        match block {
            TurnBlock::Thinking { content } if !content.is_empty() => {
                thinking_parts.push(content.as_str());
            }
            TurnBlock::Content { content } if !content.is_empty() => {
                content_parts.push(content.as_str());
            }
            _ => {}
        }
    }
    (thinking_parts.join("\n\n"), content_parts.join("\n\n"))
}

fn collect_tool_ids_from_blocks(blocks: &[TurnBlock], out: &mut Vec<String>) {
    for block in blocks {
        if let TurnBlock::ToolCall { id, .. } = block {
            out.push(id.clone());
        }
    }
}

async fn compute_tool_rewind_plan_conn(
    conn: &mut sqlx::SqliteConnection,
    chat_id: &str,
    message_seq: i64,
    tool_call_id: &str,
) -> Result<(ToolRewindPlan, i64), AppError> {
    let chat_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM chats WHERE id = ?")
        .bind(chat_id)
        .fetch_optional(&mut *conn)
        .await?;

    if chat_exists.is_none() {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let target = sqlx::query_as::<_, ToolRewindTargetRow>(
        "SELECT role, blocks_json, stopped FROM messages WHERE chat_id = ? AND seq = ?",
    )
    .bind(chat_id)
    .bind(message_seq)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| {
        AppError::NotFound(format!(
            "Message with seq {message_seq} not found in chat '{chat_id}'"
        ))
    })?;

    if target.role != "assistant" {
        return Err(AppError::BadRequest(
            "Can only rewind to a tool call inside an assistant message".to_string(),
        ));
    }

    let raw_blocks = target
        .blocks_json
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            AppError::BadRequest(format!(
                "Message seq {message_seq} has no turn blocks to rewind"
            ))
        })?;

    let blocks: Vec<TurnBlock> = serde_json::from_str(raw_blocks).map_err(|e| {
        AppError::Internal(format!(
            "Failed to deserialize blocks_json for seq {message_seq}: {e}"
        ))
    })?;

    let target_idx = blocks
        .iter()
        .position(|b| matches!(b, TurnBlock::ToolCall { id, .. } if id == tool_call_id))
        .ok_or_else(|| {
            AppError::NotFound(format!(
                "Tool call '{tool_call_id}' not found in message seq {message_seq}"
            ))
        })?;

    let kept_blocks = blocks[..target_idx].to_vec();
    let removed_blocks = blocks[target_idx..].to_vec();
    let keep_target_message = kept_blocks.iter().any(|b| match b {
        TurnBlock::Content { content } => !content.trim().is_empty(),
        TurnBlock::ToolCall { .. } | TurnBlock::Wakeup { .. } => true,
        TurnBlock::Thinking { .. } | TurnBlock::Retry { .. } => false,
    });

    let mut removed_tool_ids = Vec::new();
    collect_tool_ids_from_blocks(&removed_blocks, &mut removed_tool_ids);

    let later_blocks: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT blocks_json FROM messages WHERE chat_id = ? AND seq > ? ORDER BY seq ASC",
    )
    .bind(chat_id)
    .bind(message_seq)
    .fetch_all(&mut *conn)
    .await?;

    for raw in later_blocks.into_iter().flatten() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(parsed) = serde_json::from_str::<Vec<TurnBlock>>(trimmed) {
            collect_tool_ids_from_blocks(&parsed, &mut removed_tool_ids);
        }
    }

    Ok((
        ToolRewindPlan {
            target_idx,
            keep_target_message,
            kept_blocks,
            removed_blocks,
            removed_tool_ids,
        },
        target.stopped,
    ))
}

/// Validates and computes a rewind plan for a specific `tool_call_id` inside `message_seq`.
pub async fn plan_tool_rewind(
    pool: &SqlitePool,
    chat_id: &str,
    message_seq: i64,
    tool_call_id: &str,
) -> Result<ToolRewindPlan, AppError> {
    let mut conn = pool.acquire().await?;
    let (plan, _) =
        compute_tool_rewind_plan_conn(&mut conn, chat_id, message_seq, tool_call_id).await?;
    Ok(plan)
}

/// Rewinds a chat to just before `tool_call_id` inside `message_seq`, either truncating the assistant message
/// or deleting it outright if only thinking/empty blocks remain before the target tool call.
pub async fn rewind_to_tool(
    pool: &SqlitePool,
    chat_id: &str,
    message_seq: i64,
    tool_call_id: &str,
) -> Result<RewindResponse, AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let updated = sqlx::query("UPDATE chats SET updated_at = updated_at WHERE id = ?")
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    if updated.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let (plan, target_stopped) =
        compute_tool_rewind_plan_conn(&mut tx, chat_id, message_seq, tool_call_id).await?;

    if plan.keep_target_message {
        archive_rewound_tool_branch_tx(
            &mut tx,
            chat_id,
            message_seq,
            &plan.removed_blocks,
            target_stopped != 0,
        )
        .await?;

        let (kept_thinking, kept_content) = extract_text_from_blocks(&plan.kept_blocks);
        let kept_blocks_json = serde_json::to_string(&plan.kept_blocks).map_err(|e| {
            AppError::Internal(format!(
                "Failed to serialize kept blocks for seq {message_seq}: {e}"
            ))
        })?;

        sqlx::query(
            "UPDATE messages
             SET thinking = ?, content = ?, blocks_json = ?, stopped = 0, timings_json = NULL
             WHERE chat_id = ? AND seq = ?",
        )
        .bind(&kept_thinking)
        .bind(&kept_content)
        .bind(&kept_blocks_json)
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

        sqlx::query("DELETE FROM message_attachments WHERE chat_id = ? AND message_seq > ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM messages WHERE chat_id = ? AND seq > ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_snapshots WHERE chat_id = ? AND seq > ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_file_backups WHERE chat_id = ? AND seq > ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_file_changes WHERE chat_id = ? AND turn_seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM tool_snapshots WHERE chat_id = ? AND turn_seq > ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM tool_file_backups WHERE chat_id = ? AND turn_seq > ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        if !plan.removed_tool_ids.is_empty() {
            let placeholders = vec!["?"; plan.removed_tool_ids.len()].join(", ");
            let snap_sql = format!(
                "DELETE FROM tool_snapshots WHERE chat_id = ? AND tool_call_id IN ({placeholders})"
            );
            let mut q = sqlx::query(&snap_sql).bind(chat_id);
            for tid in &plan.removed_tool_ids {
                q = q.bind(tid);
            }
            q.execute(&mut *tx).await?;

            let backup_sql = format!(
                "DELETE FROM tool_file_backups WHERE chat_id = ? AND tool_call_id IN ({placeholders})"
            );
            let mut q = sqlx::query(&backup_sql).bind(chat_id);
            for tid in &plan.removed_tool_ids {
                q = q.bind(tid);
            }
            q.execute(&mut *tx).await?;
        }

        sqlx::query(
            "DELETE FROM chat_compactions
             WHERE chat_id = ?
               AND (after_seq > ? OR (after_seq = ? AND after_block_idx IS NOT NULL AND after_block_idx >= ?))",
        )
        .bind(chat_id)
        .bind(message_seq)
        .bind(message_seq)
        .bind(plan.target_idx as i64)
        .execute(&mut *tx)
        .await?;
    } else {
        archive_rewound_branch_tx(&mut tx, chat_id, message_seq).await?;

        sqlx::query("DELETE FROM message_attachments WHERE chat_id = ? AND message_seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM messages WHERE chat_id = ? AND seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_snapshots WHERE chat_id = ? AND seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_file_backups WHERE chat_id = ? AND seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_file_changes WHERE chat_id = ? AND turn_seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM tool_snapshots WHERE chat_id = ? AND turn_seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM tool_file_backups WHERE chat_id = ? AND turn_seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM chat_compactions WHERE chat_id = ? AND after_seq >= ?")
            .bind(chat_id)
            .bind(message_seq)
            .execute(&mut *tx)
            .await?;
    }

    let remaining_compaction_rows = sqlx::query_as::<_, CompactionRow>(
        "SELECT id, chat_id, after_seq, after_block_idx, focus, summary, tokens_before, tokens_after, created_at
         FROM chat_compactions
         WHERE chat_id = ?
         ORDER BY after_seq ASC, COALESCE(after_block_idx, 2147483647) ASC, created_at ASC, rowid ASC",
    )
    .bind(chat_id)
    .fetch_all(&mut *tx)
    .await?;

    let compactions: Vec<CompactionDto> = remaining_compaction_rows
        .into_iter()
        .map(CompactionDto::from)
        .collect();

    let remaining_rows = sqlx::query_as::<_, MessageRow>(
        "SELECT id, chat_id, seq, role, thinking, content, segments_json, blocks_json, wakeup_source, origin_root_seq, timings_json, stopped, created_at
         FROM messages
         WHERE chat_id = ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut images_map = if remaining_rows.is_empty() {
        HashMap::new()
    } else {
        load_chat_images_map(&mut *tx, chat_id).await?
    };

    if remaining_rows.is_empty() {
        sqlx::query("UPDATE chats SET title = '' WHERE id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
    }

    let mut messages = remaining_rows
        .into_iter()
        .map(|row| {
            let images = images_map.remove(&row.id).unwrap_or_default();
            row_to_message_dto(row, images)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let raw_snapshot: Option<String> =
        sqlx::query_scalar("SELECT snapshot_messages_json FROM chats WHERE id = ?")
            .bind(chat_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let snapshot_messages = raw_snapshot
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Vec<MessageDto>>(s).ok())
        .unwrap_or_default();

    let context_tokens =
        estimate_persisted_chat_tokens_with_snapshot(&snapshot_messages, &messages, &compactions);
    let context_tokens_db = context_tokens.min(i64::MAX as u64) as i64;
    sqlx::query("UPDATE chats SET context_tokens = ? WHERE id = ?")
        .bind(context_tokens_db)
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    if !messages.is_empty() {
        let changes_by_turn = crate::db::file_changes::list_grouped_by_turn(pool, chat_id).await?;
        attach_file_changes_to_messages(&mut messages, changes_by_turn);
    }

    Ok(RewindResponse {
        restored_text: String::new(),
        restored_segments: Vec::new(),
        restored_images: Vec::new(),
        messages,
        compactions,
        context_tokens,
    })
}

const MAX_REWOUND_FIELD_CHARS: usize = 4000;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RewoundBranchMessage {
    pub seq: i64,
    pub role: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub thinking: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

#[derive(Debug, Clone)]
pub struct RewoundBranchDto {
    pub rewind_from_seq: i64,
    pub message_count: i64,
    pub messages: Vec<RewoundBranchMessage>,
    pub created_at: String,
}

#[derive(sqlx::FromRow)]
struct RewoundSourceRow {
    seq: i64,
    role: String,
    thinking: String,
    content: String,
    blocks_json: Option<String>,
    stopped: i64,
}

#[derive(sqlx::FromRow)]
struct RewoundBranchRow {
    rewind_from_seq: i64,
    message_count: i64,
    messages_json: String,
    created_at: String,
}

fn truncate_rewound_text(input: &str, max_chars: usize) -> String {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut chars = trimmed.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn extract_compact_tool_summaries_from_blocks(blocks: &[TurnBlock]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|b| match b {
            TurnBlock::ToolCall {
                name,
                summary,
                is_error,
                ..
            } => {
                let err = if *is_error { " ERROR" } else { "" };
                let s = truncate_rewound_text(summary, 160);
                if s.is_empty() {
                    Some(format!("[tool: {name}{err}]"))
                } else {
                    Some(format!("[tool: {name} ({s}){err}]"))
                }
            }
            _ => None,
        })
        .collect()
}

fn extract_compact_tool_summaries(blocks_json: Option<&str>) -> Vec<String> {
    let Some(raw) = blocks_json.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let Ok(blocks) = serde_json::from_str::<Vec<TurnBlock>>(raw) else {
        return Vec::new();
    };
    extract_compact_tool_summaries_from_blocks(&blocks)
}

/// Archives messages about to be deleted by rewind in compact JSON (no bulky tool outputs).
async fn archive_rewound_branch_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    chat_id: &str,
    message_seq: i64,
) -> Result<(), AppError> {
    let rows = sqlx::query_as::<_, RewoundSourceRow>(
        "SELECT seq, role, thinking, content, blocks_json, stopped
         FROM messages
         WHERE chat_id = ? AND seq >= ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .bind(message_seq)
    .fetch_all(&mut **tx)
    .await?;

    if rows.is_empty() {
        return Ok(());
    }

    let compact: Vec<RewoundBranchMessage> = rows
        .into_iter()
        .map(|r| RewoundBranchMessage {
            seq: r.seq,
            role: r.role,
            thinking: truncate_rewound_text(&r.thinking, MAX_REWOUND_FIELD_CHARS),
            content: truncate_rewound_text(&r.content, MAX_REWOUND_FIELD_CHARS),
            tools: extract_compact_tool_summaries(r.blocks_json.as_deref()),
            stopped: r.stopped != 0,
        })
        .collect();

    insert_rewound_branch_tx(tx, chat_id, message_seq, &compact).await
}

/// Archives the truncated suffix of `message_seq` plus all subsequent messages `seq > message_seq`.
async fn archive_rewound_tool_branch_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    chat_id: &str,
    message_seq: i64,
    removed_blocks: &[TurnBlock],
    target_stopped: bool,
) -> Result<(), AppError> {
    let (removed_thinking, removed_content) = extract_text_from_blocks(removed_blocks);
    let mut compact = vec![RewoundBranchMessage {
        seq: message_seq,
        role: "assistant".to_string(),
        thinking: truncate_rewound_text(&removed_thinking, MAX_REWOUND_FIELD_CHARS),
        content: truncate_rewound_text(&removed_content, MAX_REWOUND_FIELD_CHARS),
        tools: extract_compact_tool_summaries_from_blocks(removed_blocks),
        stopped: target_stopped,
    }];

    let rows = sqlx::query_as::<_, RewoundSourceRow>(
        "SELECT seq, role, thinking, content, blocks_json, stopped
         FROM messages
         WHERE chat_id = ? AND seq > ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .bind(message_seq)
    .fetch_all(&mut **tx)
    .await?;

    compact.extend(rows.into_iter().map(|r| RewoundBranchMessage {
        seq: r.seq,
        role: r.role,
        thinking: truncate_rewound_text(&r.thinking, MAX_REWOUND_FIELD_CHARS),
        content: truncate_rewound_text(&r.content, MAX_REWOUND_FIELD_CHARS),
        tools: extract_compact_tool_summaries(r.blocks_json.as_deref()),
        stopped: r.stopped != 0,
    }));

    insert_rewound_branch_tx(tx, chat_id, message_seq, &compact).await
}

async fn insert_rewound_branch_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    chat_id: &str,
    rewind_from_seq: i64,
    compact: &[RewoundBranchMessage],
) -> Result<(), AppError> {
    if compact.is_empty() {
        return Ok(());
    }

    let message_count = compact.len() as i64;
    let messages_json = serde_json::to_string(compact)
        .map_err(|e| AppError::Internal(format!("Failed to serialize rewound branch: {e}")))?;
    let id = uuid::Uuid::new_v4().to_string();
    let created_at = chrono::Utc::now().to_rfc3339();

    sqlx::query(
        "INSERT INTO chat_rewound_branches (id, chat_id, rewind_from_seq, message_count, messages_json, created_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(chat_id)
    .bind(rewind_from_seq)
    .bind(message_count)
    .bind(&messages_json)
    .bind(&created_at)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

/// Lists archived rewound branches for a chat (newest first).
pub async fn list_rewound_branches(
    pool: &SqlitePool,
    chat_id: &str,
    limit: i64,
) -> Result<Vec<RewoundBranchDto>, AppError> {
    let clamped = limit.clamp(1, 200);
    let rows = sqlx::query_as::<_, RewoundBranchRow>(
        "SELECT rewind_from_seq, message_count, messages_json, created_at
         FROM chat_rewound_branches
         WHERE chat_id = ?
         ORDER BY created_at DESC, rowid DESC
         LIMIT ?",
    )
    .bind(chat_id)
    .bind(clamped)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| {
            let messages = serde_json::from_str::<Vec<RewoundBranchMessage>>(&r.messages_json)
                .unwrap_or_default();
            RewoundBranchDto {
                rewind_from_seq: r.rewind_from_seq,
                message_count: r.message_count,
                messages,
                created_at: r.created_at,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;

    async fn setup_test_pool() -> SqlitePool {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .expect("valid memory sqlite url")
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .expect("open memory sqlite");

        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("run migrations");

        pool
    }

    async fn insert_test_project(pool: &SqlitePool, id: &str, name: &str, path: &str) {
        sqlx::query(
            "INSERT INTO projects (id, name, path, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(name)
        .bind(path)
        .bind(Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .expect("insert test project");
    }

    #[tokio::test]
    async fn create_and_update_chat_project_id() {
        let pool = setup_test_pool().await;
        insert_test_project(&pool, "proj-1", "Alpha", "C:\\Alpha").await;

        let err = create_chat(
            &pool,
            None,
            "gpt-5".to_string(),
            ReasoningLevel::Off,
            Some("missing-proj".to_string()),
        )
        .await
        .expect_err("unknown project should fail");
        assert!(matches!(err, AppError::NotFound(_)));

        let created = create_chat(
            &pool,
            None,
            "gpt-5".to_string(),
            ReasoningLevel::Low,
            Some("  proj-1  ".to_string()),
        )
        .await
        .expect("create chat with project");
        assert_eq!(created.project_id.as_deref(), Some("proj-1"));

        let listed = list_chats(&pool).await.expect("list chats");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].project_id.as_deref(), Some("proj-1"));

        let err_update = update_chat(
            &pool,
            &created.id,
            &UpdateChatRequest {
                title: None,
                provider_id: None,
                model: None,
                reasoning: None,
                project_id: Some("nope".to_string()),
                pinned: None,
                rule_profile: None,
                rule_overrides: None,
                access_mode: None,
            },
        )
        .await
        .expect_err("update to missing project should fail");
        assert!(matches!(err_update, AppError::NotFound(_)));

        let cleared = update_chat(
            &pool,
            &created.id,
            &UpdateChatRequest {
                title: Some("Renamed".to_string()),
                provider_id: None,
                model: None,
                reasoning: None,
                project_id: Some("   ".to_string()),
                pinned: None,
                rule_profile: None,
                rule_overrides: None,
                access_mode: None,
            },
        )
        .await
        .expect("clear project_id");
        assert_eq!(cleared.title, "Renamed");
        assert_eq!(cleared.project_id, None);
    }

    #[tokio::test]
    async fn insert_message_full_and_rewind_preserve_blocks_and_wakeup() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        let user_msg = insert_message_full(
            &pool,
            &chat.id,
            "user",
            "",
            "Background terminal exited",
            None,
            Some("terminal:term-abc"),
            None,
            false,
        )
        .await
        .expect("insert wakeup user msg");
        assert_eq!(user_msg.wakeup_source.as_deref(), Some("terminal:term-abc"));
        assert!(user_msg.blocks.is_empty());

        let blocks = vec![
            TurnBlock::Thinking {
                content: "Inspecting output".to_string(),
            },
            TurnBlock::ToolCall {
                id: "call_1".to_string(),
                name: "Read_File".to_string(),
                summary: "Cargo.toml".to_string(),
                arguments: "{\"path\":\"Cargo.toml\"}".to_string(),
                extra_content: None,
                result: Some("ok".to_string()),
                is_error: false,
                duration_ms: Some(12),
                image: None,
                images: Vec::new(),
                truncated: None,
            },
            TurnBlock::Content {
                content: "Done.".to_string(),
            },
        ];

        let assistant_msg = insert_message_full(
            &pool,
            &chat.id,
            "assistant",
            "Inspecting output",
            "Done.",
            Some(&blocks),
            None,
            None,
            false,
        )
        .await
        .expect("insert assistant msg with blocks");
        assert_eq!(assistant_msg.blocks, blocks);

        let user_msg_2 = insert_message(
            &pool,
            &chat.id,
            "user",
            "",
            "Follow up",
            None,
            false,
        )
        .await
        .expect("insert legacy message");
        assert_eq!(user_msg_2.seq, 3);
        assert!(user_msg_2.blocks.is_empty());
        assert_eq!(user_msg_2.wakeup_source, None);

        let all = list_messages(&pool, &chat.id).await.expect("list messages");
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].wakeup_source.as_deref(), Some("terminal:term-abc"));
        assert_eq!(all[1].blocks, blocks);

        let rewound = rewind_messages(&pool, &chat.id, 3)
            .await
            .expect("rewind to seq 3");
        assert_eq!(rewound.restored_text, "Follow up");
        assert_eq!(rewound.messages.len(), 2);
        assert_eq!(
            rewound.messages[0].wakeup_source.as_deref(),
            Some("terminal:term-abc")
        );
        assert_eq!(rewound.messages[1].blocks, blocks);
    }

    #[tokio::test]
    async fn parallel_wal_insert_message_never_hits_busy_snapshot() {
        let root = std::env::temp_dir().join(format!("h2k_wal_busy_{}", Uuid::new_v4()));
        let db_path = root.join("wal_test.db");
        let pool = crate::db::init_pool(&db_path).await.expect("init wal pool");

        let mut handles = Vec::new();
        for worker_idx in 0..8 {
            let chat = create_chat(&pool, None, "mock-fast-v1".to_string(), ReasoningLevel::Off, None).await.expect("create chat");
            let pool_clone = pool.clone();
            handles.push(tokio::spawn(async move {
                for msg_idx in 0..12 {
                    insert_message(
                        &pool_clone,
                        &chat.id,
                        if msg_idx % 2 == 0 { "user" } else { "assistant" },
                        "",
                        &format!("worker-{worker_idx}-msg-{msg_idx}"),
                        None,
                        false,
                    )
                    .await
                    .expect("concurrent wal insert must never return SQLITE_BUSY_SNAPSHOT");
                }
            }));
        }

        for handle in handles {
            handle.await.expect("worker panicked");
        }

        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn attachments_persist_across_list_and_rewind_cleanup() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-4o".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        let img1 = PreparedImage {
            id: "att-1".to_string(),
            filename: "first.png".to_string(),
            mime_type: "image/png".to_string(),
            storage_rel_path: format!("{}/att-1.png", chat.id),
            bytes: vec![1, 2, 3],
        };
        let img2 = PreparedImage {
            id: "att-2".to_string(),
            filename: "second.jpg".to_string(),
            mime_type: "image/jpeg".to_string(),
            storage_rel_path: format!("{}/att-2.jpg", chat.id),
            bytes: vec![4, 5, 6, 7],
        };

        let m1 = insert_user_message_with_attachments(&pool, &chat.id, "First", None, &[img1])
            .await
            .expect("insert msg 1");
        assert_eq!(m1.images.len(), 1);
        assert_eq!(m1.images[0].id, "att-1");

        insert_message(&pool, &chat.id, "assistant", "", "Reply 1", None, false)
            .await
            .expect("insert assistant 1");

        let m3 = insert_user_message_with_attachments(&pool, &chat.id, "", None, &[img2])
            .await
            .expect("insert image-only msg 3");
        assert_eq!(m3.seq, 3);
        assert_eq!(m3.images.len(), 1);
        assert_eq!(m3.images[0].id, "att-2");

        let (target_entries, all_rel) = collect_rewind_attachments(&pool, &chat.id, 3)
            .await
            .expect("collect rewind");
        assert_eq!(target_entries.len(), 1);
        assert_eq!(target_entries[0].0, "second.jpg");
        assert_eq!(all_rel.len(), 1);

        let rewound = rewind_messages(&pool, &chat.id, 3)
            .await
            .expect("rewind");
        assert_eq!(rewound.restored_text, "");
        assert_eq!(rewound.messages.len(), 2);
        assert_eq!(rewound.messages[0].images.len(), 1);
        assert_eq!(rewound.messages[0].images[0].id, "att-1");

        let listed = list_messages(&pool, &chat.id).await.expect("list");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].images.len(), 1);
        assert_eq!(listed[0].images[0].url, "/api/attachments/att-1");

        // Assistant View_Image attachments stay in TurnBlock::ToolCall.image, not MessageDto.images,
        // and rewind deletes them without restoring them as user composer images.
        let tool_img = PreparedImage {
            id: "tool-att-1".to_string(),
            filename: "inspect.png".to_string(),
            mime_type: "image/png".to_string(),
            storage_rel_path: format!("{}/tool-att-1.png", chat.id),
            bytes: vec![9, 8, 7],
        };
        let tool_blocks = vec![TurnBlock::ToolCall {
            id: "call_img_1".to_string(),
            name: "View_Image".to_string(),
            summary: "inspect.png".to_string(),
            arguments: "{\"path\":\"inspect.png\"}".to_string(),
            extra_content: None,
            result: Some("Loaded image".to_string()),
            is_error: false,
            duration_ms: Some(4),
            image: Some(Box::new(MessageImageDto {
                id: tool_img.id.clone(),
                filename: tool_img.filename.clone(),
                mime_type: tool_img.mime_type.clone(),
                url: AttachmentStore::attachment_url(&tool_img.id),
            })),
            images: Vec::new(),
            truncated: None,
        }];
        let asst_with_img = insert_assistant_message_with_attachments(
            &pool,
            &chat.id,
            "",
            "Done",
            Some(&tool_blocks),
            &[tool_img],
            None,
            false,
        )
        .await
        .expect("insert assistant with tool attachment");
        assert!(asst_with_img.images.is_empty());

        let listed_after_asst = list_messages(&pool, &chat.id).await.expect("list after asst");
        assert_eq!(listed_after_asst.len(), 3);
        assert!(listed_after_asst[2].images.is_empty());

        let (target_entries_all, all_rel_all) = collect_rewind_attachments(&pool, &chat.id, 1)
            .await
            .expect("collect rewind from seq 1");
        assert_eq!(target_entries_all.len(), 1);
        assert_eq!(target_entries_all[0].0, "first.png");
        assert_eq!(all_rel_all.len(), 2);
    }

    #[tokio::test]
    async fn user_segments_persist_and_restore_on_rewind() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        let segments = vec![
            MessageSegment::Text {
                text: "Explain ".to_string(),
            },
            MessageSegment::Quote {
                text: "cargo build --timings".to_string(),
            },
            MessageSegment::Text {
                text: " here".to_string(),
            },
        ];

        let saved = insert_user_message_with_attachments(
            &pool,
            &chat.id,
            "Explain [Quote #1] here",
            Some(&segments),
            &[],
        )
        .await
        .expect("insert segmented message");
        assert_eq!(saved.segments, segments);

        let listed = list_messages(&pool, &chat.id).await.expect("list messages");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].segments, segments);

        let rewound = rewind_messages(&pool, &chat.id, 1)
            .await
            .expect("rewind segmented message");
        assert_eq!(rewound.restored_segments, segments);
        assert!(rewound.messages.is_empty());
    }

    #[tokio::test]
    async fn assistant_checkpoint_upserts_and_recovers_interrupted_turns() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        // 1. First checkpoint (None) creates an assistant message with timings: None.
        let initial_blocks = vec![TurnBlock::ToolCall {
            id: "call_1".to_string(),
            name: "Read_File".to_string(),
            summary: "src/main.rs".to_string(),
            arguments: "{\"path\":\"src/main.rs\"}".to_string(),
            extra_content: None,
            result: None,
            is_error: false,
            duration_ms: None,
            image: None,
            images: Vec::new(),
            truncated: None,
        }];
        let first = upsert_assistant_checkpoint(
            &pool,
            &chat.id,
            None,
            "thinking-1",
            "partial-1",
            Some(&initial_blocks),
            &[],
            None,
            false,
        )
        .await
        .expect("insert initial checkpoint");
        assert_eq!(first.role, "assistant");
        assert_eq!(first.seq, 1);
        assert!(first.timings.is_none());
        assert!(!first.stopped);

        // Insert a user wakeup message in between.
        let wakeup = insert_message(&pool, &chat.id, "user", "", "wakeup", None, false)
            .await
            .expect("insert wakeup message");
        assert_eq!(wakeup.seq, 2);

        // 2. Second checkpoint (Some(&first.id)) updates the same id without duplicating,
        //    and moves seq to tail (MAX(seq) + 1 = 3).
        let updated = upsert_assistant_checkpoint(
            &pool,
            &chat.id,
            Some(&first.id),
            "thinking-2",
            "partial-2",
            Some(&initial_blocks),
            &[],
            None,
            false,
        )
        .await
        .expect("update checkpoint");
        assert_eq!(updated.id, first.id);
        assert_eq!(updated.seq, 3);
        assert_eq!(updated.content, "partial-2");
        assert!(updated.timings.is_none());

        let listed = list_messages(&pool, &chat.id).await.expect("list messages");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id, wakeup.id);
        assert_eq!(listed[1].id, first.id);

        // 3. recover_interrupted_assistant_messages finds timings_json IS NULL,
        //    closes pending ToolCall, sets stopped = true, and fills timings.
        let recovered_count = recover_interrupted_assistant_messages(&pool)
            .await
            .expect("recover interrupted messages");
        assert_eq!(recovered_count, 1);

        let after_recover = list_messages(&pool, &chat.id)
            .await
            .expect("list messages after recover");
        let recovered_msg = after_recover
            .iter()
            .find(|m| m.id == first.id)
            .expect("recovered message present");
        assert!(recovered_msg.stopped);
        assert!(recovered_msg.timings.is_some());
        match recovered_msg.blocks.first() {
            Some(TurnBlock::ToolCall {
                result, is_error, ..
            }) => {
                assert_eq!(
                    result.as_deref(),
                    Some("[Interrupted by backend restart]")
                );
                assert!(*is_error);
            }
            other => panic!("expected ToolCall block, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn compactions_order_block_before_full_seq_and_prune_on_rewind() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Medium, None)
            .await
            .expect("create chat");

        let m1 = insert_message(&pool, &chat.id, "user", "", "first prompt", None, false)
            .await
            .expect("insert m1");
        let m2 = insert_message(&pool, &chat.id, "assistant", "", "first answer", None, false)
            .await
            .expect("insert m2");
        let m3 = insert_message(&pool, &chat.id, "user", "", "second prompt", None, false)
            .await
            .expect("insert m3");
        let m4 = insert_message(&pool, &chat.id, "assistant", "", "second answer", None, false)
            .await
            .expect("insert m4");

        // Insert post-message compaction at seq 2 first, then a mid-turn block compaction at seq 2 block 1:
        // list_compactions must order (seq=2, block=Some(1)) BEFORE (seq=2, block=None).
        let c_full = insert_compaction(
            &pool,
            &chat.id,
            m2.seq,
            None,
            "keep architecture",
            "Summary after full seq 2",
            50_000,
            6_000,
        )
        .await
        .expect("insert full seq compaction");

        let c_block = insert_compaction(
            &pool,
            &chat.id,
            m2.seq,
            Some(1),
            "",
            "Summary after block 1 of seq 2",
            40_000,
            5_000,
        )
        .await
        .expect("insert block compaction");

        let c_later = insert_compaction(
            &pool,
            &chat.id,
            m4.seq,
            None,
            "focus later",
            "Summary after seq 4",
            90_000,
            9_500,
        )
        .await
        .expect("insert later compaction");

        let listed = list_compactions(&pool, &chat.id)
            .await
            .expect("list compactions");
        assert_eq!(listed.len(), 3);
        assert_eq!(listed[0].id, c_block.id);
        assert_eq!(listed[0].after_block_idx, Some(1));
        assert_eq!(listed[1].id, c_full.id);
        assert_eq!(listed[1].after_block_idx, None);
        assert_eq!(listed[2].id, c_later.id);

        let latest = get_latest_compaction(&pool, &chat.id)
            .await
            .expect("get latest compaction")
            .expect("latest exists");
        assert_eq!(latest.id, c_later.id);

        let updated_chat = get_chat(&pool, &chat.id).await.expect("get chat");
        assert_eq!(updated_chat.context_tokens, 9_500);

        // Rewind to m3 (seq 3): m3 & m4 are deleted, c_later (after_seq = 4 >= 3) is deleted,
        // while c_block and c_full (after_seq = 2 < 3) are preserved!
        let rewound = rewind_messages(&pool, &chat.id, m3.seq)
            .await
            .expect("rewind to m3");
        assert_eq!(rewound.messages.len(), 2);
        assert_eq!(rewound.messages[0].id, m1.id);
        assert_eq!(rewound.messages[1].id, m2.id);
        assert_eq!(rewound.compactions.len(), 2);
        assert_eq!(rewound.compactions[0].id, c_block.id);
        assert_eq!(rewound.compactions[1].id, c_full.id);
        assert_eq!(rewound.context_tokens, 6_000);

        let chat_after_rewind = get_chat(&pool, &chat.id).await.expect("get chat after rewind");
        assert_eq!(chat_after_rewind.context_tokens, 6_000);
    }

    #[tokio::test]
    async fn assistant_checkpoint_steer_seq_shift_updates_mid_turn_compaction_after_seq() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Medium, None)
            .await
            .expect("create chat");

        let user_msg = insert_message(&pool, &chat.id, "user", "", "start task", None, false)
            .await
            .expect("insert user msg");
        assert_eq!(user_msg.seq, 1);

        let initial_blocks = vec![TurnBlock::ToolCall {
            id: "call_compact".to_string(),
            name: "Compact".to_string(),
            summary: "Compact".to_string(),
            arguments: "{}".to_string(),
            extra_content: None,
            result: Some("Context compacted".to_string()),
            is_error: false,
            duration_ms: Some(120),
            image: None,
            images: Vec::new(),
            truncated: None,
        }];
        let cp1 = upsert_assistant_checkpoint(
            &pool,
            &chat.id,
            None,
            "thinking step 1",
            "",
            Some(&initial_blocks),
            &[],
            None,
            false,
        )
        .await
        .expect("initial checkpoint");
        assert_eq!(cp1.seq, 2);

        let mid_comp = insert_compaction(
            &pool,
            &chat.id,
            cp1.seq,
            Some(1),
            "focus mid-turn",
            "Mid-turn handoff summary",
            45_000,
            5_200,
        )
        .await
        .expect("insert mid-turn compaction");
        assert_eq!(mid_comp.after_seq, 2);
        assert_eq!(mid_comp.after_block_idx, Some(1));

        // Simulate a user steer message arriving before the assistant turn finishes.
        let steer_msg = insert_message(&pool, &chat.id, "user", "", "steer instruction", None, false)
            .await
            .expect("insert steer message");
        assert_eq!(steer_msg.seq, 3);

        let mut final_blocks = initial_blocks.clone();
        final_blocks.push(TurnBlock::Content {
            content: "post-compact answer".to_string(),
        });
        let timings = TurnTimings {
            stages: Vec::new(),
            total_ms: 500,
        };
        let cp_final = upsert_assistant_checkpoint(
            &pool,
            &chat.id,
            Some(&cp1.id),
            "thinking step 1",
            "post-compact answer",
            Some(&final_blocks),
            &[],
            Some(&timings),
            false,
        )
        .await
        .expect("final checkpoint");
        assert_eq!(cp_final.seq, 4);

        let compactions = list_compactions(&pool, &chat.id)
            .await
            .expect("list compactions after shift");
        assert_eq!(compactions.len(), 1);
        assert_eq!(compactions[0].id, mid_comp.id);
        assert_eq!(compactions[0].after_seq, 4);
        assert_eq!(compactions[0].after_block_idx, Some(1));
    }

    #[tokio::test]
    async fn backfill_missing_context_tokens_populates_non_empty_and_side_chats_only() {
        let pool = setup_test_pool().await;

        let empty_chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create empty chat");
        let active_chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Medium, None)
            .await
            .expect("create active chat");

        insert_message(&pool, &active_chat.id, "user", "", "hello world", None, false)
            .await
            .expect("insert user msg");
        insert_message(
            &pool,
            &active_chat.id,
            "assistant",
            "some reasoning",
            "detailed response text",
            None,
            false,
        )
        .await
        .expect("insert assistant msg");

        let side_chat = crate::db::subagents::create_side_chat(
            &pool,
            &active_chat.id,
            &crate::models::CreateSideChatRequest {
                provider_id: None,
                model: None,
                reasoning: None,
                access_mode: None,
            },
        )
        .await
        .expect("create side chat");
        assert!(side_chat.context_tokens > BASE_SYSTEM_AND_TOOLS_TOKENS);

        // Simulate legacy rows with context_tokens = 0 after migration.
        sqlx::query("UPDATE chats SET context_tokens = 0")
            .execute(&pool)
            .await
            .expect("reset context_tokens to 0");

        let updated = backfill_missing_context_tokens(&pool)
            .await
            .expect("backfill context_tokens");
        assert_eq!(updated, 2);

        let empty_after = get_chat(&pool, &empty_chat.id).await.expect("get empty chat");
        assert_eq!(empty_after.context_tokens, 0);

        let active_after = get_chat(&pool, &active_chat.id).await.expect("get active chat");
        assert!(active_after.context_tokens > BASE_SYSTEM_AND_TOOLS_TOKENS);

        let side_after = get_chat(&pool, &side_chat.id).await.expect("get side chat");
        assert_eq!(side_after.context_tokens, active_after.context_tokens);

        // Second run must be a no-op.
        let updated_again = backfill_missing_context_tokens(&pool)
            .await
            .expect("second backfill");
        assert_eq!(updated_again, 0);
    }

    #[tokio::test]
    async fn get_message_tool_call_fetches_single_tool_call_payload() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        let blocks = vec![
            TurnBlock::Thinking {
                content: "inspecting".to_string(),
            },
            TurnBlock::ToolCall {
                id: "tc-full-1".to_string(),
                name: "Read_File".to_string(),
                summary: "large.rs".to_string(),
                arguments: "{\"path\":\"large.rs\"}".to_string(),
                extra_content: None,
                result: Some("full-tool-output".to_string()),
                is_error: false,
                duration_ms: Some(15),
                image: None,
                images: Vec::new(),
                truncated: None,
            },
        ];
        let asst_msg = insert_message_full(
            &pool,
            &chat.id,
            "assistant",
            "inspecting",
            "",
            Some(&blocks),
            None,
            None,
            false,
        )
        .await
        .expect("insert assistant message");

        let fetched = get_message_tool_call(&pool, &chat.id, &asst_msg.id, "tc-full-1")
            .await
            .expect("query tool call")
            .expect("tool call found");
        assert_eq!(
            fetched,
            ToolCallDetailResponse {
                id: "tc-full-1".to_string(),
                arguments: "{\"path\":\"large.rs\"}".to_string(),
                result: Some("full-tool-output".to_string()),
            }
        );

        let missing_call = get_message_tool_call(&pool, &chat.id, &asst_msg.id, "missing")
            .await
            .expect("query missing tool call");
        assert!(missing_call.is_none());

        let wrong_chat = get_message_tool_call(&pool, "other-chat", &asst_msg.id, "tc-full-1")
            .await
            .expect("query wrong chat");
        assert!(wrong_chat.is_none());
    }

    #[tokio::test]
    async fn search_chats_respects_threshold_prompts_cyrillic_and_side_chats() {
        let pool = setup_test_pool().await;
        insert_test_project(&pool, "proj-h2k", "Harness2000", "C:\\Harness2000").await;

        let main_chat = create_chat(
            &pool,
            None,
            "gpt-5".to_string(),
            ReasoningLevel::Off,
            Some("proj-h2k".to_string()),
        )
        .await
        .expect("create main chat");
        sqlx::query("UPDATE chats SET title = 'Фикс аудио и звука', updated_at = '2026-11-21T10:00:00Z' WHERE id = ?")
            .bind(&main_chat.id)
            .execute(&pool)
            .await
            .expect("set main title");
        insert_message_full(
            &pool,
            &main_chat.id,
            "user",
            "",
            "Почини баг когда пропадает Микрофон после перезагрузки системы",
            None,
            None,
            None,
            false,
        )
        .await
        .expect("insert main user msg");
        // Autonomous wakeup message (must NOT match user prompt search)
        sqlx::query(
            "INSERT INTO messages (id, chat_id, seq, role, thinking, content, wakeup_source, created_at)
             VALUES ('wake-1', ?, 2, 'user', '', 'секретное_слово_wakeup', 'timer', '2026-11-21T10:01:00Z')",
        )
        .bind(&main_chat.id)
        .execute(&pool)
        .await
        .expect("insert wakeup msg");

        // Side chat inheriting project from root chat
        sqlx::query(
            "INSERT INTO chats (id, title, provider_id, model, reasoning, project_id, status, root_chat_id, parent_chat_id, agent_name, is_side_chat, created_at, updated_at)
             VALUES ('side-1', 'Прокрутка вкладок', NULL, 'gpt-5', 'off', NULL, 'idle', ?, ?, 'btw-1', 1, '2026-11-21T10:05:00Z', '2026-11-21T10:05:00Z')",
        )
        .bind(&main_chat.id)
        .bind(&main_chat.id)
        .execute(&pool)
        .await
        .expect("insert side chat");
        insert_message_full(
            &pool,
            "side-1",
            "user",
            "",
            "Добавь колесико мышки для свайпа боковых вкладок",
            None,
            None,
            None,
            false,
        )
        .await
        .expect("insert side user msg");

        // Subagent worker (must be excluded from search)
        sqlx::query(
            "INSERT INTO chats (id, title, provider_id, model, reasoning, project_id, status, root_chat_id, parent_chat_id, agent_name, is_side_chat, created_at, updated_at)
             VALUES ('sub-1', 'Микрофон worker', NULL, 'gpt-5', 'off', 'proj-h2k', 'idle', ?, ?, 'worker', 0, '2026-11-21T10:06:00Z', '2026-11-21T10:06:00Z')",
        )
        .bind(&main_chat.id)
        .bind(&main_chat.id)
        .execute(&pool)
        .await
        .expect("insert subagent");

        // 1. Empty query returns recent main + side chat, excludes subagent
        let recent = search_chats(&pool, "", None).await.expect("recent search");
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].id, "side-1");
        assert!(recent[0].is_side_chat);
        assert_eq!(recent[0].project_name.as_deref(), Some("Harness2000"));
        assert_eq!(recent[0].root_chat_id.as_deref(), Some(main_chat.id.as_str()));
        assert_eq!(recent[1].id, main_chat.id);

        // 2. 1-2 char query matches titles only (not prompts!)
        let short = search_chats(&pool, "ми", None).await.expect("short search");
        assert!(short.is_empty(), "2-char query should not match user prompts");
        let short_title = search_chats(&pool, "фи", None).await.expect("short title");
        assert_eq!(short_title.len(), 1);
        assert_eq!(short_title[0].id, main_chat.id);
        assert_eq!(short_title[0].match_source, "title");

        // 3. 3+ char Cyrillic case-insensitive prompt search finds prompt snippet & excludes subagent
        let prompt_hit = search_chats(&pool, "микрофон баг", None)
            .await
            .expect("prompt search");
        assert_eq!(prompt_hit.len(), 1);
        assert_eq!(prompt_hit[0].id, main_chat.id);
        assert_eq!(prompt_hit[0].match_source, "prompt");
        let snippet = prompt_hit[0].matched_snippet.as_deref().unwrap_or("");
        assert!(snippet.contains("Микрофон"), "snippet={snippet}");

        // 4. Wakeup messages are ignored
        let wakeup_hit = search_chats(&pool, "секретное_слово_wakeup", None)
            .await
            .expect("wakeup search");
        assert!(wakeup_hit.is_empty());

        // 5. Cross-field (title + prompt) match on side chat
        let cross = search_chats(&pool, "прокрутка колесико", None)
            .await
            .expect("cross search");
        assert_eq!(cross.len(), 1);
        assert_eq!(cross[0].id, "side-1");
        assert_eq!(cross[0].match_source, "both");
        assert!(cross[0].matched_snippet.as_deref().unwrap_or("").contains("колесико"));
    }

    #[tokio::test]
    async fn pin_and_unpin_chat_persists_and_orders_pinned_first() {
        let pool = setup_test_pool().await;
        let first = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create first chat");
        let second = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create second chat");
        let third = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create third chat");

        // Ensure deterministic updated_at ordering: third > second > first
        sqlx::query("UPDATE chats SET updated_at = '2026-01-01T00:00:01Z' WHERE id = ?")
            .bind(&first.id)
            .execute(&pool)
            .await
            .expect("set first updated_at");
        sqlx::query("UPDATE chats SET updated_at = '2026-01-01T00:00:02Z' WHERE id = ?")
            .bind(&second.id)
            .execute(&pool)
            .await
            .expect("set second updated_at");
        sqlx::query("UPDATE chats SET updated_at = '2026-01-01T00:00:03Z' WHERE id = ?")
            .bind(&third.id)
            .execute(&pool)
            .await
            .expect("set third updated_at");

        // Pin oldest chat -> moves to top without changing updated_at
        let pinned_first = update_chat(
            &pool,
            &first.id,
            &UpdateChatRequest {
                pinned: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("pin first");
        assert!(pinned_first.pinned_at.is_some());
        assert_eq!(pinned_first.updated_at, "2026-01-01T00:00:01Z");

        // Re-pinning is idempotent and keeps original pinned_at
        let repinned_first = update_chat(
            &pool,
            &first.id,
            &UpdateChatRequest {
                pinned: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("repin first");
        assert_eq!(repinned_first.pinned_at, pinned_first.pinned_at);

        // Pin second chat with a newer timestamp -> second should sit above first
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let pinned_second = update_chat(
            &pool,
            &second.id,
            &UpdateChatRequest {
                pinned: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("pin second");
        assert!(pinned_second.pinned_at > pinned_first.pinned_at);

        let listed = list_chats(&pool).await.expect("list after pins");
        let ids: Vec<&str> = listed.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec![second.id.as_str(), first.id.as_str(), third.id.as_str()]);

        // Updating another field preserves pinned_at
        let renamed = update_chat(
            &pool,
            &first.id,
            &UpdateChatRequest {
                title: Some("Pinned Title".to_string()),
                ..Default::default()
            },
        )
        .await
        .expect("rename pinned chat");
        assert_eq!(renamed.pinned_at, pinned_first.pinned_at);

        // Unpin both -> returns to original updated_at DESC order
        let unpinned_first = update_chat(
            &pool,
            &first.id,
            &UpdateChatRequest {
                pinned: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("unpin first");
        assert!(unpinned_first.pinned_at.is_none());
        let unpinned_second = update_chat(
            &pool,
            &second.id,
            &UpdateChatRequest {
                pinned: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("unpin second");
        assert!(unpinned_second.pinned_at.is_none());

        let after_unpin = list_chats(&pool).await.expect("list after unpin");
        let ids_after: Vec<&str> = after_unpin.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids_after, vec![third.id.as_str(), second.id.as_str(), first.id.as_str()]);
    }

    #[tokio::test]
    async fn rewind_archives_all_compact_branches_without_tool_outputs() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gemini-4-neon-xhigh".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        for i in 0..12 {
            let u = insert_message_full(
                &pool,
                &chat.id,
                "user",
                "",
                &format!("prompt {i}"),
                None,
                None,
                None,
                false,
            )
            .await
            .expect("insert user");
            let blocks = vec![TurnBlock::ToolCall {
                id: format!("tc-{i}"),
                name: "Read_File".to_string(),
                summary: "big.rs".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
                result: Some("HUGE_TOOL_OUTPUT_SHOULD_NOT_BE_ARCHIVED".to_string()),
                is_error: false,
                duration_ms: Some(10),
                image: None,
                images: Vec::new(),
                truncated: None,
            }];
            insert_message_full(
                &pool,
                &chat.id,
                "assistant",
                &format!("thought {i}"),
                &format!("reply {i}"),
                Some(&blocks),
                None,
                None,
                false,
            )
            .await
            .expect("insert assistant");
            rewind_messages(&pool, &chat.id, u.seq)
                .await
                .expect("rewind");
        }

        let branches = list_rewound_branches(&pool, &chat.id, 20)
            .await
            .expect("list rewound");
        assert_eq!(branches.len(), 12);
        assert_eq!(branches[0].message_count, 2);
        assert_eq!(branches[0].messages[0].content, "prompt 11");
        assert_eq!(branches[0].messages[1].thinking, "thought 11");
        assert_eq!(branches[0].messages[1].content, "reply 11");
        assert_eq!(branches[0].messages[1].tools, vec!["[tool: Read_File (big.rs)]"]);
        assert_eq!(branches[11].messages[0].content, "prompt 0");
    }

    #[tokio::test]
    async fn rewind_to_tool_truncates_message_and_archives_removed_suffix() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        insert_message(&pool, &chat.id, "user", "", "edit two files", None, false)
            .await
            .expect("insert user 1");

        let blocks_turn2 = vec![
            TurnBlock::Thinking {
                content: "plan step 1".to_string(),
            },
            TurnBlock::Content {
                content: "Doing step 1".to_string(),
            },
            TurnBlock::ToolCall {
                id: "tc_1".to_string(),
                name: "Write_File".to_string(),
                summary: "a.txt".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
                result: Some("ok 1".to_string()),
                is_error: false,
                duration_ms: Some(10),
                image: None,
                images: Vec::new(),
                truncated: None,
            },
            TurnBlock::Thinking {
                content: "plan step 2".to_string(),
            },
            TurnBlock::ToolCall {
                id: "tc_2".to_string(),
                name: "Write_File".to_string(),
                summary: "b.txt".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
                result: Some("ok 2".to_string()),
                is_error: false,
                duration_ms: Some(15),
                image: None,
                images: Vec::new(),
                truncated: None,
            },
            TurnBlock::Content {
                content: "All done".to_string(),
            },
        ];

        let assistant = insert_message_full(
            &pool,
            &chat.id,
            "assistant",
            "plan step 1\n\nplan step 2",
            "Doing step 1\n\nAll done",
            Some(&blocks_turn2),
            None,
            None,
            true,
        )
        .await
        .expect("insert assistant 2");
        assert_eq!(assistant.seq, 2);

        insert_message(&pool, &chat.id, "user", "", "follow up", None, false)
            .await
            .expect("insert user 3");

        let blocks_turn4 = vec![TurnBlock::ToolCall {
            id: "tc_3".to_string(),
            name: "Edit_File".to_string(),
            summary: "c.txt".to_string(),
            arguments: "{}".to_string(),
            extra_content: None,
            result: Some("ok 3".to_string()),
            is_error: false,
            duration_ms: Some(5),
            image: None,
            images: Vec::new(),
            truncated: None,
        }];
        insert_message_full(
            &pool,
            &chat.id,
            "assistant",
            "",
            "follow up done",
            Some(&blocks_turn4),
            None,
            None,
            false,
        )
        .await
        .expect("insert assistant 4");

        // Seed tool_snapshots + compactions to verify selective cleanup.
        let now = chrono::Utc::now().to_rfc3339();
        for (seq, tid) in [(2_i64, "tc_1"), (2_i64, "tc_2"), (4_i64, "tc_3")] {
            sqlx::query(
                "INSERT INTO tool_snapshots (chat_id, turn_seq, tool_call_id, project_id, project_path, before_tree, created_at, updated_at)
                 VALUES (?, ?, ?, 'p', '.', 't', ?, ?)",
            )
            .bind(&chat.id)
            .bind(seq)
            .bind(tid)
            .bind(&now)
            .bind(&now)
            .execute(&pool)
            .await
            .expect("seed tool_snapshot");
        }
        sqlx::query(
            "INSERT INTO chat_compactions (id, chat_id, after_seq, after_block_idx, focus, summary, tokens_before, tokens_after, created_at)
             VALUES ('c_keep', ?, 2, 2, '', 'keep', 100, 50, ?),
                    ('c_drop', ?, 2, 4, '', 'drop', 100, 50, ?)",
        )
        .bind(&chat.id)
        .bind(&now)
        .bind(&chat.id)
        .bind(&now)
        .execute(&pool)
        .await
        .expect("seed compactions");

        let plan = plan_tool_rewind(&pool, &chat.id, 2, "tc_2")
            .await
            .expect("plan tool rewind");
        assert!(plan.keep_target_message);
        assert_eq!(plan.target_idx, 4);
        assert_eq!(plan.removed_tool_ids, vec!["tc_2".to_string(), "tc_3".to_string()]);

        let resp = rewind_to_tool(&pool, &chat.id, 2, "tc_2")
            .await
            .expect("rewind_to_tool");
        assert!(resp.restored_text.is_empty());
        assert_eq!(resp.messages.len(), 2);
        assert_eq!(resp.messages[1].seq, 2);
        assert!(!resp.messages[1].stopped);
        assert_eq!(resp.messages[1].content, "Doing step 1");
        assert_eq!(resp.messages[1].blocks.len(), 4);
        assert_eq!(resp.compactions.len(), 1);
        assert_eq!(resp.compactions[0].id, "c_keep");

        let remaining_tool_snaps: Vec<String> = sqlx::query_scalar(
            "SELECT tool_call_id FROM tool_snapshots WHERE chat_id = ? ORDER BY tool_call_id ASC",
        )
        .bind(&chat.id)
        .fetch_all(&pool)
        .await
        .expect("query tool_snapshots");
        assert_eq!(remaining_tool_snaps, vec!["tc_1".to_string()]);

        let branches = list_rewound_branches(&pool, &chat.id, 10)
            .await
            .expect("list rewound branches");
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].rewind_from_seq, 2);
        assert_eq!(branches[0].message_count, 3);
        assert_eq!(branches[0].messages[0].seq, 2);
        assert_eq!(branches[0].messages[0].content, "All done");
        assert_eq!(
            branches[0].messages[0].tools,
            vec!["[tool: Write_File (b.txt)]"]
        );
        assert_eq!(branches[0].messages[1].seq, 3);
        assert_eq!(branches[0].messages[2].seq, 4);
    }

    #[tokio::test]
    async fn rewind_to_tool_deletes_message_when_only_thinking_precedes_target() {
        let pool = setup_test_pool().await;
        let chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        insert_message(&pool, &chat.id, "user", "", "start", None, false)
            .await
            .expect("insert user 1");

        let blocks = vec![
            TurnBlock::Thinking {
                content: "only thinking".to_string(),
            },
            TurnBlock::ToolCall {
                id: "tc_first".to_string(),
                name: "Write_File".to_string(),
                summary: "x.txt".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
                result: Some("ok".to_string()),
                is_error: false,
                duration_ms: Some(5),
                image: None,
                images: Vec::new(),
                truncated: None,
            },
            TurnBlock::Content {
                content: "wrote x".to_string(),
            },
        ];

        insert_message_full(
            &pool,
            &chat.id,
            "assistant",
            "only thinking",
            "wrote x",
            Some(&blocks),
            None,
            None,
            false,
        )
        .await
        .expect("insert assistant 2");

        let plan = plan_tool_rewind(&pool, &chat.id, 2, "tc_first")
            .await
            .expect("plan tool rewind");
        assert!(!plan.keep_target_message);
        assert_eq!(plan.target_idx, 1);

        let resp = rewind_to_tool(&pool, &chat.id, 2, "tc_first")
            .await
            .expect("rewind_to_tool");
        assert_eq!(resp.messages.len(), 1);
        assert_eq!(resp.messages[0].role, "user");
        assert_eq!(resp.messages[0].seq, 1);

        let branches = list_rewound_branches(&pool, &chat.id, 10)
            .await
            .expect("list rewound branches");
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].rewind_from_seq, 2);
        assert_eq!(branches[0].message_count, 1);
        assert_eq!(branches[0].messages[0].thinking, "only thinking");
        assert_eq!(branches[0].messages[0].content, "wrote x");
    }

    #[tokio::test]
    async fn create_and_update_chat_rule_profile_and_overrides() {
        let pool = setup_test_pool().await;

        let created = create_chat_with_options(
            &pool,
            "Profiled Chat",
            None,
            "gpt-5".to_string(),
            ReasoningLevel::Off,
            None,
            Some("  rust-backend  ".to_string()),
            Some(RuleOverrides {
                add: vec![" extra.md ".to_string(), "extra.md".to_string(), "".to_string()],
                exclude: vec![" legacy.md ".to_string()],
            }),
        )
        .await
        .expect("create chat with options");

        assert_eq!(created.rule_profile.as_deref(), Some("rust-backend"));
        assert_eq!(
            created.rule_overrides,
            Some(RuleOverrides {
                add: vec!["extra.md".to_string()],
                exclude: vec!["legacy.md".to_string()],
            })
        );

        let loaded = get_chat(&pool, &created.id).await.expect("get chat");
        assert_eq!(loaded.rule_profile, created.rule_profile);
        assert_eq!(loaded.rule_overrides, created.rule_overrides);

        let reset_default = update_chat(
            &pool,
            &created.id,
            &UpdateChatRequest {
                rule_profile: Some("Default".to_string()),
                rule_overrides: Some(RuleOverrides::default()),
                ..Default::default()
            },
        )
        .await
        .expect("reset rule profile and overrides");
        assert_eq!(reset_default.rule_profile, None);
        assert_eq!(reset_default.rule_overrides, None);

        let reloaded = get_chat(&pool, &created.id).await.expect("reloaded");
        assert_eq!(reloaded.rule_profile, None);
        assert_eq!(reloaded.rule_overrides, None);
    }

    #[tokio::test]
    async fn create_and_update_chat_access_mode() {
        let pool = setup_test_pool().await;

        let default_chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create default chat");
        assert_eq!(default_chat.access_mode, AccessMode::All);
        assert_eq!(
            get_chat_access_mode(&pool, &default_chat.id)
                .await
                .expect("get default access mode"),
            AccessMode::All
        );

        let ro_chat = create_chat_with_access_mode(
            &pool,
            "Read-Only Chat",
            None,
            "gpt-5".to_string(),
            ReasoningLevel::Off,
            None,
            None,
            None,
            AccessMode::ReadOnly,
        )
        .await
        .expect("create read-only chat");
        assert_eq!(ro_chat.access_mode, AccessMode::ReadOnly);
        assert_eq!(
            get_chat(&pool, &ro_chat.id)
                .await
                .expect("get read-only chat")
                .access_mode,
            AccessMode::ReadOnly
        );
        assert_eq!(
            get_chat_access_mode(&pool, &ro_chat.id)
                .await
                .expect("get read-only access mode"),
            AccessMode::ReadOnly
        );

        let original_updated_at = ro_chat.updated_at.clone();
        let switched_to_all = update_chat(
            &pool,
            &ro_chat.id,
            &UpdateChatRequest {
                access_mode: Some(AccessMode::All),
                ..Default::default()
            },
        )
        .await
        .expect("update access_mode to all");
        assert_eq!(switched_to_all.access_mode, AccessMode::All);
        assert_eq!(switched_to_all.updated_at, original_updated_at);
        assert_eq!(
            get_chat_access_mode(&pool, &ro_chat.id)
                .await
                .expect("get updated access mode"),
            AccessMode::All
        );

        let switched_back = update_chat(
            &pool,
            &ro_chat.id,
            &UpdateChatRequest {
                access_mode: Some(AccessMode::ReadOnly),
                ..Default::default()
            },
        )
        .await
        .expect("update access_mode back to read_only");
        assert_eq!(switched_back.access_mode, AccessMode::ReadOnly);
        assert_eq!(
            get_chat(&pool, &ro_chat.id)
                .await
                .expect("reload after update")
                .access_mode,
            AccessMode::ReadOnly
        );

        let missing_err = get_chat_access_mode(&pool, "missing-chat-id")
            .await
            .expect_err("missing chat should fail");
        assert!(matches!(missing_err, AppError::NotFound(_)));
    }
}
