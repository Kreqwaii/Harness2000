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

    let drop_default_model_sql = include_str!("../../migrations/002_drop_provider_default_model.sql");
    sqlx::query(drop_default_model_sql).execute(pool).await?;

    tracing::info!("Database migrations completed");
    Ok(())
}
