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

    tracing::info!("Database migrations completed");
    Ok(())
}
