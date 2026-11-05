use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

use super::agents::AgentState;
use crate::db::CreateProject;

/// Projects + saved layouts (workspace arrangements).
pub fn router() -> Router<AgentState> {
    Router::new()
        .route("/api/projects", get(list_projects).post(create_project))
        .route("/api/projects/:id", get(get_project).delete(delete_project))
        .route("/api/layouts", get(list_layouts).post(save_layout))
        .route("/api/layouts/:id", get(get_layout).delete(delete_layout))
}

async fn list_projects(State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.list_projects().await {
        Ok(projects) => (StatusCode::OK, Json(projects)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn create_project(
    State(state): State<AgentState>,
    Json(data): Json<CreateProject>,
) -> impl IntoResponse {
    match state.repo.create_project(data).await {
        Ok(project) => (StatusCode::CREATED, Json(project)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn get_project(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.get_project(&id).await {
        Ok(Some(project)) => (StatusCode::OK, Json(project)).into_response(),
        Ok(None) => not_found("Project not found"),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn delete_project(
    Path(id): Path<String>,
    State(state): State<AgentState>,
) -> impl IntoResponse {
    match state.repo.delete_project(&id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct SaveLayout {
    name: String,
    config_json: String,
}

async fn list_layouts(State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.list_layouts().await {
        Ok(layouts) => (StatusCode::OK, Json(layouts)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn save_layout(
    State(state): State<AgentState>,
    Json(data): Json<SaveLayout>,
) -> impl IntoResponse {
    match state.repo.save_layout(data.name, data.config_json).await {
        Ok(layout) => (StatusCode::CREATED, Json(layout)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn get_layout(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.get_layout(&id).await {
        Ok(Some(layout)) => (StatusCode::OK, Json(layout)).into_response(),
        Ok(None) => not_found("Layout not found"),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn delete_layout(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.delete_layout(&id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

fn error_response(message: &str) -> axum::response::Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": message}))).into_response()
}

fn not_found(message: &str) -> axum::response::Response {
    (StatusCode::NOT_FOUND, Json(json!({"error": message}))).into_response()
}
