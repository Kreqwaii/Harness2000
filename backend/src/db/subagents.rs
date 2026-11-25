use std::collections::{HashMap, HashSet};

use chrono::Utc;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::compaction;
use crate::db::chats::{
    get_chat_snapshot_messages, get_latest_compaction, list_messages, normalize_rule_overrides,
    normalize_rule_profile, serialize_rule_overrides, ChatRow, CHAT_SELECT_COLUMNS,
};
use crate::error::AppError;
use crate::models::{
    AccessMode, AgentMessageDto, ChatSummary, CreateSideChatRequest, MessageDto, ReasoningLevel,
    RuleOverrides, TurnTimings,
};

const MAX_AGENT_NAME_CHARS: usize = 36;

/// Parameters for spawning a persisted subagent chat inside a root chat swarm.
pub struct CreateSubagentParams {
    pub root_chat_id: String,
    pub parent_chat_id: String,
    pub requested_name: Option<String>,
    pub agent_role: String,
    pub provider_id: Option<String>,
    pub model: String,
    pub reasoning: ReasoningLevel,
    pub project_id: Option<String>,
    pub read_only: bool,
    pub can_spawn: bool,
    pub can_create_chat: bool,
    pub include_rules: bool,
    pub rule_profile: Option<String>,
    pub rule_overrides: Option<RuleOverrides>,
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Option<Vec<String>>,
    pub enabled_mcp_servers: Vec<String>,
    pub spawned_on_root_seq: Option<i64>,
    pub spawned_on_tool_call_id: Option<String>,
    pub auto_delete_on_finish: bool,
    pub no_tools: bool,
}

/// Computed rollback plan across all subagents belonging to a root chat when rewinding to `target_root_seq`.
#[derive(Debug, Clone, Default)]
pub struct SwarmRewindPlan {
    /// Subagent chat IDs spawned at or after `target_root_seq` (including any descendants), to be fully rolled back from `seq = 1` and deleted.
    pub deleted_subagent_ids: Vec<String>,
    /// Earlier subagent `(chat_id, first_sub_seq)` pairs that remain alive but have messages with `origin_root_seq >= target_root_seq`.
    pub partial_subagent_rewinds: Vec<(String, i64)>,
    /// Relative attachment storage paths belonging to rewound or deleted subagent messages.
    pub attachment_rel_paths_to_delete: Vec<String>,
}

#[derive(sqlx::FromRow)]
struct AgentMessageRow {
    id: String,
    root_chat_id: String,
    sender_chat_id: String,
    sender_name: String,
    recipient_chat_id: String,
    recipient_name: String,
    content: String,
    origin_root_seq: Option<i64>,
    created_at: String,
}

impl From<AgentMessageRow> for AgentMessageDto {
    fn from(row: AgentMessageRow) -> Self {
        Self {
            id: row.id,
            root_chat_id: row.root_chat_id,
            sender_chat_id: row.sender_chat_id,
            sender_name: row.sender_name,
            recipient_chat_id: row.recipient_chat_id,
            recipient_name: row.recipient_name,
            content: row.content,
            origin_root_seq: row.origin_root_seq,
            created_at: row.created_at,
        }
    }
}

/// Returns the canonical root chat ID for either a root chat or a subagent chat.
pub fn root_id_of(chat: &ChatSummary) -> &str {
    chat.root_chat_id.as_deref().unwrap_or(&chat.id)
}

/// Returns the display handle (without leading `@`) for any chat in a swarm (`"main"` for a root chat).
pub fn agent_handle_of(chat: &ChatSummary) -> String {
    if chat.is_root_chat() {
        return "main".to_string();
    }
    chat.agent_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| chat.id.chars().take(8).collect())
}

fn sanitize_agent_base_name(raw: Option<&str>) -> Option<String> {
    let input = raw?.trim().trim_start_matches('@').trim();
    if input.is_empty() {
        return None;
    }

    let mut out = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            out.push(ch);
            prev_dash = false;
        } else if (ch == '-' || ch.is_whitespace() || ch == '.') && !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
        if out.chars().count() >= MAX_AGENT_NAME_CHARS {
            break;
        }
    }

    let cleaned = out.trim_matches('-').to_string();
    if cleaned.is_empty() {
        return None;
    }

    let lower = cleaned.to_ascii_lowercase();
    if matches!(lower.as_str(), "main" | "root" | "user" | "orchestrator") {
        return Some(format!("sub-{cleaned}"));
    }

    Some(cleaned)
}

fn pick_unique_agent_name(existing_lower: &HashSet<String>, requested: Option<&str>) -> String {
    if let Some(base) = sanitize_agent_base_name(requested) {
        if !existing_lower.contains(&base.to_ascii_lowercase()) {
            return base;
        }
        let mut suffix = 2_usize;
        loop {
            let candidate = format!("{base}-{suffix}");
            if !existing_lower.contains(&candidate.to_ascii_lowercase()) {
                return candidate;
            }
            suffix += 1;
        }
    }

    let mut idx = 1_usize;
    loop {
        let candidate = format!("agent-{idx}");
        if !existing_lower.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
        idx += 1;
    }
}

/// Creates a subagent chat row with an atomically disambiguated handle inside `root_chat_id`.
pub async fn create_subagent(
    pool: &SqlitePool,
    params: CreateSubagentParams,
) -> Result<ChatSummary, AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    // Acquire WAL write lock first against the root chat to serialize concurrent handle allocation.
    let root_exists = sqlx::query(
        "UPDATE chats SET updated_at = updated_at WHERE id = ? AND parent_chat_id IS NULL AND is_side_chat = 0",
    )
        .bind(&params.root_chat_id)
        .execute(&mut *tx)
        .await?;

    if root_exists.rows_affected() == 0 {
        return Err(AppError::NotFound(format!(
            "Root chat '{}' not found",
            params.root_chat_id
        )));
    }

    let parent_exists: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM chats WHERE id = ? AND (id = ? OR root_chat_id = ?)",
    )
    .bind(&params.parent_chat_id)
    .bind(&params.root_chat_id)
    .bind(&params.root_chat_id)
    .fetch_optional(&mut *tx)
    .await?;

    if parent_exists.is_none() {
        return Err(AppError::NotFound(format!(
            "Parent agent '{}' not found in root session '{}'",
            params.parent_chat_id, params.root_chat_id
        )));
    }

    let existing_names: Vec<String> = sqlx::query_scalar(
        "SELECT agent_name FROM chats WHERE root_chat_id = ? AND agent_name IS NOT NULL",
    )
    .bind(&params.root_chat_id)
    .fetch_all(&mut *tx)
    .await?;

    let existing_lower: HashSet<String> = existing_names
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let agent_name = pick_unique_agent_name(&existing_lower, params.requested_name.as_deref());
    let title = format!("@{agent_name}");
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let role_trimmed = params.agent_role.trim().to_string();
    let provider_id = params
        .provider_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = params.model.trim().to_string();
    let project_id = params
        .project_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let cleaned_tools = params.allowed_tools.map(|list| {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in list {
            let trimmed = item.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
        out
    });
    let allowed_tools_json = match cleaned_tools {
        Some(ref list) => Some(serde_json::to_string(list).map_err(|e| {
            AppError::Internal(format!("Failed to serialize allowed_tools: {e}"))
        })?),
        None => None,
    };

    let cleaned_denied_tools = params.denied_tools.and_then(|list| {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in list {
            let trimmed = item.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    });
    let denied_tools_json = match cleaned_denied_tools {
        Some(ref list) => Some(serde_json::to_string(list).map_err(|e| {
            AppError::Internal(format!("Failed to serialize denied_tools: {e}"))
        })?),
        None => None,
    };

    let mut mcp_seen = HashSet::new();
    let cleaned_mcp_servers: Vec<String> = params
        .enabled_mcp_servers
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && mcp_seen.insert(s.clone()))
        .collect();
    let enabled_mcp_servers_json = serde_json::to_string(&cleaned_mcp_servers).map_err(|e| {
        AppError::Internal(format!("Failed to serialize enabled_mcp_servers: {e}"))
    })?;

    let spawned_on_tool_call_id = params
        .spawned_on_tool_call_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let rule_profile = normalize_rule_profile(params.rule_profile);
    let rule_overrides = normalize_rule_overrides(params.rule_overrides);
    let rule_overrides_json = serialize_rule_overrides(&rule_overrides)?;

    sqlx::query(
        "INSERT INTO chats
            (id, title, provider_id, model, reasoning, project_id, status, root_chat_id, parent_chat_id, agent_name, agent_role, read_only, access_mode, can_spawn, can_create_chat, include_rules, rule_profile, rule_overrides_json, allowed_tools_json, denied_tools_json, enabled_mcp_servers_json, spawned_on_root_seq, spawned_on_tool_call_id, is_side_chat, auto_delete_on_finish, no_tools, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, 'idle', ?, ?, ?, ?, ?, 'all', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&title)
    .bind(&provider_id)
    .bind(&model)
    .bind(params.reasoning.as_str())
    .bind(&project_id)
    .bind(&params.root_chat_id)
    .bind(&params.parent_chat_id)
    .bind(&agent_name)
    .bind(&role_trimmed)
    .bind(if params.read_only { 1_i64 } else { 0_i64 })
    .bind(if params.can_spawn { 1_i64 } else { 0_i64 })
    .bind(if params.can_create_chat { 1_i64 } else { 0_i64 })
    .bind(if params.include_rules { 1_i64 } else { 0_i64 })
    .bind(&rule_profile)
    .bind(&rule_overrides_json)
    .bind(&allowed_tools_json)
    .bind(&denied_tools_json)
    .bind(&enabled_mcp_servers_json)
    .bind(params.spawned_on_root_seq)
    .bind(&spawned_on_tool_call_id)
    .bind(if params.auto_delete_on_finish { 1_i64 } else { 0_i64 })
    .bind(if params.no_tools { 1_i64 } else { 0_i64 })
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(ChatSummary {
        id,
        title,
        provider_id,
        model,
        reasoning: params.reasoning,
        project_id,
        status: "idle".to_string(),
        root_chat_id: Some(params.root_chat_id),
        parent_chat_id: Some(params.parent_chat_id),
        agent_name: Some(agent_name),
        agent_role: role_trimmed,
        read_only: params.read_only,
        access_mode: AccessMode::All,
        can_spawn: params.can_spawn,
        can_create_chat: params.can_create_chat,
        include_rules: params.include_rules,
        rule_profile,
        rule_overrides,
        allowed_tools: cleaned_tools,
        denied_tools: cleaned_denied_tools,
        enabled_mcp_servers: cleaned_mcp_servers,
        spawned_on_root_seq: params.spawned_on_root_seq,
        spawned_on_tool_call_id,
        is_side_chat: false,
        auto_delete_on_finish: params.auto_delete_on_finish,
        no_tools: params.no_tools,
        context_tokens: 0,
        pinned_at: None,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Branches a new `/btw` side chat off `source_chat_id`, freezing a snapshot of its context at creation time.
pub async fn create_side_chat(
    pool: &SqlitePool,
    source_chat_id: &str,
    req: &CreateSideChatRequest,
) -> Result<ChatSummary, AppError> {
    let source = crate::db::chats::get_chat(pool, source_chat_id).await?;
    let root_chat_id = root_id_of(&source).to_string();

    let latest_compaction = get_latest_compaction(pool, &source.id).await?;
    let source_messages = list_messages(pool, &source.id).await?;
    let full_snapshot = if let Some(comp) = latest_compaction {
        let mut snap = Vec::with_capacity(2 + source_messages.len());
        snap.push(MessageDto {
            id: String::new(),
            chat_id: source.id.clone(),
            seq: 0,
            role: "user".to_string(),
            thinking: String::new(),
            content: compaction::format_compacted_handoff_user_message(&comp.summary),
            segments: Vec::new(),
            blocks: Vec::new(),
            file_changes: Vec::new(),
            images: Vec::new(),
            wakeup_source: None,
            origin_root_seq: None,
            timings: None,
            stopped: false,
            created_at: comp.created_at.clone(),
        });
        snap.push(MessageDto {
            id: String::new(),
            chat_id: source.id.clone(),
            seq: 0,
            role: "assistant".to_string(),
            thinking: String::new(),
            content: compaction::COMPACT_HANDOFF_ACK.to_string(),
            segments: Vec::new(),
            blocks: Vec::new(),
            file_changes: Vec::new(),
            images: Vec::new(),
            wakeup_source: None,
            origin_root_seq: None,
            timings: Some(TurnTimings {
                stages: Vec::new(),
                total_ms: 0,
            }),
            stopped: false,
            created_at: comp.created_at.clone(),
        });

        for msg in source_messages {
            if msg.seq < comp.after_seq {
                continue;
            }
            if msg.seq == comp.after_seq {
                if let Some(block_idx) = comp.after_block_idx {
                    if let Some(sliced) = compaction::slice_message_blocks_from(msg, block_idx) {
                        snap.push(sliced);
                    }
                }
                continue;
            }
            snap.push(msg);
        }
        snap
    } else {
        let mut snap = get_chat_snapshot_messages(pool, &source.id).await?;
        snap.extend(source_messages);
        snap
    };
    let snapshot_json = serde_json::to_string(&full_snapshot)
        .map_err(|e| AppError::Internal(format!("Failed to serialize side chat snapshot: {e}")))?;
    let initial_context_tokens =
        crate::db::chats::estimate_persisted_chat_tokens(&full_snapshot, &[]);
    let initial_context_tokens_db = initial_context_tokens.min(i64::MAX as u64) as i64;

    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let root_exists = sqlx::query(
        "UPDATE chats SET updated_at = updated_at WHERE id = ? AND parent_chat_id IS NULL AND is_side_chat = 0",
    )
    .bind(&root_chat_id)
    .execute(&mut *tx)
    .await?;

    if root_exists.rows_affected() == 0 {
        return Err(AppError::NotFound(format!(
            "Root chat '{root_chat_id}' not found"
        )));
    }

    let existing_names: Vec<String> = sqlx::query_scalar(
        "SELECT agent_name FROM chats WHERE root_chat_id = ? AND agent_name IS NOT NULL",
    )
    .bind(&root_chat_id)
    .fetch_all(&mut *tx)
    .await?;

    let existing_lower: HashSet<String> = existing_names
        .into_iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    let mut idx = 1_usize;
    let agent_name = loop {
        let candidate = format!("btw-{idx}");
        if !existing_lower.contains(&candidate) {
            break candidate;
        }
        idx += 1;
    };

    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let provider_id = req
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| source.provider_id.clone());
    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| source.model.clone());
    let reasoning = req.reasoning.unwrap_or(source.reasoning);
    let access_mode = req.access_mode.unwrap_or(source.access_mode);
    let project_id = source.project_id.clone();
    let rule_profile = normalize_rule_profile(source.rule_profile.clone());
    let rule_overrides = normalize_rule_overrides(source.rule_overrides.clone());
    let rule_overrides_json = serialize_rule_overrides(&rule_overrides)?;

    sqlx::query(
        "INSERT INTO chats
            (id, title, provider_id, model, reasoning, project_id, status, root_chat_id, parent_chat_id, agent_name, agent_role, read_only, access_mode, can_spawn, can_create_chat, include_rules, rule_profile, rule_overrides_json, allowed_tools_json, spawned_on_root_seq, is_side_chat, auto_delete_on_finish, snapshot_messages_json, context_tokens, created_at, updated_at)
         VALUES (?, '', ?, ?, ?, ?, 'idle', ?, NULL, ?, '', 0, ?, 1, 1, 1, ?, ?, NULL, NULL, 1, 0, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&provider_id)
    .bind(&model)
    .bind(reasoning.as_str())
    .bind(&project_id)
    .bind(&root_chat_id)
    .bind(&agent_name)
    .bind(access_mode.as_str())
    .bind(&rule_profile)
    .bind(&rule_overrides_json)
    .bind(&snapshot_json)
    .bind(initial_context_tokens_db)
    .bind(&now)
    .bind(&now)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(ChatSummary {
        id,
        title: String::new(),
        provider_id,
        model,
        reasoning,
        project_id,
        status: "idle".to_string(),
        root_chat_id: Some(root_chat_id),
        parent_chat_id: None,
        agent_name: Some(agent_name),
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
        is_side_chat: true,
        auto_delete_on_finish: false,
        no_tools: false,
        context_tokens: initial_context_tokens,
        pinned_at: None,
        created_at: now.clone(),
        updated_at: now,
    })
}

/// Lists all subagent chats belonging to `root_chat_id` ordered by creation order (excludes `/btw` side chats).
pub async fn list_swarm_subagents(
    pool: &SqlitePool,
    root_chat_id: &str,
) -> Result<Vec<ChatSummary>, AppError> {
    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         WHERE root_chat_id = ? AND is_side_chat = 0
         ORDER BY created_at ASC, rowid ASC"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query)
        .bind(root_chat_id)
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

/// Lists all `/btw` side chats belonging to `root_chat_id` ordered by creation order.
pub async fn list_side_chats(
    pool: &SqlitePool,
    root_chat_id: &str,
) -> Result<Vec<ChatSummary>, AppError> {
    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         WHERE root_chat_id = ? AND is_side_chat = 1
         ORDER BY created_at ASC, rowid ASC"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query)
        .bind(root_chat_id)
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

/// Lists all `/btw` side chats across all root chats ordered by pinned state then recent activity.
pub async fn list_all_side_chats(pool: &SqlitePool) -> Result<Vec<ChatSummary>, AppError> {
    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         WHERE is_side_chat = 1 AND root_chat_id IS NOT NULL
         ORDER BY (pinned_at IS NOT NULL) DESC, pinned_at DESC, updated_at DESC, created_at DESC"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query)
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

/// Lists all peers (both subagents and `/btw` side chats) belonging to `root_chat_id`.
pub async fn list_root_session_peers(
    pool: &SqlitePool,
    root_chat_id: &str,
) -> Result<Vec<ChatSummary>, AppError> {
    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         WHERE root_chat_id = ?
         ORDER BY created_at ASC, rowid ASC"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query)
        .bind(root_chat_id)
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

/// Returns `target_chat_id` followed by all transitive `parent_chat_id` descendant subagent IDs beneath it.
/// Side chats (`parent_chat_id = NULL`) are isolated from the main chat's stop/rewind tree.
pub async fn list_subtree_chat_ids(
    pool: &SqlitePool,
    target_chat_id: &str,
) -> Result<Vec<String>, AppError> {
    let target = crate::db::chats::get_chat(pool, target_chat_id).await?;
    let root_id = root_id_of(&target);
    let subagents = list_swarm_subagents(pool, root_id).await?;

    let mut children_by_parent: HashMap<String, Vec<String>> = HashMap::new();
    for sub in subagents {
        if let Some(parent_id) = sub.parent_chat_id {
            children_by_parent.entry(parent_id).or_default().push(sub.id);
        }
    }

    let mut result = vec![target.id.clone()];
    let mut cursor = 0;
    while cursor < result.len() {
        let cur = result[cursor].clone();
        cursor += 1;
        if let Some(children) = children_by_parent.get(&cur) {
            for child in children {
                result.push(child.clone());
            }
        }
    }

    Ok(result)
}

/// Returns all chat IDs that will be removed from SQLite when deleting `target_chat_id`
/// (for a main root chat, includes all its side chats and subagents due to `ON DELETE CASCADE`).
pub async fn list_delete_chat_ids(
    pool: &SqlitePool,
    target_chat_id: &str,
) -> Result<Vec<String>, AppError> {
    let target = crate::db::chats::get_chat(pool, target_chat_id).await?;
    if target.is_root_chat() {
        let peers = list_root_session_peers(pool, &target.id).await?;
        let mut all = Vec::with_capacity(1 + peers.len());
        all.push(target.id);
        for p in peers {
            all.push(p.id);
        }
        return Ok(all);
    }
    list_subtree_chat_ids(pool, target_chat_id).await
}

/// Returns true iff `target_chat_id` is a strict `parent_chat_id` descendant spawned beneath `ancestor_chat_id`.
pub async fn is_strict_spawned_descendant(
    pool: &SqlitePool,
    ancestor_chat_id: &str,
    target_chat_id: &str,
) -> Result<bool, AppError> {
    if ancestor_chat_id == target_chat_id {
        return Ok(false);
    }
    let mut cur_id = target_chat_id.to_string();
    let mut visited = HashSet::new();
    while visited.insert(cur_id.clone()) {
        let parent_opt: Option<String> =
            sqlx::query_scalar("SELECT parent_chat_id FROM chats WHERE id = ?")
                .bind(&cur_id)
                .fetch_optional(pool)
                .await?
                .flatten();
        let Some(parent_id) = parent_opt else {
            return Ok(false);
        };
        if parent_id == ancestor_chat_id {
            return Ok(true);
        }
        cur_id = parent_id;
    }
    Ok(false)
}

/// Resolves an agent handle (`"main"`, `"@reverser"`, `"@btw-1"`) within `root_chat_id`.
pub async fn resolve_agent_in_swarm(
    pool: &SqlitePool,
    root_chat_id: &str,
    target_query: &str,
) -> Result<ChatSummary, AppError> {
    let raw = target_query.trim();
    if raw.is_empty() {
        return Err(AppError::BadRequest(
            "Target agent name or id cannot be empty".to_string(),
        ));
    }

    let stripped = raw.trim_start_matches('@').trim();
    let lower = stripped.to_ascii_lowercase();

    if matches!(lower.as_str(), "main" | "root" | "orchestrator") || stripped == root_chat_id {
        return crate::db::chats::get_chat(pool, root_chat_id).await;
    }

    let peers = list_root_session_peers(pool, root_chat_id).await?;
    if let Some(by_id) = peers.iter().find(|s| s.id == raw || s.id == stripped) {
        return Ok(by_id.clone());
    }
    if let Some(by_name) = peers.into_iter().find(|s| {
        s.agent_name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(stripped))
    }) {
        return Ok(by_name);
    }

    Err(AppError::NotFound(format!(
        "Agent '{raw}' not found in this session (use List_Agents to see active agents)"
    )))
}

/// Resolves any agent or chat globally: local session handle (`@main`, `@scout`, `@btw-1`), exact UUID, or unique short ID prefix (`>= 4` hex chars).
pub async fn resolve_agent_global(
    pool: &SqlitePool,
    caller_root_chat_id: &str,
    target_query: &str,
) -> Result<ChatSummary, AppError> {
    let raw = target_query.trim();
    if raw.is_empty() {
        return Err(AppError::BadRequest(
            "Target chat/agent id cannot be empty".to_string(),
        ));
    }

    let stripped = raw.trim_start_matches(['@', '#']).trim();
    let lower = stripped.to_ascii_lowercase();

    if matches!(lower.as_str(), "main" | "root" | "orchestrator") || stripped == caller_root_chat_id
    {
        return crate::db::chats::get_chat(pool, caller_root_chat_id).await;
    }

    // 1. Exact UUID match across all chats.
    let exact_query = format!("SELECT {CHAT_SELECT_COLUMNS} FROM chats WHERE id = ? OR id = ? LIMIT 1");
    if let Some(row) = sqlx::query_as::<_, ChatRow>(&exact_query)
        .bind(raw)
        .bind(stripped)
        .fetch_optional(pool)
        .await?
    {
        return Ok(ChatSummary::from(row));
    }

    // 2. Local session @handle match (own subagents and own @btw-N side chats).
    let peers = list_root_session_peers(pool, caller_root_chat_id).await?;
    if let Some(by_name) = peers.into_iter().find(|s| {
        s.agent_name
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(stripped))
    }) {
        return Ok(by_name);
    }

    // 3. Unique short ID prefix match across all chats (strictly ID-based, min 4 hex/hyphen chars).
    let is_id_prefix = stripped.len() >= 4
        && stripped
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-');
    if is_id_prefix {
        let like_pattern = format!("{lower}%");
        let prefix_query = format!(
            "SELECT {CHAT_SELECT_COLUMNS} FROM chats WHERE LOWER(id) LIKE ? ORDER BY updated_at DESC LIMIT 5"
        );
        let matches = sqlx::query_as::<_, ChatRow>(&prefix_query)
            .bind(&like_pattern)
            .fetch_all(pool)
            .await?;

        if matches.len() == 1 {
            return Ok(ChatSummary::from(matches.into_iter().next().unwrap()));
        }
        if matches.len() > 1 {
            let ids = matches
                .iter()
                .map(|r| r.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            return Err(AppError::BadRequest(format!(
                "Ambiguous short ID prefix '{stripped}' matched multiple chats: [{ids}]. Pass a longer ID prefix."
            )));
        }
    }

    Err(AppError::NotFound(format!(
        "Agent or chat '{raw}' not found. Address other chats by their ID (short 8-char prefix or full ID) from <active_agents> or List_Agents."
    )))
}

/// Lists all chats/agents across the entire workspace that were active since `since_rfc3339` or have `status = 'generating'`.
pub async fn list_recent_or_generating_chats(
    pool: &SqlitePool,
    since_rfc3339: &str,
) -> Result<Vec<ChatSummary>, AppError> {
    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         WHERE status = 'generating' OR updated_at >= ?
         ORDER BY updated_at DESC, created_at DESC"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query)
        .bind(since_rfc3339)
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

/// Lists all chats, side chats, and subagents in the database (optionally filtered by substring `search` on id, title, or handle).
pub async fn list_all_chats_global(
    pool: &SqlitePool,
    search: Option<&str>,
    limit: usize,
) -> Result<Vec<ChatSummary>, AppError> {
    let capped = limit.clamp(1, 500) as i64;
    let trimmed = search.map(str::trim).filter(|s| !s.is_empty());

    if let Some(q) = trimmed {
        let pattern = format!("%{}%", q.to_ascii_lowercase());
        let query = format!(
            "SELECT {CHAT_SELECT_COLUMNS}
             FROM chats
             WHERE LOWER(id) LIKE ? OR LOWER(title) LIKE ? OR LOWER(COALESCE(agent_name, '')) LIKE ?
             ORDER BY updated_at DESC, created_at DESC
             LIMIT ?"
        );
        let rows = sqlx::query_as::<_, ChatRow>(&query)
            .bind(&pattern)
            .bind(&pattern)
            .bind(&pattern)
            .bind(capped)
            .fetch_all(pool)
            .await?;
        return Ok(rows.into_iter().map(ChatSummary::from).collect());
    }

    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         ORDER BY updated_at DESC, created_at DESC
         LIMIT ?"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query)
        .bind(capped)
        .fetch_all(pool)
        .await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

/// Resolves the active `origin_root_seq` for outgoing spawns/messages originating from `chat`.
/// Side chats (`is_side_chat`) and subagents spawned beneath side chats always return `None` so main-chat Rewind never touches them.
pub async fn resolve_current_origin_root_seq(
    pool: &SqlitePool,
    chat: &ChatSummary,
) -> Result<Option<i64>, AppError> {
    if chat.is_side_chat {
        return Ok(None);
    }
    if chat.is_root_chat() {
        let seq: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(seq) FROM messages WHERE chat_id = ? AND role = 'user' AND wakeup_source IS NULL",
        )
        .bind(&chat.id)
        .fetch_one(pool)
        .await?;
        return Ok(seq);
    }

    if let Some(ref root_id) = chat.root_chat_id {
        if !is_strict_spawned_descendant(pool, root_id, &chat.id).await? {
            return Ok(None);
        }
    }

    let latest_msg_origin: Option<i64> = sqlx::query_scalar(
        "SELECT origin_root_seq FROM messages WHERE chat_id = ? AND origin_root_seq IS NOT NULL ORDER BY seq DESC LIMIT 1",
    )
    .bind(&chat.id)
    .fetch_optional(pool)
    .await?
    .flatten();

    if latest_msg_origin.is_some() {
        return Ok(latest_msg_origin);
    }
    if chat.spawned_on_root_seq.is_some() {
        return Ok(chat.spawned_on_root_seq);
    }
    if let Some(ref root_id) = chat.root_chat_id {
        let root_seq: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(seq) FROM messages WHERE chat_id = ? AND role = 'user' AND wakeup_source IS NULL",
        )
        .bind(root_id)
        .fetch_one(pool)
        .await?;
        return Ok(root_seq);
    }
    Ok(None)
}

/// Persists an inter-agent communication edge for the graph and message audit log.
#[allow(clippy::too_many_arguments)]
pub async fn insert_agent_message(
    pool: &SqlitePool,
    root_chat_id: &str,
    sender_chat_id: &str,
    sender_name: &str,
    recipient_chat_id: &str,
    recipient_name: &str,
    content: &str,
    origin_root_seq: Option<i64>,
) -> Result<AgentMessageDto, AppError> {
    let id = Uuid::new_v4().to_string();
    let created_at = Utc::now().to_rfc3339();

    let _write_guard = crate::db::acquire_write_guard().await;
    sqlx::query(
        "INSERT INTO agent_messages
            (id, root_chat_id, sender_chat_id, sender_name, recipient_chat_id, recipient_name, content, origin_root_seq, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(root_chat_id)
    .bind(sender_chat_id)
    .bind(sender_name)
    .bind(recipient_chat_id)
    .bind(recipient_name)
    .bind(content)
    .bind(origin_root_seq)
    .bind(&created_at)
    .execute(pool)
    .await?;

    Ok(AgentMessageDto {
        id,
        root_chat_id: root_chat_id.to_string(),
        sender_chat_id: sender_chat_id.to_string(),
        sender_name: sender_name.to_string(),
        recipient_chat_id: recipient_chat_id.to_string(),
        recipient_name: recipient_name.to_string(),
        content: content.to_string(),
        origin_root_seq,
        created_at,
    })
}

/// Lists all persisted inter-agent communication edges for `root_chat_id` in chronological order.
pub async fn list_agent_messages(
    pool: &SqlitePool,
    root_chat_id: &str,
) -> Result<Vec<AgentMessageDto>, AppError> {
    let rows = sqlx::query_as::<_, AgentMessageRow>(
        "SELECT id, root_chat_id, sender_chat_id, sender_name, recipient_chat_id, recipient_name, content, origin_root_seq, created_at
         FROM agent_messages
         WHERE root_chat_id = ?
         ORDER BY created_at ASC, rowid ASC",
    )
    .bind(root_chat_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(AgentMessageDto::from).collect())
}

/// Computes which subagents must be deleted vs partially rewound when `root_chat_id` rewinds to `target_root_seq`.
/// Side chats and any subagents spawned beneath side chats are excluded from main-chat rewind.
pub async fn plan_swarm_rewind(
    pool: &SqlitePool,
    root_chat_id: &str,
    target_root_seq: i64,
) -> Result<SwarmRewindPlan, AppError> {
    plan_swarm_rewind_inner(pool, root_chat_id, target_root_seq, |sub| {
        sub.spawned_on_root_seq
            .is_some_and(|seq| seq >= target_root_seq)
    })
    .await
}

/// Computes which subagents must be deleted vs partially rewound when `root_chat_id` rewinds to a specific tool call
/// inside `target_root_seq`.
pub async fn plan_swarm_tool_rewind(
    pool: &SqlitePool,
    root_chat_id: &str,
    target_root_seq: i64,
    keep_target_message: bool,
    removed_tool_ids: &HashSet<String>,
) -> Result<SwarmRewindPlan, AppError> {
    let origin_cutoff_seq = if keep_target_message {
        target_root_seq.saturating_add(1)
    } else {
        target_root_seq
    };
    plan_swarm_rewind_inner(pool, root_chat_id, origin_cutoff_seq, |sub| {
        let Some(spawn_seq) = sub.spawned_on_root_seq else {
            return false;
        };
        if spawn_seq > target_root_seq {
            return true;
        }
        if spawn_seq == target_root_seq {
            if !keep_target_message {
                return true;
            }
            return sub
                .spawned_on_tool_call_id
                .as_deref()
                .is_some_and(|tid| removed_tool_ids.contains(tid));
        }
        false
    })
    .await
}

async fn plan_swarm_rewind_inner<F>(
    pool: &SqlitePool,
    root_chat_id: &str,
    origin_cutoff_seq: i64,
    should_delete: F,
) -> Result<SwarmRewindPlan, AppError>
where
    F: Fn(&ChatSummary) -> bool,
{
    let root_subtree_ids: HashSet<String> = list_subtree_chat_ids(pool, root_chat_id)
        .await?
        .into_iter()
        .collect();
    let subagents: Vec<ChatSummary> = list_swarm_subagents(pool, root_chat_id)
        .await?
        .into_iter()
        .filter(|s| root_subtree_ids.contains(&s.id))
        .collect();
    if subagents.is_empty() {
        return Ok(SwarmRewindPlan::default());
    }

    let mut deleted_set: HashSet<String> = subagents
        .iter()
        .filter(|s| should_delete(s))
        .map(|s| s.id.clone())
        .collect();

    // Propagate deletion transitively down parent_chat_id in case any descendant lacks spawned_on_root_seq.
    loop {
        let mut added = false;
        for sub in &subagents {
            if !deleted_set.contains(&sub.id)
                && sub
                    .parent_chat_id
                    .as_deref()
                    .is_some_and(|pid| deleted_set.contains(pid))
            {
                deleted_set.insert(sub.id.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }

    let mut deleted_subagent_ids = Vec::new();
    let mut partial_subagent_rewinds = Vec::new();
    let mut attachment_rel_paths_to_delete = Vec::new();

    for sub in &subagents {
        if deleted_set.contains(&sub.id) {
            deleted_subagent_ids.push(sub.id.clone());
            let rels: Vec<String> = sqlx::query_scalar(
                "SELECT storage_rel_path FROM message_attachments WHERE chat_id = ?",
            )
            .bind(&sub.id)
            .fetch_all(pool)
            .await?;
            attachment_rel_paths_to_delete.extend(rels);
        } else {
            let min_seq: Option<i64> = sqlx::query_scalar(
                "SELECT MIN(seq) FROM messages WHERE chat_id = ? AND origin_root_seq >= ?",
            )
            .bind(&sub.id)
            .bind(origin_cutoff_seq)
            .fetch_one(pool)
            .await?;

            if let Some(first_seq) = min_seq {
                partial_subagent_rewinds.push((sub.id.clone(), first_seq));
                let rels: Vec<String> = sqlx::query_scalar(
                    "SELECT storage_rel_path FROM message_attachments WHERE chat_id = ? AND message_seq >= ?",
                )
                .bind(&sub.id)
                .bind(first_seq)
                .fetch_all(pool)
                .await?;
                attachment_rel_paths_to_delete.extend(rels);
            }
        }
    }

    Ok(SwarmRewindPlan {
        deleted_subagent_ids,
        partial_subagent_rewinds,
        attachment_rel_paths_to_delete,
    })
}

/// Applies the computed subagent deletions, partial message/snapshot trims, and `agent_messages` cleanup inside one transaction.
pub async fn apply_swarm_rewind_records(
    pool: &SqlitePool,
    root_chat_id: &str,
    origin_cutoff_seq: i64,
    plan: &SwarmRewindPlan,
) -> Result<(), AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    sqlx::query("DELETE FROM agent_messages WHERE root_chat_id = ? AND origin_root_seq >= ?")
        .bind(root_chat_id)
        .bind(origin_cutoff_seq)
        .execute(&mut *tx)
        .await?;

    for (sub_id, min_seq) in &plan.partial_subagent_rewinds {
        sqlx::query("DELETE FROM message_attachments WHERE chat_id = ? AND message_seq >= ?")
            .bind(sub_id)
            .bind(*min_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM messages WHERE chat_id = ? AND seq >= ?")
            .bind(sub_id)
            .bind(*min_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_snapshots WHERE chat_id = ? AND seq >= ?")
            .bind(sub_id)
            .bind(*min_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM turn_file_backups WHERE chat_id = ? AND seq >= ?")
            .bind(sub_id)
            .bind(*min_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM tool_snapshots WHERE chat_id = ? AND turn_seq >= ?")
            .bind(sub_id)
            .bind(*min_seq)
            .execute(&mut *tx)
            .await?;

        sqlx::query("DELETE FROM tool_file_backups WHERE chat_id = ? AND turn_seq >= ?")
            .bind(sub_id)
            .bind(*min_seq)
            .execute(&mut *tx)
            .await?;
    }

    // Delete leaf-first or directly; ON DELETE CASCADE cleans remaining child rows cleanly.
    for sub_id in plan.deleted_subagent_ids.iter().rev() {
        sqlx::query("DELETE FROM chats WHERE id = ?")
            .bind(sub_id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;
    use crate::db::chats::{create_chat, insert_message_with_origin, list_chats, list_messages};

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

    #[tokio::test]
    async fn subagent_creation_disambiguates_names_and_hides_from_root_list() {
        let pool = setup_test_pool().await;
        let root = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::High, None)
            .await
            .expect("create root chat");

        let s1 = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("Reverser".to_string()),
                agent_role: "Inspect binaries".to_string(),
                provider_id: None,
                model: "gemini-3.5-flash-lite".to_string(),
                reasoning: ReasoningLevel::Low,
                project_id: None,
                read_only: true,
                can_spawn: false,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: Some(vec!["Read_File".to_string(), "Grep".to_string()]),
                denied_tools: Some(vec!["Powershell".to_string()]),
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("spawn s1");
        assert_eq!(s1.agent_name.as_deref(), Some("Reverser"));
        assert_eq!(s1.title, "@Reverser");
        assert!(s1.read_only);
        assert!(!s1.can_spawn);
        assert!(!s1.include_rules);
        assert_eq!(s1.denied_tools, Some(vec!["Powershell".to_string()]));
        let s1_reloaded = crate::db::chats::get_chat(&pool, &s1.id)
            .await
            .expect("reload s1");
        assert_eq!(
            s1_reloaded.denied_tools,
            Some(vec!["Powershell".to_string()])
        );

        let s2 = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: s1.id.clone(),
                requested_name: Some("@reverser".to_string()),
                agent_role: "Child helper".to_string(),
                provider_id: None,
                model: "gemini-3.5-flash-lite".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
                can_spawn: true,
                can_create_chat: false,
                include_rules: true,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("spawn s2");
        assert_eq!(s2.agent_name.as_deref(), Some("reverser-2"));
        assert!(s2.include_rules);

        let s_main_reserved = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("main".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
                can_spawn: true,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("spawn reserved");
        assert_eq!(s_main_reserved.agent_name.as_deref(), Some("sub-main"));

        // Root chat list only returns root chats.
        let roots = list_chats(&pool).await.expect("list roots");
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].id, root.id);

        // Swarm list returns all 3 subagents.
        let swarm = list_swarm_subagents(&pool, &root.id).await.expect("swarm");
        assert_eq!(swarm.len(), 3);

        // Subtree lookup on s1 returns [s1, s2]; on root returns [root, s1, s2, s_main_reserved].
        let s1_tree = list_subtree_chat_ids(&pool, &s1.id).await.expect("s1 tree");
        assert_eq!(s1_tree, vec![s1.id.clone(), s2.id.clone()]);

        let resolved_main = resolve_agent_in_swarm(&pool, &root.id, "@MAIN")
            .await
            .expect("resolve main");
        assert_eq!(resolved_main.id, root.id);

        let resolved_s2 = resolve_agent_in_swarm(&pool, &root.id, "reverser-2")
            .await
            .expect("resolve s2");
        assert_eq!(resolved_s2.id, s2.id);
    }

    #[tokio::test]
    async fn swarm_rewind_deletes_newer_subagents_and_trims_earlier_subagents() {
        let pool = setup_test_pool().await;
        let root = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("root");

        // Turn 1 on root
        let r_u1 = insert_message_with_origin(&pool, &root.id, "user", "", "Turn 1", None, None, None, None, false)
            .await
            .expect("r_u1");
        assert_eq!(r_u1.origin_root_seq, Some(1));

        let s_early = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("early".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
                can_spawn: true,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("s_early");

        insert_message_with_origin(&pool, &s_early.id, "user", "", "task 1", None, Some("agent:main"), Some(1), None, false)
            .await
            .unwrap();
        insert_message_with_origin(&pool, &s_early.id, "assistant", "", "done 1", None, None, None, None, false)
            .await
            .unwrap();

        insert_message_with_origin(&pool, &root.id, "assistant", "", "Reply 1", None, None, None, None, false)
            .await
            .unwrap();

        // Turn 3 on root
        let r_u2 = insert_message_with_origin(&pool, &root.id, "user", "", "Turn 2", None, None, None, None, false)
            .await
            .unwrap();
        assert_eq!(r_u2.seq, 3);
        assert_eq!(r_u2.origin_root_seq, Some(3));

        // Message s_early during turn 3, and spawn s_late during turn 3
        insert_message_with_origin(&pool, &s_early.id, "user", "", "task 2", None, Some("agent:main"), Some(3), None, false)
            .await
            .unwrap();
        insert_message_with_origin(&pool, &s_early.id, "assistant", "", "done 2", None, None, None, None, false)
            .await
            .unwrap();

        let s_late = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: s_early.id.clone(),
                requested_name: Some("late".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
                can_spawn: true,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(3),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("s_late");

        insert_agent_message(&pool, &root.id, &root.id, "main", &s_early.id, "early", "task 1", Some(1))
            .await
            .unwrap();
        insert_agent_message(&pool, &root.id, &root.id, "main", &s_early.id, "early", "task 2", Some(3))
            .await
            .unwrap();

        let plan = plan_swarm_rewind(&pool, &root.id, 3).await.expect("plan");
        assert_eq!(plan.deleted_subagent_ids, vec![s_late.id.clone()]);
        assert_eq!(plan.partial_subagent_rewinds, vec![(s_early.id.clone(), 3)]);

        apply_swarm_rewind_records(&pool, &root.id, 3, &plan)
            .await
            .expect("apply rewind");

        let remaining_subs = list_swarm_subagents(&pool, &root.id).await.unwrap();
        assert_eq!(remaining_subs.len(), 1);
        assert_eq!(remaining_subs[0].id, s_early.id);

        let early_msgs = list_messages(&pool, &s_early.id).await.unwrap();
        assert_eq!(early_msgs.len(), 2);
        assert_eq!(early_msgs[1].content, "done 1");

        let edges = list_agent_messages(&pool, &root.id).await.unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].content, "task 1");
    }

    #[tokio::test]
    async fn side_chats_snapshot_context_stay_isolated_from_rewind_and_resolve_by_short_id() {
        let pool = setup_test_pool().await;
        let root = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::High, None)
            .await
            .expect("root");
        let other_root = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Low, None)
            .await
            .expect("other_root");

        insert_message_with_origin(&pool, &root.id, "user", "", "Main turn 1", None, None, None, None, false)
            .await
            .unwrap();
        insert_message_with_origin(&pool, &root.id, "assistant", "", "Main reply 1", None, None, None, None, false)
            .await
            .unwrap();

        let btw1 = create_side_chat(&pool, &root.id, &CreateSideChatRequest::default())
            .await
            .expect("create btw1");
        assert!(btw1.is_side_chat);
        assert!(!btw1.is_root_chat());
        assert_eq!(btw1.agent_name.as_deref(), Some("btw-1"));
        assert_eq!(btw1.title, "");

        let snap = get_chat_snapshot_messages(&pool, &btw1.id).await.unwrap();
        assert_eq!(snap.len(), 2);
        assert_eq!(snap[0].content, "Main turn 1");

        insert_message_with_origin(&pool, &btw1.id, "user", "", "Side question", None, None, None, None, false)
            .await
            .unwrap();

        let btw_child = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: btw1.id.clone(),
                requested_name: Some("helper".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: true,
                can_spawn: false,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: None,
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: true,
                no_tools: false,
            },
        )
        .await
        .expect("btw_child");
        assert!(btw_child.auto_delete_on_finish);

        // Main chat list excludes side chats; swarm subagents excludes side chats; side_chats lists btw1.
        let roots = list_chats(&pool).await.unwrap();
        assert_eq!(roots.len(), 2);
        let side_list = list_side_chats(&pool, &root.id).await.unwrap();
        assert_eq!(side_list.len(), 1);
        assert_eq!(side_list[0].id, btw1.id);

        // Rewinding root to seq 1 must NOT touch btw1 or btw_child.
        let plan = plan_swarm_rewind(&pool, &root.id, 1).await.unwrap();
        assert!(plan.deleted_subagent_ids.is_empty());
        assert!(plan.partial_subagent_rewinds.is_empty());

        // Strict spawned descendant checks.
        assert!(!is_strict_spawned_descendant(&pool, &root.id, &btw1.id).await.unwrap());
        assert!(!is_strict_spawned_descendant(&pool, &root.id, &btw_child.id).await.unwrap());
        assert!(is_strict_spawned_descendant(&pool, &btw1.id, &btw_child.id).await.unwrap());

        // Global ID prefix resolution finds other_root by 8-char short ID.
        let resolved_other = resolve_agent_global(&pool, &root.id, other_root.short_id())
            .await
            .expect("resolve other root by short id");
        assert_eq!(resolved_other.id, other_root.id);
    }

    #[tokio::test]
    async fn concurrent_subagent_deletes_checkpoints_spawns_and_reads_never_time_out() {
        use std::sync::Arc;
        use tokio::sync::Barrier;

        use crate::db::chats::{delete_chat, get_chat, upsert_assistant_checkpoint};

        let root_dir = std::env::temp_dir().join(format!("h2k_pool_stress_{}", Uuid::new_v4()));
        let db_path = root_dir.join("pool_stress.db");
        let pool = crate::db::init_pool(&db_path)
            .await
            .expect("init file-backed wal pool");

        let root_chat = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create root chat");

        // Seed 17 subagents with messages and agent_messages edges to exercise ON DELETE CASCADE + indexes.
        let mut sub_ids_to_delete = Vec::with_capacity(17);
        for idx in 0..17 {
            let sub = create_subagent(
                &pool,
                CreateSubagentParams {
                    root_chat_id: root_chat.id.clone(),
                    parent_chat_id: root_chat.id.clone(),
                    requested_name: Some(format!("worker-{idx}")),
                    agent_role: "stress worker".to_string(),
                    provider_id: None,
                    model: "gpt-5".to_string(),
                    reasoning: ReasoningLevel::Off,
                    project_id: None,
                    read_only: false,
                    can_spawn: false,
                    can_create_chat: false,
                    include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                    allowed_tools: None,
                    denied_tools: None,
                    enabled_mcp_servers: Vec::new(),
                    spawned_on_root_seq: Some(1),
                    spawned_on_tool_call_id: None,
                    auto_delete_on_finish: false,
        no_tools: false,
                },
            )
            .await
            .expect("seed subagent to delete");

            insert_message_with_origin(
                &pool,
                &sub.id,
                "user",
                "",
                "task",
                None,
                Some("agent:main"),
                Some(1),
                None,
                false,
            )
            .await
            .expect("seed subagent message");

            insert_agent_message(
                &pool,
                &root_chat.id,
                &root_chat.id,
                "main",
                &sub.id,
                sub.agent_name.as_deref().unwrap_or("worker"),
                "ping",
                Some(1),
            )
            .await
            .expect("seed incoming agent_message");

            insert_agent_message(
                &pool,
                &root_chat.id,
                &sub.id,
                sub.agent_name.as_deref().unwrap_or("worker"),
                &root_chat.id,
                "main",
                "pong",
                Some(1),
            )
            .await
            .expect("seed outgoing agent_message");

            sub_ids_to_delete.push(sub.id);
        }

        // Seed 4 chats for concurrent upsert_assistant_checkpoint loops (including missing-ID fallback).
        let mut checkpoint_chat_ids = Vec::with_capacity(4);
        for _ in 0..4 {
            let c = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
                .await
                .expect("seed checkpoint chat");
            checkpoint_chat_ids.push(c.id);
        }

        // 17 delete_chat + 4 checkpoint writers + 4 create_subagent + 6 concurrent readers = 31 tasks.
        let total_tasks = sub_ids_to_delete.len() + checkpoint_chat_ids.len() + 4 + 6;
        let barrier = Arc::new(Barrier::new(total_tasks));
        let mut handles = Vec::with_capacity(total_tasks);

        for sub_id in sub_ids_to_delete {
            let pool_c = pool.clone();
            let barrier_c = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier_c.wait().await;
                delete_chat(&pool_c, &sub_id)
                    .await
                    .expect("concurrent delete_chat must succeed without pool timeout or SQLITE_BUSY");
            }));
        }

        for (writer_idx, chat_id) in checkpoint_chat_ids.into_iter().enumerate() {
            let pool_c = pool.clone();
            let barrier_c = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier_c.wait().await;
                // First call passes a non-existent ID to verify drop(_write_guard) avoids self-deadlock.
                let mut msg = upsert_assistant_checkpoint(
                    &pool_c,
                    &chat_id,
                    Some("missing-checkpoint-id"),
                    "think-0",
                    "content-0",
                    None,
                    &[],
                    None,
                    false,
                )
                .await
                .expect("fallback insert checkpoint must not deadlock or time out");

                for step in 1..=8 {
                    msg = upsert_assistant_checkpoint(
                        &pool_c,
                        &chat_id,
                        Some(&msg.id),
                        "think",
                        &format!("writer-{writer_idx}-step-{step}"),
                        None,
                        &[],
                        None,
                        step == 8,
                    )
                    .await
                    .expect("concurrent upsert_assistant_checkpoint must succeed");
                }
            }));
        }

        for spawner_idx in 0..4 {
            let pool_c = pool.clone();
            let root_id = root_chat.id.clone();
            let barrier_c = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier_c.wait().await;
                for iter in 0..4 {
                    let sub = create_subagent(
                        &pool_c,
                        CreateSubagentParams {
                            root_chat_id: root_id.clone(),
                            parent_chat_id: root_id.clone(),
                            requested_name: Some(format!("spawner-{spawner_idx}-{iter}")),
                            agent_role: "dynamic".to_string(),
                            provider_id: None,
                            model: "gpt-5".to_string(),
                            reasoning: ReasoningLevel::Off,
                            project_id: None,
                            read_only: true,
                            can_spawn: false,
                            can_create_chat: false,
                            include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                            allowed_tools: None,
                            denied_tools: None,
                            enabled_mcp_servers: Vec::new(),
                            spawned_on_root_seq: Some(1),
                            spawned_on_tool_call_id: None,
                            auto_delete_on_finish: false,
        no_tools: false,
                        },
                    )
                    .await
                    .expect("concurrent create_subagent must succeed");

                    insert_agent_message(
                        &pool_c,
                        &root_id,
                        &root_id,
                        "main",
                        &sub.id,
                        sub.agent_name.as_deref().unwrap_or("dynamic"),
                        "spawned",
                        Some(1),
                    )
                    .await
                    .expect("concurrent insert_agent_message must succeed");
                }
            }));
        }

        for _ in 0..6 {
            let pool_c = pool.clone();
            let root_id = root_chat.id.clone();
            let barrier_c = Arc::clone(&barrier);
            handles.push(tokio::spawn(async move {
                barrier_c.wait().await;
                for _ in 0..15 {
                    let chat = get_chat(&pool_c, &root_id)
                        .await
                        .expect("concurrent get_chat must succeed");
                    assert_eq!(chat.id, root_id);
                    let _msgs = list_messages(&pool_c, &root_id)
                        .await
                        .expect("concurrent list_messages must succeed");
                }
            }));
        }

        for handle in handles {
            handle.await.expect("concurrent db task panicked");
        }

        let remaining = list_swarm_subagents(&pool, &root_chat.id)
            .await
            .expect("list remaining subagents");
        assert_eq!(remaining.len(), 16);

        pool.close().await;
        let _ = std::fs::remove_dir_all(&root_dir);
    }

    #[tokio::test]
    async fn create_side_chat_uses_latest_compaction_instead_of_pre_compaction_history() {
        use crate::db::chats::{insert_compaction, upsert_assistant_checkpoint};
        use crate::models::TurnBlock;

        let pool = setup_test_pool().await;
        let root = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Medium, None)
            .await
            .expect("root");

        insert_message_with_origin(
            &pool,
            &root.id,
            "user",
            "",
            "Old bloat turn 1",
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();

        let blocks = vec![
            TurnBlock::Content {
                content: "Pre-compact output".to_string(),
            },
            TurnBlock::ToolCall {
                id: "call-compact".to_string(),
                name: "Compact".to_string(),
                summary: "Compact".to_string(),
                arguments: "{}".to_string(),
                extra_content: None,
                result: Some("Compacted".to_string()),
                is_error: false,
                duration_ms: Some(10),
                image: None,
                images: Vec::new(),
                truncated: None,
            },
            TurnBlock::Content {
                content: "Post-compact output".to_string(),
            },
        ];
        let m2 = upsert_assistant_checkpoint(
            &pool,
            &root.id,
            None,
            "",
            "Pre-compact output\n\nPost-compact output",
            Some(&blocks),
            &[],
            None,
            false,
        )
        .await
        .unwrap();

        insert_compaction(
            &pool,
            &root.id,
            m2.seq,
            Some(2),
            "",
            "## 1. Mission, Persona & Explicit User Rules\nKeep clean state.",
            80_000,
            6_000,
        )
        .await
        .unwrap();

        insert_message_with_origin(
            &pool,
            &root.id,
            "user",
            "",
            "Follow-up after compact",
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();

        let btw = create_side_chat(&pool, &root.id, &CreateSideChatRequest::default())
            .await
            .expect("create btw from compacted chat");

        let snap = get_chat_snapshot_messages(&pool, &btw.id).await.unwrap();
        assert_eq!(snap.len(), 4);
        assert_eq!(snap[0].role, "user");
        assert!(snap[0].content.contains("<context_compacted>"));
        assert!(snap[0].content.contains("Keep clean state."));
        assert_eq!(snap[1].role, "assistant");
        assert_eq!(snap[1].content, compaction::COMPACT_HANDOFF_ACK);
        assert_eq!(snap[2].role, "assistant");
        assert_eq!(snap[2].content, "Post-compact output");
        assert_eq!(snap[2].blocks.len(), 1);
        assert_eq!(snap[3].role, "user");
        assert_eq!(snap[3].content, "Follow-up after compact");
    }

    #[tokio::test]
    async fn list_all_side_chats_and_pin_side_chat_work_while_subagent_pin_fails() {
        use crate::db::chats::update_chat;
        use crate::models::UpdateChatRequest;

        let pool = setup_test_pool().await;
        let root_a = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Medium, None)
            .await
            .expect("root_a");
        let root_b = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::Medium, None)
            .await
            .expect("root_b");

        let side_1 = create_side_chat(&pool, &root_a.id, &CreateSideChatRequest::default())
            .await
            .expect("side_1");
        let side_2 = create_side_chat(&pool, &root_a.id, &CreateSideChatRequest::default())
            .await
            .expect("side_2");
        let side_b = create_side_chat(&pool, &root_b.id, &CreateSideChatRequest::default())
            .await
            .expect("side_b");

        let sub = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root_a.id.clone(),
                parent_chat_id: root_a.id.clone(),
                requested_name: Some("worker".to_string()),
                agent_role: "test".to_string(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Low,
                project_id: None,
                read_only: true,
                can_spawn: false,
                can_create_chat: false,
                allowed_tools: None,
                denied_tools: None,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                auto_delete_on_finish: false,
        no_tools: false,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: None,
                spawned_on_tool_call_id: None,
            },
        )
        .await
        .expect("subagent");

        sqlx::query("UPDATE chats SET updated_at = '2026-11-21T10:00:00Z' WHERE id = ?")
            .bind(&side_1.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE chats SET updated_at = '2026-11-21T12:00:00Z' WHERE id = ?")
            .bind(&side_2.id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE chats SET updated_at = '2026-11-21T11:00:00Z' WHERE id = ?")
            .bind(&side_b.id)
            .execute(&pool)
            .await
            .unwrap();

        // Pinning a /btw side chat succeeds and moves it ahead of more recent side chats.
        let pinned_side_1 = update_chat(
            &pool,
            &side_1.id,
            &UpdateChatRequest {
                pinned: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect("pin side_1");
        assert!(pinned_side_1.pinned_at.is_some());

        // Pinning a regular subagent is still rejected.
        let sub_pin_err = update_chat(
            &pool,
            &sub.id,
            &UpdateChatRequest {
                pinned: Some(true),
                ..Default::default()
            },
        )
        .await
        .expect_err("subagent pin must fail");
        assert!(matches!(sub_pin_err, AppError::BadRequest(_)));

        let all_sides = list_all_side_chats(&pool).await.expect("list_all_side_chats");
        let ids: Vec<&str> = all_sides.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec![side_1.id.as_str(), side_2.id.as_str(), side_b.id.as_str()]);

        // Unpinning restores pure updated_at DESC order.
        let unpinned = update_chat(
            &pool,
            &side_1.id,
            &UpdateChatRequest {
                pinned: Some(false),
                ..Default::default()
            },
        )
        .await
        .expect("unpin side_1");
        assert!(unpinned.pinned_at.is_none());

        let after_unpin = list_all_side_chats(&pool).await.expect("list after unpin");
        let ids_after: Vec<&str> = after_unpin.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids_after, vec![side_2.id.as_str(), side_b.id.as_str(), side_1.id.as_str()]);
    }

    #[tokio::test]
    async fn plan_and_apply_swarm_tool_rewind_deletes_only_spawned_by_removed_tool() {
        let pool = setup_test_pool().await;
        let root = create_chat(&pool, None, "gpt-5".to_string(), ReasoningLevel::High, None)
            .await
            .expect("create root");

        // Subagent 1 spawned by earlier tool call `tc_keep` on root turn 2.
        let sub_keep = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("keep-worker".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Low,
                project_id: None,
                read_only: false,
                can_spawn: true,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(2),
                spawned_on_tool_call_id: Some("tc_keep".to_string()),
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("create sub_keep");

        // Subagent 2 spawned by removed tool call `tc_drop` on the SAME root turn 2.
        let sub_drop = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("drop-worker".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Low,
                project_id: None,
                read_only: false,
                can_spawn: true,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(2),
                spawned_on_tool_call_id: Some("tc_drop".to_string()),
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("create sub_drop");

        // Child of sub_drop (must be deleted transitively).
        let sub_drop_child = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: sub_drop.id.clone(),
                requested_name: Some("drop-child".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Low,
                project_id: None,
                read_only: false,
                can_spawn: false,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: None,
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("create sub_drop_child");

        let removed_ids: HashSet<String> = ["tc_drop".to_string()].into_iter().collect();
        let plan = plan_swarm_tool_rewind(&pool, &root.id, 2, true, &removed_ids)
            .await
            .expect("plan_swarm_tool_rewind");

        assert!(plan.deleted_subagent_ids.contains(&sub_drop.id));
        assert!(plan.deleted_subagent_ids.contains(&sub_drop_child.id));
        assert!(!plan.deleted_subagent_ids.contains(&sub_keep.id));

        apply_swarm_rewind_records(&pool, &root.id, 3, &plan)
            .await
            .expect("apply_swarm_rewind_records");

        let remaining = list_swarm_subagents(&pool, &root.id)
            .await
            .expect("list remaining");
        let remaining_ids: Vec<&str> = remaining.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(remaining_ids, vec![sub_keep.id.as_str()]);
    }

    #[tokio::test]
    async fn subagent_and_side_chat_persist_and_inherit_rule_profile() {
        let pool = setup_test_pool().await;
        let root = crate::db::chats::create_chat_with_options(
            &pool,
            "Root",
            None,
            "gpt-5".to_string(),
            ReasoningLevel::High,
            None,
            Some("strict-cpp".to_string()),
            Some(RuleOverrides {
                add: vec!["cpp.md".to_string()],
                exclude: vec!["js.md".to_string()],
            }),
        )
        .await
        .expect("create root");

        let side = create_side_chat(&pool, &root.id, &CreateSideChatRequest::default())
            .await
            .expect("create side chat");
        assert_eq!(side.rule_profile.as_deref(), Some("strict-cpp"));
        assert_eq!(side.rule_overrides, root.rule_overrides);

        let side_loaded = crate::db::chats::get_chat(&pool, &side.id)
            .await
            .expect("load side chat");
        assert_eq!(side_loaded.rule_profile.as_deref(), Some("strict-cpp"));
        assert_eq!(side_loaded.rule_overrides, root.rule_overrides);

        let sub = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("worker".to_string()),
                agent_role: "Worker".to_string(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Low,
                project_id: None,
                read_only: false,
                can_spawn: false,
                can_create_chat: false,
                include_rules: true,
                rule_profile: Some("minimal".to_string()),
                rule_overrides: Some(RuleOverrides {
                    add: vec!["custom.md".to_string()],
                    exclude: Vec::new(),
                }),
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("create subagent");

        assert_eq!(sub.rule_profile.as_deref(), Some("minimal"));
        assert_eq!(
            sub.rule_overrides,
            Some(RuleOverrides {
                add: vec!["custom.md".to_string()],
                exclude: Vec::new(),
            })
        );

        let sub_loaded = crate::db::chats::get_chat(&pool, &sub.id)
            .await
            .expect("load subagent");
        assert_eq!(sub_loaded.rule_profile, sub.rule_profile);
        assert_eq!(sub_loaded.rule_overrides, sub.rule_overrides);
    }

    #[tokio::test]
    async fn create_side_chat_inherits_read_only_access_mode_and_allows_override() {
        let pool = setup_test_pool().await;
        let root = crate::db::chats::create_chat_with_access_mode(
            &pool,
            "Read-Only Root",
            None,
            "gpt-5".to_string(),
            ReasoningLevel::High,
            None,
            None,
            None,
            AccessMode::ReadOnly,
        )
        .await
        .expect("create read-only root");

        let inherited = create_side_chat(&pool, &root.id, &CreateSideChatRequest::default())
            .await
            .expect("create inherited side chat");
        assert_eq!(inherited.access_mode, AccessMode::ReadOnly);

        let inherited_loaded = crate::db::chats::get_chat(&pool, &inherited.id)
            .await
            .expect("reload inherited side chat");
        assert_eq!(inherited_loaded.access_mode, AccessMode::ReadOnly);

        let overridden = create_side_chat(
            &pool,
            &root.id,
            &CreateSideChatRequest {
                access_mode: Some(AccessMode::All),
                ..Default::default()
            },
        )
        .await
        .expect("create overridden side chat");
        assert_eq!(overridden.access_mode, AccessMode::All);

        let overridden_loaded = crate::db::chats::get_chat(&pool, &overridden.id)
            .await
            .expect("reload overridden side chat");
        assert_eq!(overridden_loaded.access_mode, AccessMode::All);

        let sub = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("worker".to_string()),
                agent_role: "Worker".to_string(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Low,
                project_id: None,
                read_only: false,
                can_spawn: false,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
        no_tools: false,
            },
        )
        .await
        .expect("create subagent");
        assert_eq!(sub.access_mode, AccessMode::All);
        assert_eq!(
            crate::db::chats::get_chat(&pool, &sub.id)
                .await
                .expect("reload subagent")
                .access_mode,
            AccessMode::All
        );
    }

    #[tokio::test]
    async fn create_subagent_persists_no_tools_flag() {
        let pool = setup_test_pool().await;
        let root = crate::db::chats::create_chat_with_access_mode(
            &pool,
            "Root",
            None,
            "gpt-5".to_string(),
            ReasoningLevel::Low,
            None,
            None,
            None,
            AccessMode::All,
        )
        .await
        .expect("create root");
        assert!(!root.no_tools);

        let sub = create_subagent(
            &pool,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("fast-analyzer".to_string()),
                agent_role: "Analyze attached inputs".to_string(),
                provider_id: None,
                model: "web/gemini-4-neon-medium".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: true,
                can_spawn: false,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: true,
                no_tools: true,
            },
        )
        .await
        .expect("create no_tools subagent");
        assert!(sub.no_tools);

        let reloaded = crate::db::chats::get_chat(&pool, &sub.id)
            .await
            .expect("reload no_tools subagent");
        assert!(reloaded.no_tools);
        assert!(reloaded.read_only);
        assert!(!reloaded.can_spawn);
        assert!(!reloaded.can_create_chat);
    }
}
