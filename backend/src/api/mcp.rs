use axum::{
    extract::{Path, State},
    Json,
};
use serde_json::{json, Value};

use crate::{
    db::mcp::{
        create_mcp_server, delete_mcp_server, get_mcp_server, update_mcp_server,
        CreateMcpServerInput, UpdateMcpServerInput,
    },
    error::AppError,
    mcp::McpServerDto,
    state::AppState,
};

pub async fn list_servers(State(state): State<AppState>) -> Result<Json<Vec<McpServerDto>>, AppError> {
    let dtos = state.mcp.list_server_dtos().await?;
    Ok(Json(dtos))
}

pub async fn create_server(
    State(state): State<AppState>,
    Json(req): Json<CreateMcpServerInput>,
) -> Result<Json<McpServerDto>, AppError> {
    let record = create_mcp_server(&state.db, req).await?;
    if record.enabled {
        let _ = state.mcp.refresh_server(&record).await;
    }
    let dto = state.mcp.get_server_dto(&record.id).await?;
    Ok(Json(dto))
}

pub async fn update_server(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateMcpServerInput>,
) -> Result<Json<McpServerDto>, AppError> {
    let record = update_mcp_server(&state.db, &id, req).await?;
    if record.enabled {
        let _ = state.mcp.refresh_server(&record).await;
    } else {
        state.mcp.remove_server(&record.id);
    }
    let dto = state.mcp.get_server_dto(&record.id).await?;
    Ok(Json(dto))
}

pub async fn delete_server(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    state.mcp.remove_server(&id);
    delete_mcp_server(&state.db, &id).await?;
    Ok(Json(json!({ "ok": true })))
}

pub async fn reconnect_server(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<McpServerDto>, AppError> {
    let record = get_mcp_server(&state.db, &id).await?;
    if record.enabled {
        let _ = state.mcp.refresh_server(&record).await;
    } else {
        state.mcp.remove_server(&record.id);
    }
    let dto = state.mcp.get_server_dto(&record.id).await?;
    Ok(Json(dto))
}
