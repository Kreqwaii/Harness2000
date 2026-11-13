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
    let name = data.name.trim().to_string();
    if name.is_empty() {
        return bad_request("Name is required");
    }
    let base_url = match validate_base_url(&data.base_url) {
        Ok(url) => url,
        Err(e) => return bad_request(&e),
    };

    let provider = CreateProvider { name, base_url, api_key: data.api_key.trim().to_string() };
    match state.repo.create_provider(provider).await {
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
            state.orchestrator.invalidate_provider(&id).await;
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
    if name.is_empty() {
        return bad_request("Name is required");
    }
    let base_url = match validate_base_url(&data.base_url) {
        Ok(url) => url,
        Err(e) => return bad_request(&e),
    };
    match state
        .repo
        .update_provider(&id, UpdateProvider { name, base_url, api_key: data.api_key.trim().to_string() })
        .await
    {
        Ok(_) => {
            state.orchestrator.invalidate_provider(&id).await;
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

fn bad_request(message: &str) -> axum::response::Response {
    (StatusCode::BAD_REQUEST, Json(json!({"error": message}))).into_response()
}

/// A base URL is one `http(s)` URL. Pasted pairs of URLs, stray spaces or a
/// missing scheme used to reach the database untouched, and every later request
/// failed with an unrelated 404 that pointed at the wrong thing.
pub(crate) fn validate_base_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    if url.is_empty() {
        return Err("Base URL is required".to_string());
    }
    if url.chars().any(char::is_whitespace) {
        return Err(format!(
            "Base URL must be a single URL without spaces, got: {}",
            url
        ));
    }
    let host = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    match host {
        Some(host) if !host.trim_matches('/').is_empty() => {}
        Some(_) => return Err(format!("Base URL has no host: {}", url)),
        None => {
            return Err(format!(
                "Base URL must start with http:// or https://, got: {}",
                url
            ))
        }
    }
    Ok(url.trim_end_matches('/').to_string())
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

/// GET /api/providers/:id/models — proxy the provider's model list.
/// Providers disagree on the path (`/models` vs `/v1/models`), so every candidate
/// is probed and the first successful one wins; only then is an error reported.
async fn list_upstream_models(
    Path(id): Path<String>,
    State(state): State<AgentState>,
) -> axum::response::Response {
    let Some(provider) = state.repo.get_provider(&id).await.ok().flatten() else {
        return error_response("Provider not found");
    };

    let client = state.orchestrator.llm().http();
    let mut failures: Vec<String> = Vec::new();

    for url in crate::llm::client::models_urls(&provider.base_url) {
        let response = match client
            .get(&url)
            .timeout(crate::llm::client::MODELS_TIMEOUT)
            .bearer_auth(&provider.api_key)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("{} → {}", url, e));
                continue;
            }
        };

        let status = response.status();
        if !status.is_success() {
            // 404 on one path is expected; try the next candidate.
            let body = response.text().await.unwrap_or_default();
            failures.push(format!("{} → HTTP {} {}", url, status, body.trim()));
            if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
                // Auth problems will not improve on another path.
                return bad_gateway(&format!("Provider rejected the API key ({}): {}", status, body.trim()));
            }
            continue;
        }

        match response.json::<UpstreamModels>().await {
            Ok(parsed) => {
                let models: Vec<_> = parsed.data.into_iter().map(|m| json!({ "id": m.id })).collect();
                return (StatusCode::OK, Json(models)).into_response();
            }
            Err(e) => failures.push(format!("{} → unparsable response: {}", url, e)),
        }
    }

    bad_gateway(&format!(
        "Could not list models. Tried: {}",
        failures.join("; ")
    ))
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
