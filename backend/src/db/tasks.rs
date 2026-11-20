use chrono::Utc;
use sqlx::{FromRow, SqlitePool};
use uuid::Uuid;

use crate::{error::AppError, models::ChatTaskDto};

const MAX_TASK_CONTENT_CHARS: usize = 4_000;

#[derive(Debug, FromRow)]
struct ChatTaskRow {
    id: String,
    chat_id: String,
    content: String,
    completed: i64,
    position: i64,
    created_at: String,
    updated_at: String,
}

impl From<ChatTaskRow> for ChatTaskDto {
    fn from(row: ChatTaskRow) -> Self {
        Self {
            id: row.id,
            chat_id: row.chat_id,
            content: row.content,
            completed: row.completed != 0,
            position: row.position,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

fn sanitize_task_content(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest(
            "Task content cannot be empty".to_string(),
        ));
    }
    if trimmed.chars().count() > MAX_TASK_CONTENT_CHARS {
        return Err(AppError::BadRequest(format!(
            "Task content exceeds maximum length of {MAX_TASK_CONTENT_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

async fn ensure_chat_exists(pool: &SqlitePool, chat_id: &str) -> Result<(), AppError> {
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM chats WHERE id = ?")
        .bind(chat_id)
        .fetch_optional(pool)
        .await?;
    if exists.is_none() {
        return Err(AppError::NotFound(format!("Chat not found: {chat_id}")));
    }
    Ok(())
}

/// Resolves a full task UUID or unambiguous prefix within `chat_id` to its canonical `id`.
pub async fn resolve_task_id(
    pool: &SqlitePool,
    chat_id: &str,
    raw_id_or_prefix: &str,
) -> Result<String, AppError> {
    let token = raw_id_or_prefix
        .trim()
        .trim_matches(|c| c == '[' || c == ']' || c == '`');
    if token.is_empty() {
        return Err(AppError::BadRequest("Task ID cannot be empty".to_string()));
    }

    let exact: Option<String> =
        sqlx::query_scalar("SELECT id FROM chat_tasks WHERE chat_id = ? AND id = ?")
            .bind(chat_id)
            .bind(token)
            .fetch_optional(pool)
            .await?;
    if let Some(id) = exact {
        return Ok(id);
    }

    let all_ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM chat_tasks WHERE chat_id = ? ORDER BY position ASC, created_at ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    let lower = token.to_ascii_lowercase();
    let matches: Vec<String> = all_ids
        .into_iter()
        .filter(|id| id.to_ascii_lowercase().starts_with(&lower))
        .collect();

    match matches.len() {
        0 => Err(AppError::NotFound(format!("Task not found: {token}"))),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => Err(AppError::BadRequest(format!(
            "Task ID prefix '{token}' is ambiguous; provide more characters"
        ))),
    }
}

/// Lists all tasks for `chat_id` ordered by position and creation timestamp.
pub async fn list_chat_tasks(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Vec<ChatTaskDto>, AppError> {
    let rows: Vec<ChatTaskRow> = sqlx::query_as(
        "SELECT id, chat_id, content, completed, position, created_at, updated_at
         FROM chat_tasks
         WHERE chat_id = ?
         ORDER BY position ASC, created_at ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(ChatTaskDto::from).collect())
}

/// Lists only incomplete (`completed = 0`) tasks for `chat_id` in order.
pub async fn list_incomplete_chat_tasks(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Vec<ChatTaskDto>, AppError> {
    let rows: Vec<ChatTaskRow> = sqlx::query_as(
        "SELECT id, chat_id, content, completed, position, created_at, updated_at
         FROM chat_tasks
         WHERE chat_id = ? AND completed = 0
         ORDER BY position ASC, created_at ASC",
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(ChatTaskDto::from).collect())
}

/// Appends a single task to `chat_id`.
pub async fn create_chat_task(
    pool: &SqlitePool,
    chat_id: &str,
    content: &str,
) -> Result<ChatTaskDto, AppError> {
    let created = create_chat_tasks_batch(pool, chat_id, &[content.to_string()]).await?;
    created
        .into_iter()
        .next()
        .ok_or_else(|| AppError::Internal("Failed to create task".to_string()))
}

/// Appends one or more tasks atomically to `chat_id` in order.
pub async fn create_chat_tasks_batch(
    pool: &SqlitePool,
    chat_id: &str,
    items: &[String],
) -> Result<Vec<ChatTaskDto>, AppError> {
    if items.is_empty() {
        return Err(AppError::BadRequest(
            "At least one task item is required".to_string(),
        ));
    }

    let mut sanitized = Vec::with_capacity(items.len());
    for raw in items {
        sanitized.push(sanitize_task_content(raw)?);
    }

    ensure_chat_exists(pool, chat_id).await?;
    let _write_guard = super::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let max_pos: Option<i64> =
        sqlx::query_scalar("SELECT MAX(position) FROM chat_tasks WHERE chat_id = ?")
            .bind(chat_id)
            .fetch_one(&mut *tx)
            .await?;
    let base_pos = max_pos.map_or(0, |p| p + 1);
    let now = Utc::now().to_rfc3339();

    let mut created = Vec::with_capacity(sanitized.len());
    for (idx, content) in sanitized.into_iter().enumerate() {
        let id = Uuid::new_v4().to_string();
        let pos = base_pos + idx as i64;

        sqlx::query(
            "INSERT INTO chat_tasks (id, chat_id, content, completed, position, created_at, updated_at)
             VALUES (?, ?, ?, 0, ?, ?, ?)",
        )
        .bind(&id)
        .bind(chat_id)
        .bind(&content)
        .bind(pos)
        .bind(&now)
        .bind(&now)
        .execute(&mut *tx)
        .await?;

        created.push(ChatTaskDto {
            id,
            chat_id: chat_id.to_string(),
            content,
            completed: false,
            position: pos,
            created_at: now.clone(),
            updated_at: now.clone(),
        });
    }

    tx.commit().await?;
    Ok(created)
}

/// Updates `content` and/or `completed` on an existing task (accepts full ID or unambiguous prefix).
pub async fn update_chat_task(
    pool: &SqlitePool,
    chat_id: &str,
    task_id_or_prefix: &str,
    content: Option<&str>,
    completed: Option<bool>,
) -> Result<ChatTaskDto, AppError> {
    if content.is_none() && completed.is_none() {
        return Err(AppError::BadRequest(
            "Task update requires 'content' and/or 'completed'".to_string(),
        ));
    }
    let next_content = match content {
        Some(raw) => Some(sanitize_task_content(raw)?),
        None => None,
    };

    let resolved_id = resolve_task_id(pool, chat_id, task_id_or_prefix).await?;
    let _write_guard = super::acquire_write_guard().await;

    let current: Option<ChatTaskRow> = sqlx::query_as(
        "SELECT id, chat_id, content, completed, position, created_at, updated_at
         FROM chat_tasks
         WHERE chat_id = ? AND id = ?",
    )
    .bind(chat_id)
    .bind(&resolved_id)
    .fetch_optional(pool)
    .await?;

    let row = current.ok_or_else(|| AppError::NotFound(format!("Task not found: {resolved_id}")))?;
    let final_content = next_content.unwrap_or(row.content);
    let final_completed = completed.map(i64::from).unwrap_or(row.completed);
    let now = Utc::now().to_rfc3339();

    sqlx::query(
        "UPDATE chat_tasks
         SET content = ?, completed = ?, updated_at = ?
         WHERE chat_id = ? AND id = ?",
    )
    .bind(&final_content)
    .bind(final_completed)
    .bind(&now)
    .bind(chat_id)
    .bind(&resolved_id)
    .execute(pool)
    .await?;

    Ok(ChatTaskDto {
        id: resolved_id,
        chat_id: chat_id.to_string(),
        content: final_content,
        completed: final_completed != 0,
        position: row.position,
        created_at: row.created_at,
        updated_at: now,
    })
}

/// Sets `completed` for one or more task IDs/prefixes on `chat_id`.
pub async fn set_chat_tasks_completed(
    pool: &SqlitePool,
    chat_id: &str,
    ids_or_prefixes: &[String],
    completed: bool,
) -> Result<usize, AppError> {
    if ids_or_prefixes.is_empty() {
        return Err(AppError::BadRequest(
            "Provide 'task_id' or 'task_ids' to update".to_string(),
        ));
    }

    let mut resolved = Vec::with_capacity(ids_or_prefixes.len());
    for token in ids_or_prefixes {
        let id = resolve_task_id(pool, chat_id, token).await?;
        if !resolved.contains(&id) {
            resolved.push(id);
        }
    }

    let _write_guard = super::acquire_write_guard().await;
    let mut tx = pool.begin().await?;
    let now = Utc::now().to_rfc3339();
    let flag = i64::from(completed);
    let mut updated_count = 0usize;

    for id in &resolved {
        let res = sqlx::query(
            "UPDATE chat_tasks SET completed = ?, updated_at = ? WHERE chat_id = ? AND id = ?",
        )
        .bind(flag)
        .bind(&now)
        .bind(chat_id)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        updated_count += res.rows_affected() as usize;
    }

    tx.commit().await?;
    Ok(updated_count)
}

/// Marks all tasks in `chat_id` as completed (`true`) or incomplete (`false`).
pub async fn set_all_chat_tasks_completed(
    pool: &SqlitePool,
    chat_id: &str,
    completed: bool,
) -> Result<u64, AppError> {
    let _write_guard = super::acquire_write_guard().await;
    let now = Utc::now().to_rfc3339();
    let res = sqlx::query("UPDATE chat_tasks SET completed = ?, updated_at = ? WHERE chat_id = ?")
        .bind(i64::from(completed))
        .bind(&now)
        .bind(chat_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

/// Deletes one or more tasks by ID or unambiguous prefix from `chat_id`.
pub async fn delete_chat_tasks(
    pool: &SqlitePool,
    chat_id: &str,
    ids_or_prefixes: &[String],
) -> Result<usize, AppError> {
    if ids_or_prefixes.is_empty() {
        return Err(AppError::BadRequest(
            "Provide 'task_id' or 'task_ids' to delete".to_string(),
        ));
    }

    let mut resolved = Vec::with_capacity(ids_or_prefixes.len());
    for token in ids_or_prefixes {
        let id = resolve_task_id(pool, chat_id, token).await?;
        if !resolved.contains(&id) {
            resolved.push(id);
        }
    }

    let _write_guard = super::acquire_write_guard().await;
    let mut tx = pool.begin().await?;
    let mut deleted = 0usize;

    for id in &resolved {
        let res = sqlx::query("DELETE FROM chat_tasks WHERE chat_id = ? AND id = ?")
            .bind(chat_id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        deleted += res.rows_affected() as usize;
    }

    tx.commit().await?;
    Ok(deleted)
}

/// Deletes all completed (`completed = 1`) tasks in `chat_id`.
pub async fn clear_completed_chat_tasks(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<u64, AppError> {
    let _write_guard = super::acquire_write_guard().await;
    let res = sqlx::query("DELETE FROM chat_tasks WHERE chat_id = ? AND completed = 1")
        .bind(chat_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{chats::create_chat, init_pool},
        models::ReasoningLevel,
    };

    #[tokio::test]
    async fn task_crud_prefix_resolution_and_cascade_delete() {
        let temp_dir = std::env::temp_dir().join(format!("harness_tasks_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("tasks_test.db");
        let pool = init_pool(&db_path).await.unwrap();

        let chat = create_chat(
            &pool,
            None,
            "test-model".to_string(),
            ReasoningLevel::Off,
            None,
        )
        .await
        .unwrap();

        let batch = create_chat_tasks_batch(
            &pool,
            &chat.id,
            &["First step".to_string(), "Second step".to_string()],
        )
        .await
        .unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(batch[0].position, 0);
        assert_eq!(batch[1].position, 1);
        assert!(!batch[0].completed);

        let prefix = &batch[0].id[..8];
        let updated = update_chat_task(&pool, &chat.id, prefix, Some("First step edited"), Some(true))
            .await
            .unwrap();
        assert_eq!(updated.content, "First step edited");
        assert!(updated.completed);

        let incomplete = list_incomplete_chat_tasks(&pool, &chat.id).await.unwrap();
        assert_eq!(incomplete.len(), 1);
        assert_eq!(incomplete[0].id, batch[1].id);

        let cleared = clear_completed_chat_tasks(&pool, &chat.id).await.unwrap();
        assert_eq!(cleared, 1);

        let remaining = list_chat_tasks(&pool, &chat.id).await.unwrap();
        assert_eq!(remaining.len(), 1);

        crate::db::chats::delete_chat(&pool, &chat.id).await.unwrap();
        let after_delete = list_chat_tasks(&pool, &chat.id).await.unwrap();
        assert!(after_delete.is_empty());

        pool.close().await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
