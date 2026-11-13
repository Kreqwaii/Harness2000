use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::{
    db,
    error::AppError,
    llm,
    models::{
        CreateProviderRequest, ProviderDto, UpdateProviderModelsRequest, UpdateProviderRequest,
    },
    state::AppState,
};

/// Lists all configured providers with masked API keys and selected models.
pub async fn list_providers(State(state): State<AppState>) -> Result<Json<Vec<ProviderDto>>, AppError> {
    let providers = db::providers::list_providers(&state.db).await?;
    Ok(Json(providers))
}

/// Validates and creates a new OpenAI-compatible provider.
pub async fn create_provider(
    State(state): State<AppState>,
    Json(req): Json<CreateProviderRequest>,
) -> Result<(StatusCode, Json<ProviderDto>), AppError> {
    let name = req.name.trim();
    if name.is_empty() {
        return Err(AppError::BadRequest("Provider name cannot be empty".into()));
    }

    let base_url = llm::client::normalize_base_url(&req.base_url)?;

    let api_key = req.api_key.trim();
    if api_key.is_empty() {
        return Err(AppError::BadRequest("API key cannot be empty".into()));
    }

    let provider = db::providers::create_provider(&state.db, name, &base_url, api_key).await?;
    tracing::info!(provider_id = %provider.id, name = %provider.name, "Created provider");
    Ok((StatusCode::CREATED, Json(provider)))
}

/// Validates provided fields and updates an existing provider.
pub async fn update_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(mut req): Json<UpdateProviderRequest>,
) -> Result<Json<ProviderDto>, AppError> {
    if let Some(name) = req.name.take() {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(AppError::BadRequest("Provider name cannot be empty".into()));
        }
        req.name = Some(trimmed.to_string());
    }

    if let Some(base_url) = req.base_url.take() {
        req.base_url = Some(llm::client::normalize_base_url(&base_url)?);
    }

    if let Some(api_key) = req.api_key.take() {
        let trimmed = api_key.trim();
        if !trimmed.is_empty() {
            req.api_key = Some(trimmed.to_string());
        }
    }

    let provider = db::providers::update_provider(&state.db, &id, &req).await?;
    tracing::info!(provider_id = %provider.id, "Updated provider");
    Ok(Json(provider))
}

/// Deletes a provider by id.
pub async fn delete_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    db::providers::delete_provider(&state.db, &id).await?;
    tracing::info!(provider_id = %id, "Deleted provider");
    Ok(Json(json!({ "ok": true })))
}

/// Fetches available model ids from the provider's `/models` endpoint.
pub async fn fetch_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let provider = db::providers::get_provider_record(&state.db, &id).await?;
    let models =
        llm::client::fetch_models(&state.http, &provider.base_url, &provider.api_key).await?;
    Ok(Json(json!({ "models": models })))
}

/// Persists the user's selected model ids for a provider.
pub async fn save_selected_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateProviderModelsRequest>,
) -> Result<Json<Value>, AppError> {
    let selected =
        db::providers::replace_selected_models(&state.db, &id, &req.selected_models).await?;
    tracing::info!(provider_id = %id, count = selected.len(), "Updated selected models");
    Ok(Json(json!({ "selected_models": selected })))
}
