use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
use anyhow::Result;

pub mod models;
pub mod repository;

pub use models::*;
pub use repository::Repository;

pub async fn init_database(database_url: &str) -> Result<SqlitePool> {
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect(database_url)
        .await?;

    run_migrations(&pool).await?;

    Ok(pool)
}

async fn run_migrations(pool: &SqlitePool) -> Result<()> {
    let initial_sql = include_str!("../../migrations/001_initial_schema.sql");
    sqlx::query(initial_sql).execute(pool).await?;

    // Guarded migration: 001 recreates providers WITH default_model on fresh DBs,
    // a DB migrated once no longer has the column and ALTER fails — that's expected.
    let drop_result = sqlx::query("ALTER TABLE providers DROP COLUMN default_model")
        .execute(pool)
        .await;
    match drop_result {
        Ok(_) => tracing::info!("Migration 002 applied: providers.default_model dropped"),
        Err(e) => tracing::info!("Migration 002 skipped: {}", e),
    }

    // Guarded migration: 003 adds provider_models table + agents.reasoning column.
    // A DB migrated once no longer needs them - errors are expected and skipped.
    let migration_result = sqlx::query(include_str!("../../migrations/003_add_provider_models.sql"))
        .execute(pool)
        .await;
    match migration_result {
        Ok(_) => tracing::info!("Migration 003 applied: provider_models + agents.reasoning"),
        Err(e) => tracing::info!("Migration 003 skipped: {}", e),
    }

    // Guarded migration: 004 adds agents.tools_mode (standard | omni).
    let tools_mode_result = sqlx::query(include_str!("../../migrations/004_add_agent_tools_mode.sql"))
        .execute(pool)
        .await;
    match tools_mode_result {
        Ok(_) => tracing::info!("Migration 004 applied: agents.tools_mode"),
        Err(e) => tracing::info!("Migration 004 skipped: {}", e),
    }

    // Guarded migration: 005 adds messages.tool_calls.
    let tool_calls_result = sqlx::query("ALTER TABLE messages ADD COLUMN tool_calls TEXT")
        .execute(pool)
        .await;
    match tool_calls_result {
        Ok(_) => tracing::info!("Migration 005 applied: messages.tool_calls"),
        Err(e) => tracing::info!("Migration 005 skipped: {}", e),
    }

    tracing::info!("Database migrations completed");
    Ok(())
}
