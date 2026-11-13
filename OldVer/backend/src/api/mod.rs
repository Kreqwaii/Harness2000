pub mod agents;
pub mod chat;
pub mod plugins_api;
pub mod providers;
pub mod workspace;
pub mod ws;

use axum::{extract::State, response::IntoResponse, routing::any, Json, Router};
use serde_json::Value;

use crate::db::Repository;
use crate::orchestrator::Orchestrator;

pub fn router(orchestrator: Orchestrator, repo: Repository) -> Router {
    let state = agents::AgentState { repo, orchestrator };

    Router::new()
        .merge(providers::router())
        .merge(agents::router())
        .merge(plugins_api::router())
        .merge(workspace::router())
        .merge(ws::router())
        .route(
            "/api/agents/:id/send",
            axum::routing::post(chat::send_message),
        )
        // Passthrough for plugin-declared API routes, e.g. GET /api/plugins/stats.
        .route("/api/plugins/stats", any(plugin_passthrough))
        .with_state(state)
}

/// Forward a request to the plugin that declared this path.
async fn plugin_passthrough(
    State(state): State<agents::AgentState>,
    body: Option<Json<Value>>,
) -> impl IntoResponse {
    let method = "GET";
    let path = "/api/plugins/stats";
    let body = body.map(|Json(v)| v).unwrap_or(Value::Null);

    match state.orchestrator.plugins().handle_api(method, path, body).await {
        Ok(value) => (axum::http::StatusCode::OK, Json(value)).into_response(),
        Err(e) => (
            axum::http::StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}
