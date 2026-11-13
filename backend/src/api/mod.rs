pub mod chat_stream;
pub mod chats;
pub mod providers;

use axum::{
    routing::{get, patch, post},
    Json, Router,
};
use serde_json::{json, Value};
use tower_http::cors::CorsLayer;

use crate::state::AppState;

/// Builds the HTTP and SSE API router with permissive CORS.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route(
            "/api/providers",
            get(providers::list_providers).post(providers::create_provider),
        )
        .route(
            "/api/providers/:id",
            patch(providers::update_provider).delete(providers::delete_provider),
        )
        .route(
            "/api/providers/:id/models",
            get(providers::fetch_models).put(providers::save_selected_models),
        )
        .route(
            "/api/chats",
            get(chats::list_chats).post(chats::create_chat),
        )
        .route(
            "/api/chats/:id",
            get(chats::get_chat)
                .patch(chats::update_chat)
                .delete(chats::delete_chat),
        )
        .route("/api/chats/:id/send", post(chat_stream::send_message))
        .route("/api/chats/:id/stop", post(chats::stop_chat))
        .route("/api/chats/:id/rewind", post(chats::rewind_chat))
        .route("/api/chats/:id/title/wait", get(chats::wait_chat_title))
        .with_state(state)
        .layer(CorsLayer::permissive())
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}
