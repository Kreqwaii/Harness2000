mod api;
mod attachments;
mod config;
mod customizations;
mod db;
mod error;
mod llm;
pub mod mcp;
mod models;
mod snapshots;
mod state;
mod tools;

use std::error::Error;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let config = config::Config::load();
    harness2000_logging::init_logging(&config.log_path, "harness2000=info,tower_http=warn")?;

    config.ensure_config_dirs()?;

    tracing::info!(
        host = %config.host,
        port = config.port,
        db_path = %config.db_path.display(),
        log_path = %config.log_path.display(),
        attachments_dir = %config.attachments_dir.display(),
        config_dir = %config.config_dir.display(),
        "Starting Harness2000 backend"
    );

    let pool = db::init_pool(&config.db_path).await?;
    let state = state::AppState::new(
        pool,
        config.snapshots_dir.clone(),
        config.attachments_dir.clone(),
        config.config_dir.clone(),
    );
    state.mcp.spawn_startup_connect();
    let app = api::router(state);

    let addr = format!("{}:{}", config.host, config.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("Listening on http://{addr}");

    axum::serve(listener, app).await?;
    Ok(())
}
