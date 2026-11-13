use chrono::Utc;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::AppError;
use crate::models::{
    ChatSummary, MessageDto, ReasoningLevel, RewindResponse, TurnTimings, UpdateChatRequest,
};

#[derive(sqlx::FromRow)]
struct ChatRow {
    id: String,
    title: String,
    provider_id: Option<String>,
    model: String,
    reasoning: String,
    status: String,
    created_at: String,
    updated_at: String,
}

#[derive(sqlx::FromRow)]
struct MessageRow {
    id: String,
    chat_id: String,
    seq: i64,
    role: String,
    thinking: String,
    content: String,
    timings_json: Option<String>,
    stopped: i64,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct RewindTargetRow {
    role: String,
    content: String,
}

impl From<ChatRow> for ChatSummary {
    fn from(row: ChatRow) -> Self {
        Self {
            id: row.id,
            title: row.title,
            provider_id: row.provider_id,
            model: row.model,
            reasoning: ReasoningLevel::from_db(&row.reasoning),
            status: row.status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

fn row_to_message_dto(row: MessageRow) -> Result<MessageDto, AppError> {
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
        timings,
        stopped: row.stopped != 0,
        created_at: row.created_at,
    })
}

/// Lists all chats ordered by most recent message activity first.
pub async fn list_chats(pool: &SqlitePool) -> Result<Vec<ChatSummary>, AppError> {
    let rows = sqlx::query_as::<_, ChatRow>(
        "SELECT id, title, provider_id, model, reasoning, status, created_at, updated_at
         FROM chats
         ORDER BY updated_at DESC, created_at DESC",
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(ChatSummary::from).collect())
}

/// Fetches a single chat summary by ID.
pub async fn get_chat(pool: &SqlitePool, id: &str) -> Result<ChatSummary, AppError> {
    let row = sqlx::query_as::<_, ChatRow>(
        "SELECT id, title, provider_id, model, reasoning, status, created_at, updated_at
         FROM chats
         WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Chat '{id}' not found")))?;

    Ok(ChatSummary::from(row))
}

/// Creates a new idle chat with the specified provider, model, and reasoning level.
pub async fn create_chat(
    pool: &SqlitePool,
    provider_id: Option<String>,
    model: String,
    reasoning: ReasoningLevel,
) -> Result<ChatSummary, AppError> {
    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let provider_id = provider_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let model = model.trim().to_string();

    sqlx::query(
        "INSERT INTO chats (id, title, provider_id, model, reasoning, status, created_at, updated_at)
         VALUES (?, '', ?, ?, ?, 'idle', ?, ?)",
    )
    .bind(&id)
    .bind(&provider_id)
    .bind(&model)
    .bind(reasoning.as_str())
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
        status: "idle".to_string(),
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

    sqlx::query(
        "UPDATE chats SET title = ?, provider_id = ?, model = ?, reasoning = ? WHERE id = ?",
    )
    .bind(&chat.title)
    .bind(&chat.provider_id)
    .bind(&chat.model)
    .bind(chat.reasoning.as_str())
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
        "SELECT id, chat_id, seq, role, thinking, content, timings_json, stopped, created_at
         FROM messages
         WHERE chat_id = ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    rows.into_iter().map(row_to_message_dto).collect()
}

/// Appends a message to a chat inside a transaction and updates `chats.updated_at`.
pub async fn insert_message(
    pool: &SqlitePool,
    chat_id: &str,
    role: &str,
    thinking: &str,
    content: &str,
    timings: Option<&TurnTimings>,
    stopped: bool,
) -> Result<MessageDto, AppError> {
    let timings_json =
        match timings {
            Some(value) => Some(serde_json::to_string(value).map_err(|e| {
                AppError::Internal(format!("Failed to serialize turn timings: {e}"))
            })?),
            None => None,
        };

    let mut tx = pool.begin().await?;

    let chat_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM chats WHERE id = ?")
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?;

    if chat_exists.is_none() {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let seq: i64 =
        sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) + 1 FROM messages WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_one(&mut *tx)
            .await?;

    let id = Uuid::new_v4().to_string();
    let created_at = Utc::now().to_rfc3339();
    let stopped_int: i64 = if stopped { 1 } else { 0 };

    sqlx::query(
        "INSERT INTO messages (id, chat_id, seq, role, thinking, content, timings_json, stopped, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(chat_id)
    .bind(seq)
    .bind(role)
    .bind(thinking)
    .bind(content)
    .bind(&timings_json)
    .bind(stopped_int)
    .bind(&created_at)
    .execute(&mut *tx)
    .await?;

    sqlx::query("UPDATE chats SET updated_at = ? WHERE id = ?")
        .bind(&created_at)
        .bind(chat_id)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;

    Ok(MessageDto {
        id,
        chat_id: chat_id.to_string(),
        seq,
        role: role.to_string(),
        thinking: thinking.to_string(),
        content: content.to_string(),
        timings: timings.cloned(),
        stopped,
        created_at,
    })
}

/// Deletes the target user message and all subsequent messages, returning remaining history and restored text.
pub async fn rewind_messages(
    pool: &SqlitePool,
    chat_id: &str,
    message_seq: i64,
) -> Result<RewindResponse, AppError> {
    let mut tx = pool.begin().await?;

    let chat_exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM chats WHERE id = ?")
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?;

    if chat_exists.is_none() {
        return Err(AppError::NotFound(format!("Chat '{chat_id}' not found")));
    }

    let target = sqlx::query_as::<_, RewindTargetRow>(
        "SELECT role, content FROM messages WHERE chat_id = ? AND seq = ?",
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

    sqlx::query("DELETE FROM messages WHERE chat_id = ? AND seq >= ?")
        .bind(chat_id)
        .bind(message_seq)
        .execute(&mut *tx)
        .await?;

    let remaining_rows = sqlx::query_as::<_, MessageRow>(
        "SELECT id, chat_id, seq, role, thinking, content, timings_json, stopped, created_at
         FROM messages
         WHERE chat_id = ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .fetch_all(&mut *tx)
    .await?;

    if remaining_rows.is_empty() {
        sqlx::query("UPDATE chats SET title = '' WHERE id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;
    }

    tx.commit().await?;

    let messages = remaining_rows
        .into_iter()
        .map(row_to_message_dto)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(RewindResponse {
        restored_text: target.content,
        messages,
    })
}
