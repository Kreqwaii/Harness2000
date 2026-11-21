use std::collections::HashMap;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::AppError;

fn default_transport() -> String {
    "stdio".to_string()
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServerRecord {
    pub id: String,
    pub name: String,
    pub transport: String,
    pub enabled: bool,
    pub command: String,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub cwd: String,
    pub url: String,
    pub headers: HashMap<String, String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMcpServerInput {
    pub name: String,
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateMcpServerInput {
    pub name: Option<String>,
    pub transport: Option<String>,
    pub enabled: Option<bool>,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub env: Option<HashMap<String, String>>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: Option<HashMap<String, String>>,
}

#[derive(sqlx::FromRow)]
struct McpServerRow {
    id: String,
    name: String,
    transport: String,
    enabled: i64,
    command: String,
    args_json: String,
    env_json: String,
    cwd: String,
    url: String,
    headers_json: String,
    created_at: String,
    updated_at: String,
}

impl From<McpServerRow> for McpServerRecord {
    fn from(row: McpServerRow) -> Self {
        let args = serde_json::from_str(&row.args_json).unwrap_or_default();
        let env = serde_json::from_str(&row.env_json).unwrap_or_default();
        let headers = serde_json::from_str(&row.headers_json).unwrap_or_default();
        Self {
            id: row.id,
            name: row.name,
            transport: row.transport,
            enabled: row.enabled != 0,
            command: row.command,
            args,
            env,
            cwd: row.cwd,
            url: row.url,
            headers,
            created_at: row.created_at,
            updated_at: row.updated_at,
        }
    }
}

fn normalize_name(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest(
            "MCP server name cannot be empty".to_string(),
        ));
    }
    Ok(trimmed.to_string())
}

fn normalize_transport(raw: &str) -> Result<String, AppError> {
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "stdio" => Ok("stdio".to_string()),
        "http"
        | "https"
        | "sse"
        | "streamable-http"
        | "streamable_http"
        | "streamablehttp"
        | "http-stream"
        | "http_stream" => Ok("http".to_string()),
        other => Err(AppError::BadRequest(format!(
            "Unsupported MCP transport '{other}'; expected 'stdio', 'http', 'sse', or 'streamable-http'"
        ))),
    }
}

fn map_write_error(err: sqlx::Error, name: &str) -> AppError {
    if let sqlx::Error::Database(ref db_err) = err {
        if db_err.is_unique_violation() || db_err.message().contains("UNIQUE constraint failed") {
            return AppError::Conflict(format!("MCP server '{name}' already exists"));
        }
    }
    AppError::Database(err)
}

pub async fn list_mcp_servers(pool: &SqlitePool) -> Result<Vec<McpServerRecord>, AppError> {
    let rows = sqlx::query_as::<_, McpServerRow>(
        r#"
        SELECT id, name, transport, enabled, command, args_json, env_json, cwd, url, headers_json, created_at, updated_at
        FROM mcp_servers
        ORDER BY created_at ASC, name ASC
        "#,
    )
    .fetch_all(pool)
    .await?;

    Ok(rows.into_iter().map(McpServerRecord::from).collect())
}

pub async fn get_mcp_server(pool: &SqlitePool, id: &str) -> Result<McpServerRecord, AppError> {
    let row = sqlx::query_as::<_, McpServerRow>(
        r#"
        SELECT id, name, transport, enabled, command, args_json, env_json, cwd, url, headers_json, created_at, updated_at
        FROM mcp_servers
        WHERE id = ?
        "#,
    )
    .bind(id)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| AppError::NotFound(format!("MCP server '{id}' not found")))?;

    Ok(McpServerRecord::from(row))
}

pub async fn create_mcp_server(
    pool: &SqlitePool,
    input: CreateMcpServerInput,
) -> Result<McpServerRecord, AppError> {
    let name = normalize_name(&input.name)?;
    let transport = normalize_transport(&input.transport)?;
    let command = input.command.trim().to_string();
    let cwd = input.cwd.trim().to_string();
    let url = input.url.trim().to_string();
    let args_json =
        serde_json::to_string(&input.args).map_err(|e| AppError::Internal(e.to_string()))?;
    let env_json =
        serde_json::to_string(&input.env).map_err(|e| AppError::Internal(e.to_string()))?;
    let headers_json =
        serde_json::to_string(&input.headers).map_err(|e| AppError::Internal(e.to_string()))?;

    let id = Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339();
    let enabled_int: i64 = if input.enabled { 1 } else { 0 };

    sqlx::query(
        r#"
        INSERT INTO mcp_servers (
            id, name, transport, enabled, command, args_json, env_json, cwd, url, headers_json, created_at, updated_at
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(&id)
    .bind(&name)
    .bind(&transport)
    .bind(enabled_int)
    .bind(&command)
    .bind(&args_json)
    .bind(&env_json)
    .bind(&cwd)
    .bind(&url)
    .bind(&headers_json)
    .bind(&now)
    .bind(&now)
    .execute(pool)
    .await
    .map_err(|err| map_write_error(err, &name))?;

    Ok(McpServerRecord {
        id,
        name,
        transport,
        enabled: input.enabled,
        command,
        args: input.args,
        env: input.env,
        cwd,
        url,
        headers: input.headers,
        created_at: now.clone(),
        updated_at: now,
    })
}

pub async fn update_mcp_server(
    pool: &SqlitePool,
    id: &str,
    input: UpdateMcpServerInput,
) -> Result<McpServerRecord, AppError> {
    let existing = get_mcp_server(pool, id).await?;

    let name = match input.name {
        Some(v) => normalize_name(&v)?,
        None => existing.name,
    };
    let transport = match input.transport {
        Some(v) => normalize_transport(&v)?,
        None => existing.transport,
    };
    let enabled = input.enabled.unwrap_or(existing.enabled);
    let command = input
        .command
        .map(|v| v.trim().to_string())
        .unwrap_or(existing.command);
    let args = input.args.unwrap_or(existing.args);
    let env = input.env.unwrap_or(existing.env);
    let cwd = input
        .cwd
        .map(|v| v.trim().to_string())
        .unwrap_or(existing.cwd);
    let url = input
        .url
        .map(|v| v.trim().to_string())
        .unwrap_or(existing.url);
    let headers = input.headers.unwrap_or(existing.headers);

    let args_json =
        serde_json::to_string(&args).map_err(|e| AppError::Internal(e.to_string()))?;
    let env_json = serde_json::to_string(&env).map_err(|e| AppError::Internal(e.to_string()))?;
    let headers_json =
        serde_json::to_string(&headers).map_err(|e| AppError::Internal(e.to_string()))?;
    let updated_at = Utc::now().to_rfc3339();
    let enabled_int: i64 = if enabled { 1 } else { 0 };

    let result = sqlx::query(
        r#"
        UPDATE mcp_servers
        SET name = ?, transport = ?, enabled = ?, command = ?, args_json = ?, env_json = ?,
            cwd = ?, url = ?, headers_json = ?, updated_at = ?
        WHERE id = ?
        "#,
    )
    .bind(&name)
    .bind(&transport)
    .bind(enabled_int)
    .bind(&command)
    .bind(&args_json)
    .bind(&env_json)
    .bind(&cwd)
    .bind(&url)
    .bind(&headers_json)
    .bind(&updated_at)
    .bind(id)
    .execute(pool)
    .await
    .map_err(|err| map_write_error(err, &name))?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("MCP server '{id}' not found")));
    }

    Ok(McpServerRecord {
        id: existing.id,
        name,
        transport,
        enabled,
        command,
        args,
        env,
        cwd,
        url,
        headers,
        created_at: existing.created_at,
        updated_at,
    })
}

pub async fn delete_mcp_server(pool: &SqlitePool, id: &str) -> Result<(), AppError> {
    let result = sqlx::query("DELETE FROM mcp_servers WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("MCP server '{id}' not found")));
    }

    Ok(())
}
