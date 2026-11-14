pub mod attachments;
pub mod chat_stream;
pub mod chats;
pub mod events;
pub mod projects;
pub mod providers;
pub mod terminals;

use axum::{
    extract::DefaultBodyLimit,
    routing::{get, patch, post},
    Json, Router,
};
use serde_json::{json, Value};
use tower_http::cors::CorsLayer;

use crate::state::AppState;

const MAX_SEND_MESSAGE_BODY_BYTES: usize = 256 * 1024 * 1024;

/// Builds the HTTP and SSE API router with permissive CORS.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/events", get(events::stream_events))
        .route(
            "/api/projects",
            get(projects::list_projects).post(projects::create_project),
        )
        .route(
            "/api/projects/pick-folder",
            post(projects::pick_project_folder),
        )
        .route(
            "/api/projects/:id",
            patch(projects::update_project).delete(projects::delete_project),
        )
        .route(
            "/api/terminals",
            get(terminals::list_terminals),
        )
        .route(
            "/api/terminals/:id",
            axum::routing::delete(terminals::delete_terminal),
        )
        .route(
            "/api/terminals/:id/stdin",
            post(terminals::send_terminal_stdin),
        )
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
        .route(
            "/api/chats/:id/send",
            post(chat_stream::send_message)
                .layer(DefaultBodyLimit::max(MAX_SEND_MESSAGE_BODY_BYTES)),
        )
        .route("/api/attachments/:id", get(attachments::get_attachment))
        .route("/api/chats/:id/subagents", get(chats::get_chat_subagents))
        .route("/api/chats/:id/stop", post(chats::stop_chat))
        .route("/api/chats/:id/rewind", post(chats::rewind_chat))
        .route("/api/chats/:id/title/wait", get(chats::wait_chat_title))
        .with_state(state)
        .layer(CorsLayer::permissive())
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}
