use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

use crate::db::{CreateAgent, Repository, UpdateAgentConfig};
use crate::events::HarnessEvent;
use crate::orchestrator::Orchestrator;

/// Shared application state for all API routes.
#[derive(Clone)]
pub struct AgentState {
    pub repo: Repository,
    pub orchestrator: Orchestrator,
}

pub fn router() -> Router<AgentState> {
    Router::new()
        .route("/api/agents", get(list_agents).post(create_agent))
        .route(
            "/api/agents/:id",
            get(get_agent).patch(patch_agent).delete(delete_agent),
        )
        .route("/api/agents/:id/status", post(update_status))
        .route("/api/agents/:id/rename", post(rename_agent))
        .route(
            "/api/agents/:id/conversation",
            get(get_conversation).delete(clear_conversation),
        )
        .route("/api/agents/:id/rewind", post(rewind_conversation))
        .route("/api/agents/:id/stop", post(stop_agent))
}

#[derive(Deserialize)]
struct RewindRequest {
    message_id: String,
}

/// Rewind conversation to a user message: the message itself and everything after
/// it is deleted; its content is returned so the UI can put it back into the input box.
async fn rewind_conversation(
    Path(id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<RewindRequest>,
) -> impl IntoResponse {
    match state.repo.rewind_conversation(&id, &data.message_id).await {
        Ok(content) => {
            state.orchestrator.publish_event(HarnessEvent::ConversationRewound {
                agent_id: id,
                message_id: data.message_id,
            });
            (StatusCode::OK, Json(json!({ "content": content }))).into_response()
        }
        Err(e) => error_response(&e.to_string()),
    }
}

/// POST /api/agents/:id/stop — abort the agent's running generation immediately.
async fn stop_agent(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    state.orchestrator.request_stop(&id).await;
    StatusCode::NO_CONTENT
}

#[derive(Deserialize)]
struct ListQuery {
    project_id: Option<String>,
}

async fn list_agents(
    State(state): State<AgentState>,
    Query(query): Query<ListQuery>,
) -> impl IntoResponse {
    match state.repo.list_agents(query.project_id.as_deref()).await {
        Ok(agents) => (StatusCode::OK, Json(agents)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn get_agent(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.get_agent(&id).await {
        Ok(Some(agent)) => (StatusCode::OK, Json(agent)).into_response(),
        Ok(None) => not_found("Agent not found"),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn create_agent(
    State(state): State<AgentState>,
    Json(data): Json<CreateAgent>,
) -> impl IntoResponse {
    match state.orchestrator.create_agent(data).await {
        Ok(agent) => (StatusCode::CREATED, Json(agent)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct AgentPatch {
    model: Option<String>,
    reasoning: Option<String>,
    project_id: Option<String>,
    tools_mode: Option<String>,
}

/// PATCH /api/agents/:id — update model, reasoning and (until the first message)
/// the bound project. The project locks once the conversation has any message.
async fn patch_agent(
    Path(id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<AgentPatch>,
) -> impl IntoResponse {
    if let Some(r) = &data.reasoning {
        if !matches!(r.as_str(), "low" | "medium" | "high") {
            return error_response("Reasoning must be low, medium or high");
        }
    }
    if let Some(m) = &data.tools_mode {
        if !matches!(m.as_str(), "standard" | "omni") {
            return error_response("tools_mode must be standard or omni");
        }
    }
    if let Some(p) = &data.project_id {
        // Reject unknown projects, and lock the binding once messages exist.
        match state.repo.get_project(p).await {
            Ok(Some(_)) => {}
            Ok(None) => return error_response("Project not found"),
            Err(e) => return error_response(&e.to_string()),
        }
        let has_messages = state
            .repo
            .get_conversation(&id)
            .await
            .map(|m| !m.is_empty())
            .unwrap_or(true);
        if has_messages {
            return error_response("Project is locked after the first message");
        }
    }
    let patch = UpdateAgentConfig {
        model: data.model,
        reasoning: data.reasoning,
        project_id: data.project_id,
        tools_mode: data.tools_mode,
    };
    match state.orchestrator.update_agent_config(&id, &patch).await {
        Ok(agent) => (StatusCode::OK, Json(agent)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn delete_agent(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    match state.orchestrator.delete_agent(&id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct StatusUpdate {
    status: String,
}

async fn update_status(
    Path(id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<StatusUpdate>,
) -> impl IntoResponse {
    match state.orchestrator.set_status(&id, &data.status).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

#[derive(Deserialize)]
struct RenameRequest {
    name: String,
}

/// POST /api/agents/:id/rename — change the agent (chat) display name.
async fn rename_agent(
    Path(id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<RenameRequest>,
) -> impl IntoResponse {
    let name = data.name.trim().to_string();
    if name.is_empty() {
        return error_response("Name must not be empty");
    }
    match state.orchestrator.rename_agent(&id, &name).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn get_conversation(
    Path(id): Path<String>,
    State(state): State<AgentState>,
) -> impl IntoResponse {
    match state.repo.get_conversation(&id).await {
        Ok(messages) => (StatusCode::OK, Json(messages)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn clear_conversation(
    Path(id): Path<String>,
    State(state): State<AgentState>,
) -> impl IntoResponse {
    match state.repo.delete_conversation(&id).await {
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
