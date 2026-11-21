pub mod chats;
pub mod file_changes;
pub mod mcp;
pub mod projects;
pub mod providers;
pub mod subagents;
pub mod tasks;

use std::path::Path;
use std::time::Duration;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::SqlitePool;
use tokio::sync::{Mutex, MutexGuard};

use crate::error::AppError;

const DB_MAX_CONNECTIONS: u32 = 32;
const DB_BUSY_TIMEOUT_SECS: u64 = 15;
const DB_ACQUIRE_TIMEOUT_SECS: u64 = 30;

static DB_WRITE_MUTEX: Mutex<()> = Mutex::const_new(());

/// Serializes SQLite write transactions in async Tokio so writers queue cleanly without starving concurrent WAL reads.
pub(crate) async fn acquire_write_guard() -> MutexGuard<'static, ()> {
    DB_WRITE_MUTEX.lock().await
}

/// Initializes the SQLite connection pool, runs migrations, and clears any stale generation locks.
pub async fn init_pool(db_path: &Path) -> Result<SqlitePool, AppError> {
    if let Some(parent) = db_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                AppError::Internal(format!("Failed to create database directory: {e}"))
            })?;
        }
    }

    let options = SqliteConnectOptions::new()
        .filename(db_path)
        .create_if_missing(true)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(Duration::from_secs(DB_BUSY_TIMEOUT_SECS));

    let pool = SqlitePoolOptions::new()
        .max_connections(DB_MAX_CONNECTIONS)
        .acquire_timeout(Duration::from_secs(DB_ACQUIRE_TIMEOUT_SECS))
        .connect_with(options)
        .await?;

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .map_err(|e| AppError::Internal(format!("Migration failed: {e}")))?;

    chats::recover_interrupted_assistant_messages(&pool).await?;
    chats::backfill_missing_context_tokens(&pool).await?;
    tasks::recover_interrupted_task_states(&pool).await?;

    {
        let _write_guard = acquire_write_guard().await;
        sqlx::query("UPDATE chats SET status = 'idle' WHERE status = 'generating'")
            .execute(&pool)
            .await?;
    }

    Ok(pool)
}
