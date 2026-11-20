use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};

use crate::{
    db,
    error::AppError,
    models::{ChatTaskDto, CreateChatTaskRequest, GlobalEvent, UpdateChatTaskRequest},
    state::AppState,
};

async fn broadcast_tasks_snapshot(state: &AppState, chat_id: &str) -> Result<Vec<ChatTaskDto>, AppError> {
    let tasks = db::tasks::list_chat_tasks(&state.db, chat_id).await?;
    state.broadcast_event(GlobalEvent::ChatTasksUpdated {
        chat_id: chat_id.to_string(),
        tasks: tasks.clone(),
    });
    Ok(tasks)
}

/// Lists all tasks belonging to chat `id`.
pub async fn list_tasks(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<ChatTaskDto>>, AppError> {
    let _ = db::chats::get_chat(&state.db, &id).await?;
    let tasks = db::tasks::list_chat_tasks(&state.db, &id).await?;
    Ok(Json(tasks))
}

/// Appends a new task to chat `id` and broadcasts the updated task list.
pub async fn create_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateChatTaskRequest>,
) -> Result<(StatusCode, Json<ChatTaskDto>), AppError> {
    let created = db::tasks::create_chat_task(&state.db, &id, &req.content).await?;
    let _ = broadcast_tasks_snapshot(&state, &id).await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// Updates `content` and/or `completed` on `task_id` inside chat `id`.
pub async fn update_task(
    State(state): State<AppState>,
    Path((id, task_id)): Path<(String, String)>,
    Json(req): Json<UpdateChatTaskRequest>,
) -> Result<Json<ChatTaskDto>, AppError> {
    let updated = db::tasks::update_chat_task(
        &state.db,
        &id,
        &task_id,
        req.content.as_deref(),
        req.completed,
    )
    .await?;
    let _ = broadcast_tasks_snapshot(&state, &id).await?;
    Ok(Json(updated))
}

/// Deletes `task_id` from chat `id` and broadcasts the updated task list.
pub async fn delete_task(
    State(state): State<AppState>,
    Path((id, task_id)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    let deleted = db::tasks::delete_chat_tasks(&state.db, &id, &[task_id]).await?;
    let _ = broadcast_tasks_snapshot(&state, &id).await?;
    Ok(Json(json!({ "deleted": deleted > 0 })))
}

/// Deletes all completed tasks in chat `id` and broadcasts the updated task list.
pub async fn clear_completed_tasks(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let _ = db::chats::get_chat(&state.db, &id).await?;
    let removed = db::tasks::clear_completed_chat_tasks(&state.db, &id).await?;
    let _ = broadcast_tasks_snapshot(&state, &id).await?;
    Ok(Json(json!({ "removed": removed })))
}
