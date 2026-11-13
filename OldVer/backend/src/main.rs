mod config;
mod db;
mod api;
mod events;
mod llm;
mod orchestrator;
mod plugins;
mod tools;

use anyhow::Result;
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "harness2000=debug,tower_http=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = config::Config::from_env();
    tracing::info!("Starting Harness2000 on {}:{}", config.host, config.port);

    let pool = db::init_database(&config.database_url).await?;
    tracing::info!("Database initialized");

    let repository = db::Repository::new(pool);
    let llm = Arc::new(llm::LlmClient::new());
    let event_hub = events::EventHub::new();
    let orchestrator = orchestrator::Orchestrator::new(repository.clone(), llm, event_hub);

    // Register built-in plugins (dynamic loading comes later).
    orchestrator
        .plugins()
        .register(plugins::builtin::stats_plugin())
        .await?;

    let app = api::router(orchestrator.clone(), repository)
        .layer(CorsLayer::permissive());

    let addr = format!("{}:{}", config.host, config.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;

    tracing::info!("Listening on {}", addr);
    axum::serve(listener, app).await?;

    Ok(())
}
