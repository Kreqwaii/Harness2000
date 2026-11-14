use chrono::Utc;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::AppError;
use crate::models::{
    ChatSummary, MessageDto, ReasoningLevel, RewindResponse, TurnBlock, TurnTimings,
    UpdateChatRequest,
};

#[derive(sqlx::FromRow)]
struct ChatRow {
    id: String,
    title: String,
    provider_id: Option<String>,
    model: String,
    reasoning: String,
    project_id: Option<String>,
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
    blocks_json: Option<String>,
    wakeup_source: Option<String>,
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
            project_id: row.project_id,
            status: row.status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

fn row_to_message_dto(row: MessageRow) -> Result<MessageDto, AppError> {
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
        blocks,
        wakeup_source: row.wakeup_source,
        timings,
        stopped: row.stopped != 0,
        created_at: row.created_at,
    })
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

/// Lists all chats ordered by most recent message activity first.
pub async fn list_chats(pool: &SqlitePool) -> Result<Vec<ChatSummary>, AppError> {
    let rows = sqlx::query_as::<_, ChatRow>(
        "SELECT id, title, provider_id, model, reasoning, project_id, status, created_at, updated_at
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
        "SELECT id, title, provider_id, model, reasoning, project_id, status, created_at, updated_at
         FROM chats
         WHERE id = ?",
    )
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
        "SELECT id, chat_id, seq, role, thinking, content, blocks_json, wakeup_source, timings_json, stopped, created_at
         FROM messages
         WHERE chat_id = ?
         ORDER BY seq ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    rows.into_iter().map(row_to_message_dto).collect()
}

/// Appends a message with optional structured turn blocks and wakeup metadata inside a transaction.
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

    sqlx::query(
        "INSERT INTO messages (id, chat_id, seq, role, thinking, content, blocks_json, wakeup_source, timings_json, stopped, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(chat_id)
    .bind(seq)
    .bind(role)
    .bind(thinking)
    .bind(content)
    .bind(&blocks_json)
    .bind(&wakeup_source)
    .bind(&timings_json)
    .bind(stopped_int)
    .bind(&created_at)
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
        blocks: blocks.map(|b| b.to_vec()).unwrap_or_default(),
        wakeup_source,
        timings: timings.cloned(),
        stopped,
        created_at,
    })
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
        "SELECT role, content FROM messages WHERE chat_id = ? AND seq = ?",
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
        "SELECT id, chat_id, seq, role, thinking, content, blocks_json, wakeup_source, timings_json, stopped, created_at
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
}
