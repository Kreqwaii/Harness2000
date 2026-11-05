use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde_json::json;

use super::agents::AgentState;
use crate::db::{CreateProvider, Repository, UpdateProvider};
use crate::events::HarnessEvent;

pub fn router() -> Router<AgentState> {
    Router::new()
        .route("/api/providers", get(list_providers).post(create_provider))
        .route(
            "/api/providers/:id",
            get(get_provider).put(update_provider).delete(delete_provider),
        )
}

async fn list_providers(State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.list_providers().await {
        Ok(providers) => (StatusCode::OK, Json(providers)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn get_provider(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.get_provider(&id).await {
        Ok(Some(provider)) => (StatusCode::OK, Json(provider)).into_response(),
        Ok(None) => error_response("Provider not found"),
        Err(e) => error_response(&e.to_string()),
    }
}

async fn create_provider(
    State(state): State<AgentState>,
    Json(data): Json<CreateProvider>,
) -> impl IntoResponse {
    match state.repo.create_provider(data).await {
        Ok(provider) => {
            state.orchestrator.publish_event(HarnessEvent::ProviderChanged {
                provider_id: provider.id.clone(),
            });
            (StatusCode::CREATED, Json(provider)).into_response()
        }
        Err(e) => error_response(&e.to_string()),
    }
}

async fn delete_provider(Path(id): Path<String>, State(state): State<AgentState>) -> impl IntoResponse {
    match state.repo.delete_provider(&id).await {
        Ok(_) => {
            state.orchestrator.publish_event(HarnessEvent::ProviderChanged {
                provider_id: id,
            });
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => error_response(&e.to_string()),
    }
}

async fn update_provider(
    Path(id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<UpdateProvider>,
) -> impl IntoResponse {
    let name = data.name.trim().to_string();
    let base_url = data.base_url.trim().to_string();
    if name.is_empty() || base_url.is_empty() {
        return error_response("Name and base URL are required");
    }
    match state
        .repo
        .update_provider(&id, UpdateProvider { name, base_url, api_key: data.api_key })
        .await
    {
        Ok(_) => {
            state.orchestrator.publish_event(HarnessEvent::ProviderChanged {
                provider_id: id,
            });
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => error_response(&e.to_string()),
    }
}

fn error_response(message: &str) -> axum::response::Response {
    (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"error": message}))).into_response()
}

// Keep Repository import used (state exposes it).
#[allow(unused)]
fn _assert_repo(_: Repository) {}
