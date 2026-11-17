use std::collections::{HashMap, HashSet};

use chrono::Utc;
use harness2000_logging::mask_secret;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::AppError;
use crate::models::{ProviderDto, ProviderRecord, UpdateProviderRequest};

#[derive(sqlx::FromRow)]
struct ProviderModelRow {
    provider_id: String,
    model_id: String,
}

fn to_provider_dto(record: ProviderRecord, selected_models: Vec<String>) -> ProviderDto {
    let has_api_key = !record.api_key.trim().is_empty();
    let api_key_masked = mask_secret(&record.api_key);
    ProviderDto {
        id: record.id,
        name: record.name,
        base_url: record.base_url,
        api_key_masked,
        has_api_key,
        selected_models,
        created_at: record.created_at,
    }
}

async fn list_selected_models(
    pool: &SqlitePool,
    provider_id: &str,
) -> Result<Vec<String>, AppError> {
    let models = sqlx::query_scalar::<_, String>(
        "SELECT model_id FROM provider_models WHERE provider_id = ? ORDER BY rowid ASC",
    )
    .bind(provider_id)
    .fetch_all(pool)
    .await?;

    Ok(models)
}

/// Lists all configured providers along with their ordered selected models.
pub async fn list_providers(pool: &SqlitePool) -> Result<Vec<ProviderDto>, AppError> {
    let records = sqlx::query_as::<_, ProviderRecord>(
        "SELECT id, name, base_url, api_key, created_at FROM providers ORDER BY created_at ASC, rowid ASC",
    )
    .fetch_all(pool)
    .await?;

    let model_rows = sqlx::query_as::<_, ProviderModelRow>(
        "SELECT provider_id, model_id FROM provider_models ORDER BY rowid ASC",
    )
    .fetch_all(pool)
    .await?;

    let mut models_by_provider: HashMap<String, Vec<String>> = HashMap::new();
    for row in model_rows {
        models_by_provider
            .entry(row.provider_id)
            .or_default()
            .push(row.model_id);
    }

    let providers = records
        .into_iter()
        .map(|record| {
            let selected = models_by_provider.remove(&record.id).unwrap_or_default();
            to_provider_dto(record, selected)
        })
        .collect();

    Ok(providers)
}

/// Fetches a raw provider row including the unmasked API key.
pub async fn get_provider_record(pool: &SqlitePool, id: &str) -> Result<ProviderRecord, AppError> {
    sqlx::query_as::<_, ProviderRecord>(
        "SELECT id, name, base_url, api_key, created_at FROM providers WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("Provider '{id}' not found")))
}

/// Fetches a masked public provider DTO by ID.
#[allow(dead_code)]
pub async fn get_provider_dto(pool: &SqlitePool, id: &str) -> Result<ProviderDto, AppError> {
    let record = get_provider_record(pool, id).await?;
    let selected_models = list_selected_models(pool, id).await?;
    Ok(to_provider_dto(record, selected_models))
}

/// Creates a new OpenAI-compatible provider record.
pub async fn create_provider(
    pool: &SqlitePool,
    name: &str,
    base_url: &str,
    api_key: &str,
) -> Result<ProviderDto, AppError> {
    let id = Uuid::new_v4().to_string();
    let created_at = Utc::now().to_rfc3339();
    let name = name.trim().to_string();
    let base_url = base_url.trim().to_string();
    let api_key = api_key.trim().to_string();

    let _write_guard = crate::db::acquire_write_guard().await;
    sqlx::query(
        "INSERT INTO providers (id, name, base_url, api_key, created_at) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(&base_url)
    .bind(&api_key)
    .bind(&created_at)
    .execute(pool)
    .await?;

    let record = ProviderRecord {
        id,
        name,
        base_url,
        api_key,
        created_at,
    };
    Ok(to_provider_dto(record, Vec::new()))
}

/// Updates provider fields, preserving the existing API key when the incoming key is omitted or blank.
pub async fn update_provider(
    pool: &SqlitePool,
    id: &str,
    req: &UpdateProviderRequest,
) -> Result<ProviderDto, AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let mut record = get_provider_record(pool, id).await?;

    if let Some(ref name) = req.name {
        record.name = name.trim().to_string();
    }
    if let Some(ref base_url) = req.base_url {
        record.base_url = base_url.trim().to_string();
    }
    if let Some(ref api_key) = req.api_key {
        let trimmed = api_key.trim();
        if !trimmed.is_empty() {
            record.api_key = trimmed.to_string();
        }
    }

    sqlx::query("UPDATE providers SET name = ?, base_url = ?, api_key = ? WHERE id = ?")
        .bind(&record.name)
        .bind(&record.base_url)
        .bind(&record.api_key)
        .bind(id)
        .execute(pool)
        .await?;

    let selected_models = list_selected_models(pool, id).await?;
    Ok(to_provider_dto(record, selected_models))
}

/// Deletes a provider by ID.
pub async fn delete_provider(pool: &SqlitePool, id: &str) -> Result<(), AppError> {
    let _write_guard = crate::db::acquire_write_guard().await;
    let result = sqlx::query("DELETE FROM providers WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Provider '{id}' not found")));
    }

    Ok(())
}

/// Replaces a provider's selected models inside a transaction while deduplicating and preserving order.
pub async fn replace_selected_models(
    pool: &SqlitePool,
    provider_id: &str,
    models: &[String],
) -> Result<Vec<String>, AppError> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(models.len());
    for model in models {
        let trimmed = model.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            deduped.push(trimmed.to_string());
        }
    }

    let _write_guard = crate::db::acquire_write_guard().await;
    let mut tx = pool.begin().await?;

    let updated = sqlx::query("UPDATE providers SET created_at = created_at WHERE id = ?")
        .bind(provider_id)
        .execute(&mut *tx)
        .await?;

    if updated.rows_affected() == 0 {
        return Err(AppError::NotFound(format!(
            "Provider '{provider_id}' not found"
        )));
    }

    sqlx::query("DELETE FROM provider_models WHERE provider_id = ?")
        .bind(provider_id)
        .execute(&mut *tx)
        .await?;

    let now = Utc::now().to_rfc3339();
    for model_id in &deduped {
        sqlx::query(
            "INSERT INTO provider_models (provider_id, model_id, created_at) VALUES (?, ?, ?)",
        )
        .bind(provider_id)
        .bind(model_id)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(deduped)
}

/// Picks the oldest provider and its first selected model, or `(None, "")` when none exist.
pub async fn pick_default_provider_model(
    pool: &SqlitePool,
) -> Result<(Option<String>, String), AppError> {
    let provider_id: Option<String> =
        sqlx::query_scalar("SELECT id FROM providers ORDER BY created_at ASC, rowid ASC LIMIT 1")
            .fetch_optional(pool)
            .await?;

    let Some(pid) = provider_id else {
        return Ok((None, String::new()));
    };

    let model_id: Option<String> = sqlx::query_scalar(
        "SELECT model_id FROM provider_models WHERE provider_id = ? ORDER BY rowid ASC LIMIT 1",
    )
    .bind(&pid)
    .fetch_optional(pool)
    .await?;

    Ok((Some(pid), model_id.unwrap_or_default()))
}
