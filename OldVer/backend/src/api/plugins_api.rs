use axum::{
    extract::State,
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde_json::json;

use super::agents::AgentState;

/// GET /api/plugins — list registered plugins and their routes.
pub fn router() -> Router<AgentState> {
    Router::new().route("/api/plugins", get(list_plugins))
}

async fn list_plugins(State(state): State<AgentState>) -> impl IntoResponse {
    let plugins = state.orchestrator.plugins().list().await;
    (StatusCode::OK, Json(json!({ "plugins": plugins }))).into_response()
}
