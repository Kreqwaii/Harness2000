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
mod notifications;
mod remote;
mod snapshots;
mod state;
pub mod stt;
mod tools;
mod tunnel;
mod usage_guard;

use std::error::Error;
use std::time::{Duration, Instant};

const BIND_RETRY_TIMEOUT: Duration = Duration::from_secs(5);
const BIND_RETRY_INTERVAL: Duration = Duration::from_millis(100);
const GRACEFUL_DRAIN_WINDOW: Duration = Duration::from_secs(2);
const SHUTDOWN_STT_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_WAL_TIMEOUT: Duration = Duration::from_secs(2);
const SHUTDOWN_DB_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

async fn bind_listener_with_retry(addr: &str) -> Result<tokio::net::TcpListener, std::io::Error> {
    let deadline = Instant::now() + BIND_RETRY_TIMEOUT;
    let mut logged_retry = false;
    loop {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(err)
                if err.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < deadline =>
            {
                if !logged_retry {
                    tracing::warn!(
                        addr = %addr,
                        "[System] Port is temporarily occupied during startup; retrying bind"
                    );
                    logged_retry = true;
                }
                tokio::time::sleep(BIND_RETRY_INTERVAL).await;
            }
            Err(err) => return Err(err),
        }
    }
}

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
    let state = state.with_remote(remote.clone()).with_server_port(config.port);
    state.usage_guard.load_from_db().await?;
    state.register_notification_click_handler();
    // Resume microphone capture before GPU Whisper preload or HTTP bind so the restart gap stays minimal.
    state.stt.restore_interrupted_recording();
    state.mcp.spawn_startup_connect();
    state.snapshots.spawn_startup_gc();
    {
        let warm_state = state.clone();
        tokio::spawn(async move {
            if let Ok(providers) = db::providers::list_providers(&warm_state.db).await {
                let _ = tools::enrich_providers_with_live_models(&warm_state, providers).await;
            }
        });
    }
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
            let _ = watcher_state.sync_subagent_settings_from_disk();
        }
    });

    let usage_state = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if let Some(status) = usage_state.usage_guard.tick().await {
                usage_state.broadcast_event(models::GlobalEvent::UsageGuardUpdated { status });
            }
        }
    });

    let addr = format!("{}:{}", config.host, config.port);
    let listener = bind_listener_with_retry(&addr).await?;
    tracing::info!("Listening on http://{addr}");

    let shutdown_started = std::sync::Arc::new(tokio::sync::Notify::new());
    let shutdown_started_signal = shutdown_started.clone();
    let shutdown_state = state.clone();

    {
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
                // Close long-lived SSE streams and cancel detached turn tasks before draining HTTP connections.
                shutdown_state.signal_shutdown();
                shutdown_state.cancel_all_active_turns_for_shutdown();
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
                tokio::time::sleep(GRACEFUL_DRAIN_WINDOW).await;
            } => {
                tracing::info!("[System] Graceful drain window elapsed; closing remaining streaming connections");
            }
        }
        // `server` (and its TcpListener) drops here so port 8377 closes immediately before DB/STT teardown.
    }

    if let Err(err) = tokio::time::timeout(
        Duration::from_secs(2),
        state.usage_guard.flush_to_db(),
    )
    .await
    {
        tracing::warn!(error = %err, "[UsageGuard] Timed out flushing usage state on shutdown");
    }

    if state.should_exit_for_restart() {
        let exit_started = Instant::now();
        let stt_state = state.clone();
        match tokio::time::timeout(
            SHUTDOWN_STT_TIMEOUT,
            tokio::task::spawn_blocking(move || stt_state.stt.suspend_recording_to_disk()),
        )
        .await
        {
            Ok(Ok(Ok(_))) => {}
            Ok(Ok(Err(err))) => {
                tracing::warn!(
                    error = %err,
                    "[System] Failed to persist active microphone recording before restart"
                );
            }
            Ok(Err(err)) => {
                tracing::warn!(
                    error = %err,
                    "[System] STT suspend task panicked before restart"
                );
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = SHUTDOWN_STT_TIMEOUT.as_millis() as u64,
                    "[System] Timed out suspending active microphone recording before restart"
                );
            }
        }

        match tokio::time::timeout(
            SHUTDOWN_WAL_TIMEOUT,
            sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&state.db),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                tracing::warn!(error = %err, "[System] WAL checkpoint before restart failed");
            }
            Err(_) => {
                tracing::warn!(
                    timeout_ms = SHUTDOWN_WAL_TIMEOUT.as_millis() as u64,
                    "[System] Timed out running WAL checkpoint before restart"
                );
            }
        }

        if tokio::time::timeout(SHUTDOWN_DB_CLOSE_TIMEOUT, state.db.close())
            .await
            .is_err()
        {
            tracing::warn!(
                timeout_ms = SHUTDOWN_DB_CLOSE_TIMEOUT.as_millis() as u64,
                "[System] Timed out closing SQLite pool before restart"
            );
        }

        tracing::info!(
            elapsed_ms = exit_started.elapsed().as_millis() as u64,
            "[System] Graceful restart exit (code 42)"
        );
        std::process::exit(state::GRACEFUL_RESTART_EXIT_CODE);
    }

    Ok(())
}
