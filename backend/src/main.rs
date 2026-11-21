mod api;
mod attachments;
mod compaction;
mod config;
mod customizations;
mod db;
mod error;
mod llm;
pub mod mcp;
mod models;
mod remote;
mod snapshots;
mod state;
pub mod stt;
mod tools;
mod tunnel;

use std::error::Error;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error + Send + Sync>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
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
    db::chats::backfill_missing_context_tokens(&pool).await?;
    let stt_service = stt::SttService::new(
        config.whisper_bin_dir.clone(),
        config.whisper_model_path.clone(),
        config.attachments_dir.clone(),
    );
    let state = state::AppState::new(
        pool,
        config.snapshots_dir.clone(),
        config.attachments_dir.clone(),
        config.config_dir.clone(),
    )
    .with_stt(stt_service);
    let remote = std::sync::Arc::new(
        remote::RemoteManager::init(&state.db, &config.config_dir).await?,
    );
    let state = state.with_remote(remote.clone());
    // Resume microphone capture before GPU Whisper preload or HTTP bind so the restart gap stays minimal.
    state.stt.restore_interrupted_recording();
    state.mcp.spawn_startup_connect();
    state.snapshots.spawn_startup_gc();
    if config.stt_preload {
        state.stt.spawn_preload();
    }
    let app = api::router_with_dist(state.clone(), config.frontend_dist_dir.clone());
    tunnel::spawn_tunnel_worker(remote, app.clone());

    let watcher_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let _ = watcher_state.poll_and_broadcast_update_status();
        }
    });

    let addr = format!("{}:{}", config.host, config.port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    tracing::info!("Listening on http://{addr}");

    let shutdown_started = std::sync::Arc::new(tokio::sync::Notify::new());
    let shutdown_started_signal = shutdown_started.clone();
    let shutdown_state = state.clone();

    let server = std::future::IntoFuture::into_future(
        axum::serve(listener, app).with_graceful_shutdown(async move {
            tokio::select! {
                _ = shutdown_state.restart_notify.notified() => {
                    tracing::info!("[System] Shutdown signal received from graceful restart");
                }
                ctrl_c = tokio::signal::ctrl_c() => {
                    if let Err(err) = ctrl_c {
                        tracing::warn!(error = %err, "Failed to listen for Ctrl+C signal");
                    } else {
                        tracing::info!("[System] Shutdown signal received from Ctrl+C");
                    }
                }
            }
            // Close long-lived SSE streams cleanly before draining HTTP connections so proxy sockets never reset.
            shutdown_state.signal_shutdown();
            shutdown_started_signal.notify_one();
        }),
    );

    tokio::pin!(server);

    tokio::select! {
        res = &mut server => {
            res?;
        }
        _ = async {
            shutdown_started.notified().await;
            // Allow in-flight HTTP responses to finish without hanging indefinitely on long-lived SSE streams.
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        } => {
            tracing::info!("[System] Graceful drain window elapsed; closing remaining streaming connections");
        }
    }

    if state.should_exit_for_restart() {
        if let Err(err) = state.stt.suspend_recording_to_disk() {
            tracing::warn!(
                error = %err,
                "[System] Failed to persist active microphone recording before restart"
            );
        }
        if let Err(err) = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&state.db)
            .await
        {
            tracing::warn!(error = %err, "[System] WAL checkpoint before restart failed");
        }
        state.db.close().await;
        tracing::info!("[System] Graceful restart exit (code 42)");
        std::process::exit(state::GRACEFUL_RESTART_EXIT_CODE);
    }

    Ok(())
}
