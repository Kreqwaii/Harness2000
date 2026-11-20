use serde_json::Value;

use crate::{
    db,
    models::{ChatTaskDto, GlobalEvent},
    state::AppState,
};

fn format_tasks_checklist(
    header: &str,
    tasks: &[ChatTaskDto],
    waiting_reason: Option<&str>,
) -> String {
    let mut out = if tasks.is_empty() {
        format!("{header}\n(0 tasks)")
    } else {
        let completed_count = tasks.iter().filter(|t| t.completed).count();
        let mut s = format!(
            "{header}\nProgress: {completed_count}/{} completed\n",
            tasks.len()
        );
        for task in tasks {
            let mark = if task.completed { "x" } else { " " };
            let short_id = if task.id.len() >= 8 {
                &task.id[..8]
            } else {
                task.id.as_str()
            };
            s.push_str(&format!("- [{mark}] [{short_id}] {}\n", task.content));
        }
        s.trim_end().to_string()
    };

    if let Some(reason) = waiting_reason.map(str::trim).filter(|r| !r.is_empty()) {
        out.push_str(&format!(
            "\nTask auto-wakeup paused (waiting: {reason}) — auto-resumes on next wakeup."
        ));
    }

    out
}

fn collect_task_ids_arg(args: &Value) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if let Some(raw_id) = args.get("task_id") {
        if !raw_id.is_null() {
            let s = raw_id
                .as_str()
                .ok_or_else(|| "Parameter 'task_id' for Manage_Tasks must be a string".to_string())?
                .trim();
            if !s.is_empty() {
                out.push(s.to_string());
            }
        }
    }
    if let Some(raw_arr) = args.get("task_ids") {
        if !raw_arr.is_null() {
            let arr = raw_arr.as_array().ok_or_else(|| {
                "Parameter 'task_ids' for Manage_Tasks must be an array of strings".to_string()
            })?;
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| {
                        "Every entry in 'task_ids' for Manage_Tasks must be a string".to_string()
                    })?
                    .trim();
                if !s.is_empty() && !out.iter().any(|existing| existing == s) {
                    out.push(s.to_string());
                }
            }
        }
    }
    if out.is_empty() {
        return Err(
            "Missing required 'task_id' (or non-empty 'task_ids') for this Manage_Tasks action"
                .to_string(),
        );
    }
    Ok(out)
}

async fn refresh_and_broadcast(
    state: &AppState,
    chat_id: &str,
) -> Result<Vec<ChatTaskDto>, String> {
    let tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
        .await
        .map_err(|e| e.to_string())?;
    state.broadcast_event(GlobalEvent::ChatTasksUpdated {
        chat_id: chat_id.to_string(),
        tasks: tasks.clone(),
    });
    Ok(tasks)
}

/// Executes `Manage_Tasks` actions (`list`, `add`, `complete`, `reopen`, `update`, `delete`, `complete_all`, `clear_completed`, `wait`, `resume`).
pub async fn exec_manage_tasks(
    state: &AppState,
    chat_id: &str,
    args: &Value,
) -> Result<String, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter 'action' for Manage_Tasks".to_string())?;

    match action {
        "list" => {
            let tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                "Current chat tasks:",
                &tasks,
                waiting.as_deref(),
            ))
        }
        "wait" => {
            let reason = match args.get("reason") {
                None | Some(Value::Null) => "Waiting for external event".to_string(),
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        "Waiting for external event".to_string()
                    } else {
                        trimmed.to_string()
                    }
                }
                Some(_) => {
                    return Err(
                        "Optional parameter 'reason' for Manage_Tasks must be a string".to_string(),
                    );
                }
            };
            state.set_task_waiting(chat_id, reason.clone());
            let tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok(format_tasks_checklist(
                &format!(
                    "Paused task auto-wakeup (reason: {reason}). You may finish your turn now; task verification will auto-resume when a reply, timer, or message arrives."
                ),
                &tasks,
                Some(reason.as_str()),
            ))
        }
        "resume" => {
            let was_paused = state.clear_task_waiting(chat_id);
            let tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let header = if was_paused {
                "Resumed task auto-wakeup (cleared waiting pause)."
            } else {
                "Task auto-wakeup is already active (was not paused)."
            };
            Ok(format_tasks_checklist(header, &tasks, None))
        }
        "add" => {
            let mut items: Vec<String> = Vec::new();
            if let Some(raw_content) = args.get("content") {
                if !raw_content.is_null() {
                    let s = raw_content
                        .as_str()
                        .ok_or_else(|| {
                            "Parameter 'content' for Manage_Tasks must be a string".to_string()
                        })?
                        .trim();
                    if !s.is_empty() {
                        items.push(s.to_string());
                    }
                }
            }
            if let Some(raw_tasks) = args.get("tasks") {
                if !raw_tasks.is_null() {
                    let arr = raw_tasks.as_array().ok_or_else(|| {
                        "Parameter 'tasks' for Manage_Tasks must be an array of strings".to_string()
                    })?;
                    for entry in arr {
                        let s = entry
                            .as_str()
                            .ok_or_else(|| {
                                "Every entry in 'tasks' for Manage_Tasks must be a string"
                                    .to_string()
                            })?
                            .trim();
                        if !s.is_empty() {
                            items.push(s.to_string());
                        }
                    }
                }
            }
            if items.is_empty() {
                return Err(
                    "Manage_Tasks 'add' requires non-empty 'content' or 'tasks' array".to_string(),
                );
            }

            let created = db::tasks::create_chat_tasks_batch(&state.db, chat_id, &items)
                .await
                .map_err(|e| e.to_string())?;
            let all = refresh_and_broadcast(state, chat_id).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Added {} task(s).", created.len()),
                &all,
                waiting.as_deref(),
            ))
        }
        "complete" => {
            let ids = collect_task_ids_arg(args)?;
            let count = db::tasks::set_chat_tasks_completed(&state.db, chat_id, &ids, true)
                .await
                .map_err(|e| e.to_string())?;
            let all = refresh_and_broadcast(state, chat_id).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Marked {count} task(s) completed."),
                &all,
                waiting.as_deref(),
            ))
        }
        "reopen" => {
            let ids = collect_task_ids_arg(args)?;
            let count = db::tasks::set_chat_tasks_completed(&state.db, chat_id, &ids, false)
                .await
                .map_err(|e| e.to_string())?;
            let all = refresh_and_broadcast(state, chat_id).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Reopened {count} task(s)."),
                &all,
                waiting.as_deref(),
            ))
        }
        "update" => {
            let task_id = args
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "Manage_Tasks 'update' requires string parameter 'task_id'".to_string()
                })?;
            let content = match args.get("content") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => {
                    return Err("Parameter 'content' for Manage_Tasks must be a string".to_string());
                }
            };
            let completed = match args.get("completed") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => {
                    return Err(
                        "Parameter 'completed' for Manage_Tasks must be a boolean".to_string(),
                    );
                }
            };
            if content.is_none() && completed.is_none() {
                return Err(
                    "Manage_Tasks 'update' requires 'content' and/or 'completed'".to_string(),
                );
            }

            let updated =
                db::tasks::update_chat_task(&state.db, chat_id, task_id, content, completed)
                    .await
                    .map_err(|e| e.to_string())?;
            let all = refresh_and_broadcast(state, chat_id).await?;
            let short_id = if updated.id.len() >= 8 {
                &updated.id[..8]
            } else {
                updated.id.as_str()
            };
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Updated task [{short_id}]."),
                &all,
                waiting.as_deref(),
            ))
        }
        "delete" => {
            let ids = collect_task_ids_arg(args)?;
            let deleted = db::tasks::delete_chat_tasks(&state.db, chat_id, &ids)
                .await
                .map_err(|e| e.to_string())?;
            let all = refresh_and_broadcast(state, chat_id).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Deleted {deleted} task(s)."),
                &all,
                waiting.as_deref(),
            ))
        }
        "complete_all" => {
            let count = db::tasks::set_all_chat_tasks_completed(&state.db, chat_id, true)
                .await
                .map_err(|e| e.to_string())?;
            let all = refresh_and_broadcast(state, chat_id).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Marked all ({count}) task(s) completed."),
                &all,
                waiting.as_deref(),
            ))
        }
        "clear_completed" => {
            let removed = db::tasks::clear_completed_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let all = refresh_and_broadcast(state, chat_id).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Cleared {removed} completed task(s)."),
                &all,
                waiting.as_deref(),
            ))
        }
        other => Err(format!(
            "Unsupported Manage_Tasks action '{other}'. Expected one of: list, add, complete, reopen, update, delete, complete_all, clear_completed, wait, resume"
        )),
    }
}
