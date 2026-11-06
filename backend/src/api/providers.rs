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
use crate::db::{CreateProvider, Repository, UpdateProvider};
use crate::events::HarnessEvent;

pub fn router() -> Router<AgentState> {
    Router::new()
        .route("/api/providers", get(list_providers).post(create_provider))
        .route(
            "/api/providers/:id",
            get(get_provider).put(update_provider).delete(delete_provider),
        )
        .route("/api/providers/:id/models", get(list_upstream_models).put(set_selected_models))
        .route("/api/providers/:id/selected-models", get(get_selected_models))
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

fn bad_gateway(message: &str) -> axum::response::Response {
    (StatusCode::BAD_GATEWAY, Json(json!({"error": message}))).into_response()
}

#[derive(Deserialize)]
struct UpstreamModels {
    data: Vec<UpstreamModel>,
}

#[derive(Deserialize)]
struct UpstreamModel {
    id: String,
}

/// GET /api/providers/:id/models — proxy GET {base_url}/v1/models.
async fn list_upstream_models(
    Path(id): Path<String>,
    State(state): State<AgentState>,
) -> axum::response::Response {
    let Some(provider) = state.repo.get_provider(&id).await.ok().flatten() else {
        return error_response("Provider not found");
    };

    let url = {
        let base = provider.base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{}/models", base)
        } else {
            format!("{}/v1/models", base)
        }
    };

    let response = match state
        .orchestrator
        .llm()
        .http()
        .get(&url)
        .bearer_auth(&provider.api_key)
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return bad_gateway(&format!("Failed to reach provider: {}", e)),
    };

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return bad_gateway(&format!("Provider models error {}: {}", status, body));
    }

    match response.json::<UpstreamModels>().await {
        Ok(parsed) => {
            let models: Vec<_> = parsed.data.into_iter().map(|m| json!({ "id": m.id })).collect();
            (StatusCode::OK, Json(models)).into_response()
        }
        Err(e) => bad_gateway(&format!("Failed to parse provider response: {}", e)),
    }
}

#[derive(Deserialize)]
struct SetModelsRequest {
    models: Vec<String>,
}

/// PUT /api/providers/:id/models — replace the saved model list.
async fn set_selected_models(
    Path(id): Path<String>,
    State(state): State<AgentState>,
    Json(data): Json<SetModelsRequest>,
) -> impl IntoResponse {
    match state.repo.set_provider_models(&id, &data.models).await {
        Ok(_) => {
            state.orchestrator.publish_event(HarnessEvent::ProviderChanged { provider_id: id });
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => error_response(&e.to_string()),
    }
}

/// GET /api/providers/:id/selected-models — saved model ids.
async fn get_selected_models(
    Path(id): Path<String>,
    State(state): State<AgentState>,
) -> impl IntoResponse {
    match state.repo.list_provider_models(&id).await {
        Ok(models) => (StatusCode::OK, Json(models)).into_response(),
        Err(e) => error_response(&e.to_string()),
    }
}

// Keep Repository import used (state exposes it).
#[allow(unused)]
fn _assert_repo(_: Repository) {}
