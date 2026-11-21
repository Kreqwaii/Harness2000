use serde_json::Value;

use crate::{
    api::tasks::broadcast_tasks_snapshot,
    db::{
        self,
        tasks::{
            default_chat_task_state, sanitize_optional_note, PHASE_READY, PHASE_REOPENED,
            PHASE_VERIFIED, PHASE_VERIFYING, PHASE_WAITING, PHASE_WORKING, VERIFY_PASSED,
            VERIFY_PENDING, VERIFY_REOPENED, VERIFY_RUNNING,
        },
    },
    models::{ChatTaskDto, ChatTaskStateDto},
    state::AppState,
};

fn format_tasks_checklist(
    header: &str,
    tasks: &[ChatTaskDto],
    state: Option<&ChatTaskStateDto>,
    waiting_reason: Option<&str>,
) -> String {
    let mut out = String::from(header);
    if let Some(st) = state {
        out.push_str(&format!(
            "\nAutopilot phase: {} | Final verification: {}",
            st.phase, st.verify_status
        ));
        if st.verify_pass_count > 0 {
            out.push_str(&format!(" (pass {})", st.verify_pass_count));
        }
        if let Some(note) = st.verify_note.as_deref() {
            out.push_str(&format!(" — {note}"));
        }
    }
    if let Some(reason) = waiting_reason {
        out.push_str(&format!(
            "\nTask auto-wakeup paused (waiting: {reason}). Will auto-resume on the next subagent reply, timer, terminal exit, or user message."
        ));
    }
    if tasks.is_empty() {
        out.push_str("\n(No tasks in this chat)");
        return out;
    }

    let completed = tasks.iter().filter(|t| t.completed).count();
    out.push_str(&format!("\nProgress: {completed}/{}", tasks.len()));
    for task in tasks {
        let short = if task.id.len() >= 8 {
            &task.id[..8]
        } else {
            &task.id
        };
        if task.completed {
            out.push_str(&format!("\n- [x] [{short}] {}", task.content));
        } else if task.reopened {
            match task.reopen_note.as_deref() {
                Some(note) => out.push_str(&format!(
                    "\n- [ ] [{short}] {} [REOPENED: {note}]",
                    task.content
                )),
                None => out.push_str(&format!("\n- [ ] [{short}] {} [REOPENED]", task.content)),
            }
        } else {
            out.push_str(&format!("\n- [ ] [{short}] {}", task.content));
        }
    }
    out
}

fn collect_task_ids_arg(args: &Value) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    if let Some(single) = args.get("task_id") {
        let s = single
            .as_str()
            .ok_or_else(|| "Parameter 'task_id' must be a string".to_string())?
            .trim();
        if !s.is_empty() {
            ids.push(s.to_string());
        }
    }
    if let Some(many) = args.get("task_ids") {
        let arr = many
            .as_array()
            .ok_or_else(|| "Parameter 'task_ids' must be an array of strings".to_string())?;
        for item in arr {
            let s = item
                .as_str()
                .ok_or_else(|| "Every element of 'task_ids' must be a string".to_string())?
                .trim();
            if !s.is_empty() && !ids.iter().any(|existing| existing == s) {
                ids.push(s.to_string());
            }
        }
    }
    if ids.is_empty() {
        return Err("Provide 'task_id' or 'task_ids'".to_string());
    }
    Ok(ids)
}

fn optional_note_arg(args: &Value) -> Result<Option<String>, String> {
    match args.get("note") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(sanitize_optional_note(Some(s))),
        Some(_) => Err("Optional parameter 'note' must be a string".to_string()),
    }
}

async fn load_or_default_state(
    state: &AppState,
    chat_id: &str,
) -> Result<ChatTaskStateDto, String> {
    Ok(db::tasks::get_chat_task_state(&state.db, chat_id)
        .await
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| default_chat_task_state(chat_id)))
}

async fn save_state_and_broadcast(
    state: &AppState,
    chat_id: &str,
    next_state: Option<ChatTaskStateDto>,
) -> Result<(Vec<ChatTaskDto>, Option<ChatTaskStateDto>), String> {
    if let Some(st) = next_state {
        db::tasks::upsert_chat_task_state(&state.db, &st)
            .await
            .map_err(|e| e.to_string())?;
    }
    broadcast_tasks_snapshot(state, chat_id)
        .await
        .map_err(|e| e.to_string())
}

/// Executes the `Manage_Tasks` tool for `chat_id` and broadcasts live updates over SSE.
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
            let st = db::tasks::get_chat_task_state(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                "Current chat tasks:",
                &tasks,
                st.as_ref(),
                waiting.as_deref(),
            ))
        }
        "wait" => {
            let reason = match args.get("reason") {
                None | Some(Value::Null) => "Waiting on background work".to_string(),
                Some(Value::String(s)) => {
                    let trimmed = s.trim();
                    if trimmed.is_empty() {
                        "Waiting on background work".to_string()
                    } else {
                        trimmed.to_string()
                    }
                }
                Some(_) => {
                    return Err("Optional parameter 'reason' must be a string".to_string());
                }
            };
            state.set_task_waiting(chat_id, reason.clone());
            state.cancel_task_retry(chat_id);

            let existing_tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let (tasks, st) = if existing_tasks.is_empty() {
                (existing_tasks, None)
            } else {
                let mut next = load_or_default_state(state, chat_id).await?;
                next.phase = PHASE_WAITING.to_string();
                next.waiting_reason = Some(reason.clone());
                next.detail = Some(reason.clone());
                next.retry_attempt = 0;
                next.retry_at = None;
                next.retry_error = None;
                save_state_and_broadcast(state, chat_id, Some(next)).await?
            };

            Ok(format_tasks_checklist(
                &format!("Paused task auto-wakeup ({reason})."),
                &tasks,
                st.as_ref(),
                Some(&reason),
            ))
        }
        "resume" => {
            let was_waiting = state.clear_task_waiting(chat_id);
            let existing_tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let (tasks, st) = if existing_tasks.is_empty() {
                (existing_tasks, None)
            } else {
                let mut next = load_or_default_state(state, chat_id).await?;
                next.waiting_reason = None;
                let incomplete = existing_tasks.iter().filter(|t| !t.completed).count();
                let any_reopened = existing_tasks.iter().any(|t| !t.completed && t.reopened);
                if incomplete == 0 && next.verify_status == VERIFY_PASSED {
                    next.phase = PHASE_VERIFIED.to_string();
                } else if incomplete == 0 && next.verify_status == VERIFY_RUNNING {
                    next.phase = PHASE_VERIFYING.to_string();
                } else if any_reopened {
                    next.phase = PHASE_REOPENED.to_string();
                    next.detail = existing_tasks
                        .iter()
                        .find(|t| !t.completed && t.reopened)
                        .and_then(|t| t.reopen_note.clone());
                } else {
                    next.phase = PHASE_WORKING.to_string();
                    next.detail = None;
                }
                save_state_and_broadcast(state, chat_id, Some(next)).await?
            };

            let header = if was_waiting {
                "Resumed task auto-wakeup."
            } else {
                "Task auto-wakeup was already active."
            };
            Ok(format_tasks_checklist(header, &tasks, st.as_ref(), None))
        }
        "add" => {
            let mut items = Vec::new();
            if let Some(content) = args.get("content") {
                let s = content
                    .as_str()
                    .ok_or_else(|| "Parameter 'content' must be a string".to_string())?
                    .trim();
                if !s.is_empty() {
                    items.push(s.to_string());
                }
            }
            if let Some(batch) = args.get("tasks") {
                let arr = batch
                    .as_array()
                    .ok_or_else(|| "Parameter 'tasks' must be an array of strings".to_string())?;
                for entry in arr {
                    let s = entry
                        .as_str()
                        .ok_or_else(|| "Every element of 'tasks' must be a string".to_string())?
                        .trim();
                    if !s.is_empty() {
                        items.push(s.to_string());
                    }
                }
            }
            if items.is_empty() {
                return Err(
                    "Action 'add' requires non-empty 'content' and/or 'tasks' array".to_string(),
                );
            }

            let created = db::tasks::create_chat_tasks_batch(&state.db, chat_id, &items)
                .await
                .map_err(|e| e.to_string())?;
            state.mark_task_progress_in_turn(chat_id);
            state.reset_task_wakeup_streak(chat_id);

            let mut next = load_or_default_state(state, chat_id).await?;
            next.no_progress_wakeups = 0;
            if next.verify_status == VERIFY_PASSED || next.verify_status == VERIFY_RUNNING {
                next.verify_status = VERIFY_PENDING.to_string();
                next.verify_note = None;
            }
            if next.phase != PHASE_WAITING && next.phase != PHASE_REOPENED {
                next.phase = PHASE_WORKING.to_string();
                next.detail = None;
            }

            let (tasks, st) = save_state_and_broadcast(state, chat_id, Some(next)).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Added {} task(s).", created.len()),
                &tasks,
                st.as_ref(),
                waiting.as_deref(),
            ))
        }
        "complete" => {
            let ids = collect_task_ids_arg(args)?;
            let count = db::tasks::set_chat_tasks_completed(&state.db, chat_id, &ids, true)
                .await
                .map_err(|e| e.to_string())?;
            state.mark_task_progress_in_turn(chat_id);
            state.reset_task_wakeup_streak(chat_id);

            let current_tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let mut next = load_or_default_state(state, chat_id).await?;
            next.no_progress_wakeups = 0;

            let incomplete = current_tasks.iter().filter(|t| !t.completed).count();
            let any_reopened = current_tasks.iter().any(|t| !t.completed && t.reopened);
            if incomplete == 0 {
                if next.verify_status != VERIFY_PASSED {
                    next.phase = PHASE_WORKING.to_string();
                    next.verify_status = VERIFY_PENDING.to_string();
                    next.detail =
                        Some("All tasks checked · Final verification runs next".to_string());
                }
            } else if any_reopened {
                next.phase = PHASE_REOPENED.to_string();
                next.verify_status = VERIFY_REOPENED.to_string();
                next.detail = current_tasks
                    .iter()
                    .find(|t| !t.completed && t.reopened)
                    .and_then(|t| t.reopen_note.clone());
            } else if next.phase != PHASE_WAITING {
                next.phase = PHASE_WORKING.to_string();
                next.detail = None;
            }

            let (tasks, st) = save_state_and_broadcast(state, chat_id, Some(next)).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Marked {count} task(s) as completed."),
                &tasks,
                st.as_ref(),
                waiting.as_deref(),
            ))
        }
        "reopen" => {
            let ids = collect_task_ids_arg(args)?;
            let note = optional_note_arg(args)?;
            let count = db::tasks::reopen_chat_tasks(&state.db, chat_id, &ids, note.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            state.mark_task_progress_in_turn(chat_id);
            state.reset_task_wakeup_streak(chat_id);
            state.clear_task_waiting(chat_id);

            let mut next = load_or_default_state(state, chat_id).await?;
            next.phase = PHASE_REOPENED.to_string();
            next.verify_status = VERIFY_REOPENED.to_string();
            next.no_progress_wakeups = 0;
            next.waiting_reason = None;
            next.retry_attempt = 0;
            next.retry_at = None;
            next.retry_error = None;
            next.detail = note
                .clone()
                .or_else(|| Some(format!("Reopened {count} task(s) for fixes")));
            if let Some(ref n) = note {
                next.verify_note = Some(n.clone());
            }

            let (tasks, st) = save_state_and_broadcast(state, chat_id, Some(next)).await?;
            Ok(format_tasks_checklist(
                &format!("Reopened {count} task(s) without resetting other tasks."),
                &tasks,
                st.as_ref(),
                None,
            ))
        }
        "complete_all" => {
            let count = db::tasks::set_all_chat_tasks_completed(&state.db, chat_id, true)
                .await
                .map_err(|e| e.to_string())?;
            state.mark_task_progress_in_turn(chat_id);
            state.reset_task_wakeup_streak(chat_id);

            let existing_tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let (tasks, st) = if existing_tasks.is_empty() {
                save_state_and_broadcast(state, chat_id, None).await?
            } else {
                let mut next = load_or_default_state(state, chat_id).await?;
                next.no_progress_wakeups = 0;
                if next.verify_status != VERIFY_PASSED {
                    next.phase = PHASE_WORKING.to_string();
                    next.verify_status = VERIFY_PENDING.to_string();
                    next.detail =
                        Some("All tasks checked · Final verification runs next".to_string());
                }
                save_state_and_broadcast(state, chat_id, Some(next)).await?
            };
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Marked {count} task(s) as completed."),
                &tasks,
                st.as_ref(),
                waiting.as_deref(),
            ))
        }
        "verify_pass" => {
            let note = optional_note_arg(args)?;
            let tasks = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            if tasks.is_empty() {
                return Err("Cannot call 'verify_pass': there are no tasks in this chat.".to_string());
            }
            let open: Vec<&ChatTaskDto> = tasks.iter().filter(|t| !t.completed).collect();
            if !open.is_empty() {
                let preview = open
                    .iter()
                    .take(3)
                    .map(|t| {
                        let short = if t.id.len() >= 8 { &t.id[..8] } else { &t.id };
                        format!("[{short}] {}", t.content)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!(
                    "Cannot call 'verify_pass' while {} task(s) are still incomplete: {preview}",
                    open.len()
                ));
            }

            let mut next = load_or_default_state(state, chat_id).await?;
            if next.verify_status == VERIFY_PASSED && next.phase == PHASE_VERIFIED {
                return Ok(format_tasks_checklist(
                    "Final verification already passed.",
                    &tasks,
                    Some(&next),
                    None,
                ));
            }
            if next.verify_status != VERIFY_RUNNING && next.phase != PHASE_VERIFYING {
                return Err(
                    "Final verification has not started yet. Finish your current turn so the automatic Final Verification pass can run, then verify build/tests and call 'verify_pass'."
                        .to_string(),
                );
            }

            let final_note = note.unwrap_or_else(|| "All checks passed".to_string());
            next.phase = PHASE_VERIFIED.to_string();
            next.verify_status = VERIFY_PASSED.to_string();
            next.verify_note = Some(final_note.clone());
            next.detail = Some(final_note.clone());
            next.waiting_reason = None;
            next.retry_attempt = 0;
            next.retry_at = None;
            next.retry_error = None;
            next.no_progress_wakeups = 0;

            state.mark_task_progress_in_turn(chat_id);
            state.reset_task_wakeup_streak(chat_id);
            state.clear_task_waiting(chat_id);
            state.cancel_task_retry(chat_id);

            let (updated_tasks, st) = save_state_and_broadcast(state, chat_id, Some(next)).await?;
            Ok(format_tasks_checklist(
                &format!("Final verification passed ({final_note})."),
                &updated_tasks,
                st.as_ref(),
                None,
            ))
        }
        "update" => {
            let task_id = args
                .get("task_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "Action 'update' requires string parameter 'task_id'".to_string()
                })?;
            let content = match args.get("content") {
                None | Some(Value::Null) => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => {
                    return Err("Parameter 'content' must be a string".to_string());
                }
            };
            let completed = match args.get("completed") {
                None | Some(Value::Null) => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => {
                    return Err("Parameter 'completed' must be a boolean".to_string());
                }
            };
            if content.is_none() && completed.is_none() {
                return Err("Action 'update' requires 'content' and/or 'completed'".to_string());
            }

            let updated = db::tasks::update_chat_task(&state.db, chat_id, task_id, content, completed)
                .await
                .map_err(|e| e.to_string())?;
            if completed.is_some() {
                state.mark_task_progress_in_turn(chat_id);
                state.reset_task_wakeup_streak(chat_id);
            }

            let mut next = load_or_default_state(state, chat_id).await?;
            if completed == Some(false) && next.verify_status == VERIFY_PASSED {
                next.verify_status = VERIFY_PENDING.to_string();
                next.verify_note = None;
                next.phase = PHASE_WORKING.to_string();
                next.detail = None;
            }
            let (tasks, st) = save_state_and_broadcast(state, chat_id, Some(next)).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Updated task [{}].", &updated.id[..updated.id.len().min(8)]),
                &tasks,
                st.as_ref(),
                waiting.as_deref(),
            ))
        }
        "delete" => {
            let ids = collect_task_ids_arg(args)?;
            let count = db::tasks::delete_chat_tasks(&state.db, chat_id, &ids)
                .await
                .map_err(|e| e.to_string())?;
            let remaining = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let next_state = if remaining.is_empty() {
                None
            } else {
                let mut next = load_or_default_state(state, chat_id).await?;
                let any_reopened = remaining.iter().any(|t| !t.completed && t.reopened);
                if !any_reopened && next.phase == PHASE_REOPENED {
                    next.phase = PHASE_WORKING.to_string();
                    next.detail = None;
                }
                Some(next)
            };
            let (tasks, st) = save_state_and_broadcast(state, chat_id, next_state).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Deleted {count} task(s)."),
                &tasks,
                st.as_ref(),
                waiting.as_deref(),
            ))
        }
        "clear_completed" => {
            let count = db::tasks::clear_completed_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let remaining = db::tasks::list_chat_tasks(&state.db, chat_id)
                .await
                .map_err(|e| e.to_string())?;
            let next_state = if remaining.is_empty() {
                None
            } else {
                let mut next = load_or_default_state(state, chat_id).await?;
                if next.phase == PHASE_VERIFIED {
                    next.phase = PHASE_READY.to_string();
                    next.verify_status = VERIFY_PENDING.to_string();
                }
                Some(next)
            };
            let (tasks, st) = save_state_and_broadcast(state, chat_id, next_state).await?;
            let waiting = state.task_waiting_reason(chat_id);
            Ok(format_tasks_checklist(
                &format!("Cleared {count} completed task(s)."),
                &tasks,
                st.as_ref(),
                waiting.as_deref(),
            ))
        }
        other => Err(format!(
            "Unsupported Manage_Tasks action '{other}'. Expected one of: list, add, complete, reopen, update, delete, complete_all, clear_completed, verify_pass, wait, resume"
        )),
    }
}
