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
    let migration_sql = include_str!("../../migrations/001_initial_schema.sql");
    
    sqlx::query(migration_sql)
        .execute(pool)
        .await?;

    tracing::info!("Database migrations completed");
    Ok(())
}
