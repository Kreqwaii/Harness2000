use chrono::Utc;
use sqlx::{FromRow, Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use crate::{
    error::AppError,
    models::{ChatTaskDto, ChatTaskStateDto},
};

const MAX_TASK_CONTENT_CHARS: usize = 4_000;
const MAX_TASK_NOTE_CHARS: usize = 500;

pub const PHASE_READY: &str = "ready";
pub const PHASE_WORKING: &str = "working";
pub const PHASE_VERIFYING: &str = "verifying";
pub const PHASE_REOPENED: &str = "reopened";
pub const PHASE_WAITING: &str = "waiting";
pub const PHASE_RETRYING: &str = "retrying";
pub const PHASE_STOPPED: &str = "stopped";
pub const PHASE_PAUSED: &str = "paused";
pub const PHASE_VERIFIED: &str = "verified";

pub const VERIFY_PENDING: &str = "pending";
pub const VERIFY_RUNNING: &str = "running";
pub const VERIFY_REOPENED: &str = "reopened";
pub const VERIFY_PASSED: &str = "passed";
pub const VERIFY_BLOCKED: &str = "blocked";

#[derive(Debug, FromRow)]
struct ChatTaskRow {
    id: String,
    chat_id: String,
    content: String,
    completed: i64,
    reopened: i64,
    reopen_note: Option<String>,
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
            reopened: row.reopened != 0,
            reopen_note: row.reopen_note,
            position: row.position,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

#[derive(Debug, FromRow)]
struct ChatTaskStateRow {
    chat_id: String,
    phase: String,
    detail: Option<String>,
    verify_status: String,
    verify_pass_count: i64,
    verify_note: Option<String>,
    waiting_reason: Option<String>,
    retry_attempt: i64,
    retry_at: Option<String>,
    retry_error: Option<String>,
    no_progress_wakeups: i64,
    updated_at: String,
}

impl From<ChatTaskStateRow> for ChatTaskStateDto {
    fn from(row: ChatTaskStateRow) -> Self {
        Self {
            chat_id: row.chat_id,
            phase: row.phase,
            detail: row.detail,
            verify_status: row.verify_status,
            verify_pass_count: row.verify_pass_count,
            verify_note: row.verify_note,
            waiting_reason: row.waiting_reason,
            waiting_until: None,
            retry_attempt: row.retry_attempt,
            retry_at: row.retry_at,
            retry_error: row.retry_error,
            no_progress_wakeups: row.no_progress_wakeups,
            updated_at: row.updated_at,
        }
    }
}

#[derive(Debug, FromRow)]
struct ChatTaskSnapshotRow {
    tasks_json: String,
    state_json: Option<String>,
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

pub fn sanitize_optional_note(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let single_line = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if single_line.is_empty() {
        return None;
    }
    let mut chars = single_line.chars();
    let truncated: String = chars.by_ref().take(MAX_TASK_NOTE_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{truncated}..."))
    } else {
        Some(truncated)
    }
}

pub fn default_chat_task_state(chat_id: &str) -> ChatTaskStateDto {
    ChatTaskStateDto {
        chat_id: chat_id.to_string(),
        phase: PHASE_READY.to_string(),
        detail: None,
        verify_status: VERIFY_PENDING.to_string(),
        verify_pass_count: 0,
        verify_note: None,
        waiting_reason: None,
        waiting_until: None,
        retry_attempt: 0,
        retry_at: None,
        retry_error: None,
        no_progress_wakeups: 0,
        updated_at: Utc::now().to_rfc3339(),
    }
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
        "SELECT id, chat_id, content, completed, reopened, reopen_note, position, created_at, updated_at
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
#[cfg(test)]
pub async fn list_incomplete_chat_tasks(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Vec<ChatTaskDto>, AppError> {
    let rows: Vec<ChatTaskRow> = sqlx::query_as(
        "SELECT id, chat_id, content, completed, reopened, reopen_note, position, created_at, updated_at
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
            "INSERT INTO chat_tasks (id, chat_id, content, completed, reopened, reopen_note, position, created_at, updated_at)
             VALUES (?, ?, ?, 0, 0, NULL, ?, ?, ?)",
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
            reopened: false,
            reopen_note: None,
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
        "SELECT id, chat_id, content, completed, reopened, reopen_note, position, created_at, updated_at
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
    let (final_reopened, final_reopen_note) = match completed {
        Some(true) | Some(false) => (0i64, None),
        None => (row.reopened, row.reopen_note),
    };
    let now = Utc::now().to_rfc3339();

    sqlx::query(
        "UPDATE chat_tasks
         SET content = ?, completed = ?, reopened = ?, reopen_note = ?, updated_at = ?
         WHERE chat_id = ? AND id = ?",
    )
    .bind(&final_content)
    .bind(final_completed)
    .bind(final_reopened)
    .bind(&final_reopen_note)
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
        reopened: final_reopened != 0,
        reopen_note: final_reopen_note,
        position: row.position,
        created_at: row.created_at,
        updated_at: now,
    })
}

/// Sets `completed` for one or more task IDs/prefixes on `chat_id`.
/// Completing a task clears any `reopened` flag and `reopen_note`.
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
        let res = if completed {
            sqlx::query(
                "UPDATE chat_tasks
                 SET completed = 1, reopened = 0, reopen_note = NULL, updated_at = ?
                 WHERE chat_id = ? AND id = ?",
            )
            .bind(&now)
            .bind(chat_id)
            .bind(id)
            .execute(&mut *tx)
            .await?
        } else {
            sqlx::query(
                "UPDATE chat_tasks SET completed = ?, updated_at = ? WHERE chat_id = ? AND id = ?",
            )
            .bind(flag)
            .bind(&now)
            .bind(chat_id)
            .bind(id)
            .execute(&mut *tx)
            .await?
        };
        updated_count += res.rows_affected() as usize;
    }

    tx.commit().await?;
    Ok(updated_count)
}

/// Reopens ONLY the specified task IDs/prefixes with `reopened = 1` and optional `reopen_note`.
/// Never cascades to subsequent tasks.
pub async fn reopen_chat_tasks(
    pool: &SqlitePool,
    chat_id: &str,
    ids_or_prefixes: &[String],
    note: Option<&str>,
) -> Result<usize, AppError> {
    if ids_or_prefixes.is_empty() {
        return Err(AppError::BadRequest(
            "Provide 'task_id' or 'task_ids' to reopen".to_string(),
        ));
    }

    let mut resolved = Vec::with_capacity(ids_or_prefixes.len());
    for token in ids_or_prefixes {
        let id = resolve_task_id(pool, chat_id, token).await?;
        if !resolved.contains(&id) {
            resolved.push(id);
        }
    }

    let clean_note = sanitize_optional_note(note);
    let _write_guard = super::acquire_write_guard().await;
    let mut tx = pool.begin().await?;
    let now = Utc::now().to_rfc3339();
    let mut updated_count = 0usize;

    for id in &resolved {
        let res = sqlx::query(
            "UPDATE chat_tasks
             SET completed = 0, reopened = 1, reopen_note = ?, updated_at = ?
             WHERE chat_id = ? AND id = ?",
        )
        .bind(&clean_note)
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
    let res = if completed {
        sqlx::query(
            "UPDATE chat_tasks
             SET completed = 1, reopened = 0, reopen_note = NULL, updated_at = ?
             WHERE chat_id = ?",
        )
        .bind(&now)
        .bind(chat_id)
        .execute(pool)
        .await?
    } else {
        sqlx::query("UPDATE chat_tasks SET completed = 0, updated_at = ? WHERE chat_id = ?")
            .bind(&now)
            .bind(chat_id)
            .execute(pool)
            .await?
    };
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

/// Loads persisted autopilot state for `chat_id`, if present.
pub async fn get_chat_task_state(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<Option<ChatTaskStateDto>, AppError> {
    let row: Option<ChatTaskStateRow> = sqlx::query_as(
        "SELECT chat_id, phase, detail, verify_status, verify_pass_count, verify_note,
                waiting_reason, retry_attempt, retry_at, retry_error, no_progress_wakeups, updated_at
         FROM chat_task_states
         WHERE chat_id = ?",
    )
    .bind(chat_id)
    .fetch_optional(pool)
    .await?;

    Ok(row.map(ChatTaskStateDto::from))
}

/// Persists (insert or update) the autopilot state for `chat_id`.
pub async fn upsert_chat_task_state(
    pool: &SqlitePool,
    state: &ChatTaskStateDto,
) -> Result<ChatTaskStateDto, AppError> {
    ensure_chat_exists(pool, &state.chat_id).await?;
    let _write_guard = super::acquire_write_guard().await;
    let now = Utc::now().to_rfc3339();

    sqlx::query(
        "INSERT INTO chat_task_states (
            chat_id, phase, detail, verify_status, verify_pass_count, verify_note,
            waiting_reason, retry_attempt, retry_at, retry_error, no_progress_wakeups, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT(chat_id) DO UPDATE SET
            phase = excluded.phase,
            detail = excluded.detail,
            verify_status = excluded.verify_status,
            verify_pass_count = excluded.verify_pass_count,
            verify_note = excluded.verify_note,
            waiting_reason = excluded.waiting_reason,
            retry_attempt = excluded.retry_attempt,
            retry_at = excluded.retry_at,
            retry_error = excluded.retry_error,
            no_progress_wakeups = excluded.no_progress_wakeups,
            updated_at = excluded.updated_at",
    )
    .bind(&state.chat_id)
    .bind(&state.phase)
    .bind(&state.detail)
    .bind(&state.verify_status)
    .bind(state.verify_pass_count)
    .bind(&state.verify_note)
    .bind(&state.waiting_reason)
    .bind(state.retry_attempt)
    .bind(&state.retry_at)
    .bind(&state.retry_error)
    .bind(state.no_progress_wakeups)
    .bind(&now)
    .execute(pool)
    .await?;

    let mut saved = state.clone();
    saved.updated_at = now;
    Ok(saved)
}

/// Removes persisted autopilot state for `chat_id` (e.g., when task list becomes empty).
pub async fn delete_chat_task_state(pool: &SqlitePool, chat_id: &str) -> Result<(), AppError> {
    let _write_guard = super::acquire_write_guard().await;
    sqlx::query("DELETE FROM chat_task_states WHERE chat_id = ?")
        .bind(chat_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Resets stale transient autopilot states (`working`, `verifying`, `retrying`, `waiting`)
/// left behind by a prior backend process exit.
pub async fn recover_interrupted_task_states(pool: &SqlitePool) -> Result<u64, AppError> {
    let _write_guard = super::acquire_write_guard().await;
    let now = Utc::now().to_rfc3339();
    let res = sqlx::query(
        "UPDATE chat_task_states
         SET phase = ?,
             detail = 'Interrupted by backend restart',
             verify_status = CASE WHEN verify_status = ? THEN ? ELSE verify_status END,
             waiting_reason = NULL,
             retry_attempt = 0,
             retry_at = NULL,
             retry_error = NULL,
             updated_at = ?
         WHERE phase IN (?, ?, ?, ?)",
    )
    .bind(PHASE_READY)
    .bind(VERIFY_RUNNING)
    .bind(VERIFY_PENDING)
    .bind(&now)
    .bind(PHASE_WORKING)
    .bind(PHASE_VERIFYING)
    .bind(PHASE_RETRYING)
    .bind(PHASE_WAITING)
    .execute(pool)
    .await?;

    Ok(res.rows_affected())
}

/// Captures the pre-turn task list and autopilot state inside the same transaction
/// that persists a new `user` message at `message_seq`.
pub(crate) async fn snapshot_chat_tasks_tx(
    tx: &mut Transaction<'_, Sqlite>,
    chat_id: &str,
    message_seq: i64,
    now: &str,
) -> Result<(), AppError> {
    let task_rows: Vec<ChatTaskRow> = sqlx::query_as(
        "SELECT id, chat_id, content, completed, reopened, reopen_note, position, created_at, updated_at
         FROM chat_tasks
         WHERE chat_id = ?
         ORDER BY position ASC, created_at ASC",
    )
    .bind(chat_id)
    .fetch_all(&mut **tx)
    .await?;
    let tasks: Vec<ChatTaskDto> = task_rows.into_iter().map(ChatTaskDto::from).collect();

    let state_row: Option<ChatTaskStateRow> = sqlx::query_as(
        "SELECT chat_id, phase, detail, verify_status, verify_pass_count, verify_note,
                waiting_reason, retry_attempt, retry_at, retry_error, no_progress_wakeups, updated_at
         FROM chat_task_states
         WHERE chat_id = ?",
    )
    .bind(chat_id)
    .fetch_optional(&mut **tx)
    .await?;
    let state = state_row.map(ChatTaskStateDto::from);

    let tasks_json = serde_json::to_string(&tasks).map_err(|e| {
        AppError::Internal(format!("Failed to serialize chat tasks snapshot: {e}"))
    })?;
    let state_json = match state {
        Some(ref st) => Some(serde_json::to_string(st).map_err(|e| {
            AppError::Internal(format!("Failed to serialize chat task state snapshot: {e}"))
        })?),
        None => None,
    };

    sqlx::query(
        "INSERT OR REPLACE INTO chat_task_snapshots (chat_id, message_seq, tasks_json, state_json, created_at)
         VALUES (?, ?, ?, ?, ?)",
    )
    .bind(chat_id)
    .bind(message_seq)
    .bind(&tasks_json)
    .bind(&state_json)
    .bind(now)
    .execute(&mut **tx)
    .await?;

    Ok(())
}

fn sanitize_state_after_rewind(
    chat_id: &str,
    tasks: &[ChatTaskDto],
    restored: Option<ChatTaskStateDto>,
    now: &str,
) -> Option<ChatTaskStateDto> {
    if tasks.is_empty() {
        return None;
    }

    let mut st = restored.unwrap_or_else(|| default_chat_task_state(chat_id));
    st.chat_id = chat_id.to_string();
    st.waiting_reason = None;
    st.waiting_until = None;
    st.retry_attempt = 0;
    st.retry_at = None;
    st.retry_error = None;
    st.no_progress_wakeups = 0;
    st.updated_at = now.to_string();

    let all_done = tasks.iter().all(|t| t.completed);
    let any_reopened = tasks.iter().any(|t| !t.completed && t.reopened);

    if all_done && st.verify_status == VERIFY_PASSED {
        st.phase = PHASE_VERIFIED.to_string();
    } else if any_reopened {
        st.phase = PHASE_REOPENED.to_string();
        st.verify_status = VERIFY_REOPENED.to_string();
        st.detail = tasks
            .iter()
            .find(|t| !t.completed && t.reopened)
            .and_then(|t| t.reopen_note.clone());
    } else {
        st.phase = PHASE_READY.to_string();
        st.detail = None;
        if st.verify_status == VERIFY_RUNNING
            || st.verify_status == VERIFY_BLOCKED
            || (!all_done && st.verify_status == VERIFY_PASSED)
        {
            st.verify_status = VERIFY_PENDING.to_string();
            st.verify_note = None;
        }
    }

    Some(st)
}

/// Restores `chat_tasks` and `chat_task_states` to the state captured right before `target_seq`
/// and prunes snapshots at or after `target_seq`.
pub async fn restore_chat_tasks_from_snapshot(
    pool: &SqlitePool,
    chat_id: &str,
    target_seq: i64,
) -> Result<(), AppError> {
    let _write_guard = super::acquire_write_guard().await;
    let mut tx = pool.begin().await?;
    let now = Utc::now().to_rfc3339();

    let snap: Option<ChatTaskSnapshotRow> = sqlx::query_as(
        "SELECT tasks_json, state_json
         FROM chat_task_snapshots
         WHERE chat_id = ? AND message_seq >= ?
         ORDER BY message_seq ASC
         LIMIT 1",
    )
    .bind(chat_id)
    .bind(target_seq)
    .fetch_optional(&mut *tx)
    .await?;

    if let Some(row) = snap {
        let tasks: Vec<ChatTaskDto> = serde_json::from_str(&row.tasks_json).map_err(|e| {
            AppError::Internal(format!("Failed to deserialize chat tasks snapshot: {e}"))
        })?;
        let state: Option<ChatTaskStateDto> = match row.state_json {
            Some(ref raw) => Some(serde_json::from_str(raw).map_err(|e| {
                AppError::Internal(format!(
                    "Failed to deserialize chat task state snapshot: {e}"
                ))
            })?),
            None => None,
        };

        sqlx::query("DELETE FROM chat_tasks WHERE chat_id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;

        for task in &tasks {
            sqlx::query(
                "INSERT INTO chat_tasks (id, chat_id, content, completed, reopened, reopen_note, position, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&task.id)
            .bind(chat_id)
            .bind(&task.content)
            .bind(i64::from(task.completed))
            .bind(i64::from(task.reopened))
            .bind(&task.reopen_note)
            .bind(task.position)
            .bind(&task.created_at)
            .bind(&task.updated_at)
            .execute(&mut *tx)
            .await?;
        }

        sqlx::query("DELETE FROM chat_task_states WHERE chat_id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;

        if let Some(st) = sanitize_state_after_rewind(chat_id, &tasks, state, &now) {
            sqlx::query(
                "INSERT INTO chat_task_states (
                    chat_id, phase, detail, verify_status, verify_pass_count, verify_note,
                    waiting_reason, retry_attempt, retry_at, retry_error, no_progress_wakeups, updated_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&st.chat_id)
            .bind(&st.phase)
            .bind(&st.detail)
            .bind(&st.verify_status)
            .bind(st.verify_pass_count)
            .bind(&st.verify_note)
            .bind(&st.waiting_reason)
            .bind(st.retry_attempt)
            .bind(&st.retry_at)
            .bind(&st.retry_error)
            .bind(st.no_progress_wakeups)
            .bind(&st.updated_at)
            .execute(&mut *tx)
            .await?;
        }
    } else {
        // Legacy chat without pre-018 snapshots: still sanitize transient runtime state on rewind.
        let existing_tasks_rows: Vec<ChatTaskRow> = sqlx::query_as(
            "SELECT id, chat_id, content, completed, reopened, reopen_note, position, created_at, updated_at
             FROM chat_tasks
             WHERE chat_id = ?
             ORDER BY position ASC, created_at ASC",
        )
        .bind(chat_id)
        .fetch_all(&mut *tx)
        .await?;
        let existing_tasks: Vec<ChatTaskDto> =
            existing_tasks_rows.into_iter().map(ChatTaskDto::from).collect();

        let existing_state_row: Option<ChatTaskStateRow> = sqlx::query_as(
            "SELECT chat_id, phase, detail, verify_status, verify_pass_count, verify_note,
                    waiting_reason, retry_attempt, retry_at, retry_error, no_progress_wakeups, updated_at
             FROM chat_task_states
             WHERE chat_id = ?",
        )
        .bind(chat_id)
        .fetch_optional(&mut *tx)
        .await?;
        let existing_state = existing_state_row.map(ChatTaskStateDto::from);

        sqlx::query("DELETE FROM chat_task_states WHERE chat_id = ?")
            .bind(chat_id)
            .execute(&mut *tx)
            .await?;

        if let Some(st) =
            sanitize_state_after_rewind(chat_id, &existing_tasks, existing_state, &now)
        {
            sqlx::query(
                "INSERT INTO chat_task_states (
                    chat_id, phase, detail, verify_status, verify_pass_count, verify_note,
                    waiting_reason, retry_attempt, retry_at, retry_error, no_progress_wakeups, updated_at
                 ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&st.chat_id)
            .bind(&st.phase)
            .bind(&st.detail)
            .bind(&st.verify_status)
            .bind(st.verify_pass_count)
            .bind(&st.verify_note)
            .bind(&st.waiting_reason)
            .bind(st.retry_attempt)
            .bind(&st.retry_at)
            .bind(&st.retry_error)
            .bind(st.no_progress_wakeups)
            .bind(&st.updated_at)
            .execute(&mut *tx)
            .await?;
        }
    }

    sqlx::query("DELETE FROM chat_task_snapshots WHERE chat_id = ? AND message_seq >= ?")
        .bind(chat_id)
        .bind(target_seq)
        .execute(&mut *tx)
        .await?;

    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        db::{
            chats::{create_chat, insert_user_message_with_attachments},
            init_pool,
        },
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
        assert!(!batch[0].reopened);
        assert!(batch[0].reopen_note.is_none());

        let prefix = &batch[0].id[..8];
        let updated =
            update_chat_task(&pool, &chat.id, prefix, Some("First step edited"), Some(true))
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

    #[tokio::test]
    async fn reopen_targets_only_specified_item_without_cascade_and_complete_clears_reopen() {
        let temp_dir = std::env::temp_dir().join(format!("harness_tasks_reopen_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("tasks_reopen.db");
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

        let items = create_chat_tasks_batch(
            &pool,
            &chat.id,
            &[
                "Step 1".to_string(),
                "Step 2".to_string(),
                "Step 3 tests".to_string(),
            ],
        )
        .await
        .unwrap();
        set_all_chat_tasks_completed(&pool, &chat.id, true)
            .await
            .unwrap();

        let reopened_count = reopen_chat_tasks(
            &pool,
            &chat.id,
            &[items[1].id[..8].to_string()],
            Some("Missing cancel on Stop"),
        )
        .await
        .unwrap();
        assert_eq!(reopened_count, 1);

        let after_reopen = list_chat_tasks(&pool, &chat.id).await.unwrap();
        assert!(after_reopen[0].completed);
        assert!(!after_reopen[0].reopened);
        assert!(!after_reopen[1].completed);
        assert!(after_reopen[1].reopened);
        assert_eq!(
            after_reopen[1].reopen_note.as_deref(),
            Some("Missing cancel on Stop")
        );
        // Step 3 below MUST stay completed (no cascading reset).
        assert!(after_reopen[2].completed);
        assert!(!after_reopen[2].reopened);

        set_chat_tasks_completed(&pool, &chat.id, &[items[1].id.clone()], true)
            .await
            .unwrap();
        let after_complete = list_chat_tasks(&pool, &chat.id).await.unwrap();
        assert!(after_complete[1].completed);
        assert!(!after_complete[1].reopened);
        assert!(after_complete[1].reopen_note.is_none());

        pool.close().await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn task_snapshots_restore_tasks_and_sanitize_state_on_rewind() {
        let temp_dir = std::env::temp_dir().join(format!("harness_tasks_rewind_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("tasks_rewind.db");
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

        // Turn 1 starts with empty task list.
        let m1 = insert_user_message_with_attachments(&pool, &chat.id, "Turn 1", None, &[])
            .await
            .unwrap();
        let created = create_chat_tasks_batch(
            &pool,
            &chat.id,
            &["Task A".to_string(), "Task B".to_string()],
        )
        .await
        .unwrap();
        set_chat_tasks_completed(&pool, &chat.id, &[created[0].id.clone()], true)
            .await
            .unwrap();
        let mut st1 = default_chat_task_state(&chat.id);
        st1.phase = PHASE_WORKING.to_string();
        st1.no_progress_wakeups = 3;
        upsert_chat_task_state(&pool, &st1).await.unwrap();

        // Turn 2 starts with [Task A (done), Task B (open)].
        let m2 = insert_user_message_with_attachments(&pool, &chat.id, "Turn 2", None, &[])
            .await
            .unwrap();
        create_chat_task(&pool, &chat.id, "Task C added in turn 2")
            .await
            .unwrap();
        delete_chat_tasks(&pool, &chat.id, &[created[0].id.clone()])
            .await
            .unwrap();
        let mut st2 = default_chat_task_state(&chat.id);
        st2.phase = PHASE_PAUSED.to_string();
        st2.no_progress_wakeups = 8;
        st2.retry_attempt = 4;
        upsert_chat_task_state(&pool, &st2).await.unwrap();

        // Rewind to m2 -> restores [Task A (done), Task B (open)] and sanitized state.
        restore_chat_tasks_from_snapshot(&pool, &chat.id, m2.seq)
            .await
            .unwrap();
        let tasks_at_m2 = list_chat_tasks(&pool, &chat.id).await.unwrap();
        assert_eq!(tasks_at_m2.len(), 2);
        assert_eq!(tasks_at_m2[0].content, "Task A");
        assert!(tasks_at_m2[0].completed);
        assert_eq!(tasks_at_m2[1].content, "Task B");
        assert!(!tasks_at_m2[1].completed);

        let state_at_m2 = get_chat_task_state(&pool, &chat.id).await.unwrap().unwrap();
        assert_eq!(state_at_m2.phase, PHASE_READY);
        assert_eq!(state_at_m2.no_progress_wakeups, 0);
        assert_eq!(state_at_m2.retry_attempt, 0);

        // Rewind to m1 -> restores empty task list and deletes task state.
        restore_chat_tasks_from_snapshot(&pool, &chat.id, m1.seq)
            .await
            .unwrap();
        assert!(list_chat_tasks(&pool, &chat.id).await.unwrap().is_empty());
        assert!(get_chat_task_state(&pool, &chat.id).await.unwrap().is_none());

        pool.close().await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn recover_interrupted_task_states_clears_active_phases_only() {
        let temp_dir = std::env::temp_dir().join(format!("harness_tasks_boot_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("tasks_boot.db");
        let pool = init_pool(&db_path).await.unwrap();

        let c_active = create_chat(&pool, None, "m".to_string(), ReasoningLevel::Off, None)
            .await
            .unwrap();
        let c_verified = create_chat(&pool, None, "m".to_string(), ReasoningLevel::Off, None)
            .await
            .unwrap();

        let mut st_active = default_chat_task_state(&c_active.id);
        st_active.phase = PHASE_RETRYING.to_string();
        st_active.verify_status = VERIFY_RUNNING.to_string();
        st_active.retry_attempt = 3;
        st_active.retry_at = Some(Utc::now().to_rfc3339());
        upsert_chat_task_state(&pool, &st_active).await.unwrap();

        let mut st_verified = default_chat_task_state(&c_verified.id);
        st_verified.phase = PHASE_VERIFIED.to_string();
        st_verified.verify_status = VERIFY_PASSED.to_string();
        st_verified.verify_note = Some("All green".to_string());
        upsert_chat_task_state(&pool, &st_verified).await.unwrap();

        let recovered = recover_interrupted_task_states(&pool).await.unwrap();
        assert_eq!(recovered, 1);

        let after_active = get_chat_task_state(&pool, &c_active.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_active.phase, PHASE_READY);
        assert_eq!(after_active.verify_status, VERIFY_PENDING);
        assert_eq!(after_active.retry_attempt, 0);
        assert!(after_active.retry_at.is_none());

        let after_verified = get_chat_task_state(&pool, &c_verified.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_verified.phase, PHASE_VERIFIED);
        assert_eq!(after_verified.verify_status, VERIFY_PASSED);

        pool.close().await;
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
