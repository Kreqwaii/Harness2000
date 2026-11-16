use std::collections::HashMap;

use chrono::Utc;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::attachments::{AttachmentStore, PreparedImage};
use crate::error::AppError;
use crate::models::{
    ChatSummary, MessageDto, MessageImageDto, MessageSegment, ReasoningLevel, RewindResponse,
    TurnBlock, TurnTimings, UpdateChatRequest,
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
    pub can_spawn: i64,
    pub include_rules: i64,
    pub allowed_tools_json: Option<String>,
    pub spawned_on_root_seq: Option<i64>,
    pub is_side_chat: i64,
    pub auto_delete_on_finish: i64,
    pub created_at: String,
    pub updated_at: String,
}

pub(crate) const CHAT_SELECT_COLUMNS: &str =
    "id, title, provider_id, model, reasoning, project_id, status, root_chat_id, parent_chat_id, agent_name, agent_role, read_only, can_spawn, include_rules, allowed_tools_json, spawned_on_root_seq, is_side_chat, auto_delete_on_finish, created_at, updated_at";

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

impl From<ChatRow> for ChatSummary {
    fn from(row: ChatRow) -> Self {
        let allowed_tools = row
            .allowed_tools_json
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok());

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
            can_spawn: row.can_spawn != 0,
            include_rules: row.include_rules != 0,
            allowed_tools,
            spawned_on_root_seq: row.spawned_on_root_seq,
            is_side_chat: row.is_side_chat != 0,
            auto_delete_on_finish: row.auto_delete_on_finish != 0,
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

/// Lists all main root chats ordered by most recent message activity first (excludes subagents and side chats).
pub async fn list_chats(pool: &SqlitePool) -> Result<Vec<ChatSummary>, AppError> {
    let query = format!(
        "SELECT {CHAT_SELECT_COLUMNS}
         FROM chats
         WHERE parent_chat_id IS NULL AND is_side_chat = 0
         ORDER BY updated_at DESC, created_at DESC"
    );
    let rows = sqlx::query_as::<_, ChatRow>(&query).fetch_all(pool).await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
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
pub async fn create_chat(
    pool: &SqlitePool,
    provider_id: Option<String>,
    model: String,
    reasoning: ReasoningLevel,
    project_id: Option<String>,
) -> Result<ChatSummary, AppError> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let provider_id = provider_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = model.trim().to_string();
    let project_id = project_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if let Some(ref pid) = project_id {
        ensure_project_exists(pool, pid).await?;
    }

    sqlx::query(
        "INSERT INTO chats (id, title, provider_id, model, reasoning, project_id, status, created_at, updated_at)
         VALUES (?, '', ?, ?, ?, ?, 'idle', ?, ?)",
    )
    .bind(&id)
    .bind(&provider_id)
    .bind(&model)
    .bind(reasoning.as_str())
    .bind(&project_id)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await?;

    Ok(ChatSummary {
        id,
        title: String::new(),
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
        can_spawn: true,
        include_rules: true,
        allowed_tools: None,
        spawned_on_root_seq: None,
        is_side_chat: false,
        auto_delete_on_finish: false,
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

    sqlx::query(
        "UPDATE chats SET title = ?, provider_id = ?, model = ?, reasoning = ?, project_id = ? WHERE id = ?",
    )
    .bind(&chat.title)
    .bind(&chat.provider_id)
    .bind(&chat.model)
    .bind(chat.reasoning.as_str())
    .bind(&chat.project_id)
    .bind(id)
    .execute(pool)
    .await?;

    Ok(chat)
}

/// Sets a chat's generation status (`'idle'` or `'generating'`).
pub async fn set_chat_status(pool: &SqlitePool, id: &str, status: &str) -> Result<(), AppError> {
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

    let result = sqlx::query("UPDATE chats SET title = ? WHERE id = ? AND TRIM(title) = ''")
        .bind(trimmed)
        .bind(id)
        .execute(pool)
        .await?;

    Ok(result.rows_affected() > 0)
}

/// Deletes a chat and its cascaded messages by ID.
pub async fn delete_chat(pool: &SqlitePool, id: &str) -> Result<(), AppError> {
    let result = sqlx::query("DELETE FROM chats WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Chat '{id}' not found")));
    }

    Ok(())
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

    rows.into_iter()
        .map(|row| {
            let images = images_map.remove(&row.id).unwrap_or_default();
            row_to_message_dto(row, images)
        })
        .collect()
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
        created_at: meta.created_at,
    })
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

    // Write first so SQLite acquires the WAL write lock via busy_timeout before pinning a snapshot.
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

    tx.commit().await?;

    let messages = remaining_rows
        .into_iter()
        .map(|row| {
            let images = images_map.remove(&row.id).unwrap_or_default();
            row_to_message_dto(row, images)
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(RewindResponse {
        restored_text: target.content,
        restored_segments,
        restored_images: Vec::new(),
        messages,
    })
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
}
