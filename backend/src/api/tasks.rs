use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use chrono::Utc;
use serde_json::{json, Value};
use sqlx::SqlitePool;

use crate::{
    db::{
        self,
        tasks::{
            default_chat_task_state, sanitize_optional_note, PHASE_PAUSED, PHASE_READY,
            PHASE_REOPENED, PHASE_RETRYING, PHASE_STOPPED, PHASE_VERIFIED, PHASE_VERIFYING,
            PHASE_WAITING, PHASE_WORKING, VERIFY_BLOCKED, VERIFY_PASSED, VERIFY_PENDING,
            VERIFY_REOPENED, VERIFY_RUNNING,
        },
    },
    error::AppError,
    models::{
        ChatTaskDto, ChatTaskStateDto, CreateChatTaskRequest, GlobalEvent, UpdateChatTaskRequest,
    },
    state::{AppState, TaskWakeupKind},
};

pub const MAX_NO_PROGRESS_TASK_WAKEUPS: i64 = 8;
pub const MAX_TASK_RETRY_ATTEMPTS: i64 = 5;
const DEFAULT_TASK_RETRY_BACKOFF_MS: &[u64] = &[5_000, 15_000, 30_000, 60_000, 120_000];
const MAX_SHORT_ERROR_CHARS: usize = 160;

/// Attaches the live `waiting_until` timestamp ONLY when `phase == "waiting"` AND a real
/// `Schedule_Wakeup` timer exists for `chat_id`. Never fabricates a countdown for subagents/terminals.
pub fn enrich_task_state(
    state: &AppState,
    chat_id: &str,
    dto: Option<ChatTaskStateDto>,
) -> Option<ChatTaskStateDto> {
    dto.map(|mut st| {
        st.waiting_until = if st.phase == PHASE_WAITING {
            state.next_scheduled_wakeup_at(chat_id)
        } else {
            None
        };
        st
    })
}

/// Computes effective persisted + live task state for `chat_id` and broadcasts `ChatTasksUpdated`.
pub async fn broadcast_tasks_snapshot(
    state: &AppState,
    chat_id: &str,
) -> Result<(Vec<ChatTaskDto>, Option<ChatTaskStateDto>), AppError> {
    let tasks = db::tasks::list_chat_tasks(&state.db, chat_id).await?;
    let effective_state = if tasks.is_empty() {
        let _ = db::tasks::delete_chat_task_state(&state.db, chat_id).await;
        state.cancel_task_retry(chat_id);
        state.clear_task_waiting(chat_id);
        state.reset_task_wakeup_streak(chat_id);
        None
    } else {
        let existing = db::tasks::get_chat_task_state(&state.db, chat_id).await?;
        let base = existing.unwrap_or_else(|| default_chat_task_state(chat_id));
        enrich_task_state(state, chat_id, Some(base))
    };

    state.broadcast_event(GlobalEvent::ChatTasksUpdated {
        chat_id: chat_id.to_string(),
        tasks: tasks.clone(),
        state: effective_state.clone(),
    });
    Ok((tasks, effective_state))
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

/// Returns the persisted + live-enriched autopilot task state for chat `id`, or `null` if no tasks exist.
pub async fn get_task_state(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Option<ChatTaskStateDto>>, AppError> {
    let _ = db::chats::get_chat(&state.db, &id).await?;
    let tasks = db::tasks::list_chat_tasks(&state.db, &id).await?;
    if tasks.is_empty() {
        return Ok(Json(None));
    }
    let stored = db::tasks::get_chat_task_state(&state.db, &id).await?;
    let base = stored.unwrap_or_else(|| default_chat_task_state(&id));
    Ok(Json(enrich_task_state(&state, &id, Some(base))))
}

/// Reconciles `chat_task_states` after a direct UI/REST task mutation.
async fn reconcile_after_user_mutation(
    state: &AppState,
    chat_id: &str,
    added_or_unchecked: bool,
) -> Result<(), AppError> {
    let tasks = db::tasks::list_chat_tasks(&state.db, chat_id).await?;
    if tasks.is_empty() {
        db::tasks::delete_chat_task_state(&state.db, chat_id).await?;
        state.cancel_task_retry(chat_id);
        state.clear_task_waiting(chat_id);
        state.reset_task_wakeup_streak(chat_id);
        return Ok(());
    }

    let mut st = db::tasks::get_chat_task_state(&state.db, chat_id)
        .await?
        .unwrap_or_else(|| default_chat_task_state(chat_id));
    let is_gen = state.is_generating(chat_id);
    let incomplete = tasks.iter().filter(|t| !t.completed).count();
    let any_reopened = tasks.iter().any(|t| !t.completed && t.reopened);

    if added_or_unchecked {
        if st.verify_status == VERIFY_PASSED {
            st.verify_status = VERIFY_PENDING.to_string();
            st.verify_note = None;
        }
        if st.phase == PHASE_VERIFIED {
            st.phase = if is_gen { PHASE_WORKING } else { PHASE_READY }.to_string();
            st.detail = None;
        }
    } else if incomplete == 0 {
        if st.phase == PHASE_REOPENED {
            st.phase = if is_gen { PHASE_WORKING } else { PHASE_READY }.to_string();
            st.detail = None;
            st.verify_status = VERIFY_PENDING.to_string();
        }
    } else if !any_reopened && st.phase == PHASE_REOPENED {
        st.phase = if is_gen { PHASE_WORKING } else { PHASE_READY }.to_string();
        st.detail = None;
    }

    db::tasks::upsert_chat_task_state(&state.db, &st).await?;
    Ok(())
}

/// Appends a new task to chat `id` and broadcasts the updated task list and state.
pub async fn create_task(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<CreateChatTaskRequest>,
) -> Result<(StatusCode, Json<ChatTaskDto>), AppError> {
    let created = db::tasks::create_chat_task(&state.db, &id, &req.content).await?;
    reconcile_after_user_mutation(&state, &id, true).await?;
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
    let added_or_unchecked = req.completed == Some(false);
    reconcile_after_user_mutation(&state, &id, added_or_unchecked).await?;
    let _ = broadcast_tasks_snapshot(&state, &id).await?;
    Ok(Json(updated))
}

/// Deletes `task_id` from chat `id` and broadcasts the updated task list and state.
pub async fn delete_task(
    State(state): State<AppState>,
    Path((id, task_id)): Path<(String, String)>,
) -> Result<Json<Value>, AppError> {
    let deleted = db::tasks::delete_chat_tasks(&state.db, &id, &[task_id]).await?;
    reconcile_after_user_mutation(&state, &id, false).await?;
    let _ = broadcast_tasks_snapshot(&state, &id).await?;
    Ok(Json(json!({ "deleted": deleted > 0 })))
}

/// Deletes all completed tasks in chat `id` and broadcasts the updated task list and state.
pub async fn clear_completed_tasks(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, AppError> {
    let _ = db::chats::get_chat(&state.db, &id).await?;
    let removed = db::tasks::clear_completed_chat_tasks(&state.db, &id).await?;
    reconcile_after_user_mutation(&state, &id, false).await?;
    let _ = broadcast_tasks_snapshot(&state, &id).await?;
    Ok(Json(json!({ "removed": removed })))
}

/// Updates persisted task autopilot state when the user clicks Stop on `chat_id`.
pub async fn mark_tasks_stopped_on_manual_stop(state: &AppState, chat_id: &str) {
    state.cancel_task_retry(chat_id);
    let Ok(tasks) = db::tasks::list_chat_tasks(&state.db, chat_id).await else {
        return;
    };
    if tasks.is_empty() {
        return;
    }

    let mut st = db::tasks::get_chat_task_state(&state.db, chat_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| default_chat_task_state(chat_id));

    let all_done = tasks.iter().all(|t| t.completed);
    if all_done && st.phase == PHASE_VERIFIED && st.verify_status == VERIFY_PASSED {
        return;
    }

    st.phase = PHASE_STOPPED.to_string();
    st.detail = Some("Stopped manually · autopilot paused until you reply".to_string());
    st.waiting_reason = None;
    st.retry_attempt = 0;
    st.retry_at = None;
    st.retry_error = None;
    if st.verify_status == VERIFY_RUNNING {
        st.verify_status = VERIFY_PENDING.to_string();
    }

    if db::tasks::upsert_chat_task_state(&state.db, &st)
        .await
        .is_ok()
    {
        let _ = broadcast_tasks_snapshot(state, chat_id).await;
    }
}

/// Synchronizes task autopilot state at the start of a root or `/btw` turn.
pub async fn mark_tasks_turn_started(
    state: &AppState,
    chat_id: &str,
    task_wakeup_kind: Option<TaskWakeupKind>,
) {
    state.cancel_task_retry(chat_id);
    state.clear_task_progress_in_turn(chat_id);

    let Ok(tasks) = db::tasks::list_chat_tasks(&state.db, chat_id).await else {
        return;
    };
    if tasks.is_empty() {
        return;
    }

    let mut st = db::tasks::get_chat_task_state(&state.db, chat_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| default_chat_task_state(chat_id));

    st.waiting_reason = None;
    st.retry_at = None;
    st.retry_error = None;
    if !matches!(task_wakeup_kind, Some(TaskWakeupKind::Recovery)) {
        st.retry_attempt = 0;
    }
    if task_wakeup_kind.is_none() {
        st.no_progress_wakeups = 0;
    }

    let incomplete: Vec<&ChatTaskDto> = tasks.iter().filter(|t| !t.completed).collect();
    let first_reopened = incomplete.iter().find(|t| t.reopened).copied();

    match task_wakeup_kind {
        Some(TaskWakeupKind::FinalVerification) => {
            if st.verify_pass_count <= 0 {
                st.verify_pass_count = 1;
            }
            st.phase = PHASE_VERIFYING.to_string();
            st.verify_status = VERIFY_RUNNING.to_string();
            st.detail = Some(format!(
                "Pass {} · Checking build, tests, and edge cases",
                st.verify_pass_count
            ));
        }
        _ if !incomplete.is_empty() => {
            if let Some(reopened_item) = first_reopened {
                st.phase = PHASE_REOPENED.to_string();
                st.verify_status = VERIFY_REOPENED.to_string();
                st.detail = reopened_item
                    .reopen_note
                    .clone()
                    .or_else(|| Some("Fixing reopened item".to_string()));
            } else {
                st.phase = PHASE_WORKING.to_string();
                st.detail = None;
                if matches!(
                    st.verify_status.as_str(),
                    VERIFY_BLOCKED | VERIFY_PASSED | VERIFY_RUNNING
                ) {
                    st.verify_status = VERIFY_PENDING.to_string();
                }
            }
        }
        _ => {
            if st.verify_status == VERIFY_PASSED {
                st.phase = PHASE_VERIFIED.to_string();
            } else {
                if st.verify_pass_count <= 0 {
                    st.verify_pass_count = 1;
                }
                st.phase = PHASE_VERIFYING.to_string();
                st.verify_status = VERIFY_RUNNING.to_string();
                st.detail = Some(format!(
                    "Pass {} · Checking build, tests, and edge cases",
                    st.verify_pass_count
                ));
            }
        }
    }

    if db::tasks::upsert_chat_task_state(&state.db, &st)
        .await
        .is_ok()
    {
        let _ = broadcast_tasks_snapshot(state, chat_id).await;
    }
}

/// Persists `paused` (Loop guard or fatal error) and broadcasts SSE.
pub async fn mark_tasks_paused(
    state: &AppState,
    chat_id: &str,
    detail: String,
    verify_note: Option<String>,
    retry_error: Option<String>,
    no_progress_wakeups: i64,
) {
    state.cancel_task_retry(chat_id);
    let mut st = db::tasks::get_chat_task_state(&state.db, chat_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| default_chat_task_state(chat_id));

    st.phase = PHASE_PAUSED.to_string();
    st.detail = sanitize_optional_note(Some(&detail));
    st.verify_status = VERIFY_BLOCKED.to_string();
    if let Some(note) = verify_note {
        st.verify_note = sanitize_optional_note(Some(&note));
    }
    st.waiting_reason = None;
    st.retry_attempt = 0;
    st.retry_at = None;
    st.retry_error = retry_error.and_then(|e| sanitize_optional_note(Some(&e)));
    st.no_progress_wakeups = no_progress_wakeups;

    if db::tasks::upsert_chat_task_state(&state.db, &st)
        .await
        .is_ok()
    {
        let _ = broadcast_tasks_snapshot(state, chat_id).await;
    }
}

/// Persists `retrying` with exact backoff `retry_at`, broadcasts SSE, and arms the cancellable timer.
/// Hard-capped at `MAX_TASK_RETRY_ATTEMPTS` (5): after the 5th retry fails, pauses autopilot cleanly.
pub async fn schedule_transient_task_retry(state: &AppState, chat_id: &str, raw_error: &str) {
    let mut st = db::tasks::get_chat_task_state(&state.db, chat_id)
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| default_chat_task_state(chat_id));

    let short_err = short_error_summary(raw_error);
    let next_attempt = st.retry_attempt.saturating_add(1).max(1);
    if next_attempt > MAX_TASK_RETRY_ATTEMPTS {
        let streak = st.no_progress_wakeups;
        mark_tasks_paused(
            state,
            chat_id,
            format!("Paused after {MAX_TASK_RETRY_ATTEMPTS} failed retries · {short_err}"),
            Some(format!(
                "Automatic retries exhausted ({MAX_TASK_RETRY_ATTEMPTS}/{MAX_TASK_RETRY_ATTEMPTS}) · reply to resume"
            )),
            Some(short_err),
            streak,
        )
        .await;
        return;
    }

    let delay_ms = task_retry_delay_ms(next_attempt);
    let retry_at = (Utc::now() + chrono::Duration::milliseconds(delay_ms as i64)).to_rfc3339();

    st.phase = PHASE_RETRYING.to_string();
    st.detail = Some(format!(
        "{short_err} · retry {next_attempt}/{MAX_TASK_RETRY_ATTEMPTS}"
    ));
    st.waiting_reason = None;
    st.retry_attempt = next_attempt;
    st.retry_at = Some(retry_at);
    st.retry_error = Some(short_err.clone());

    if db::tasks::upsert_chat_task_state(&state.db, &st)
        .await
        .is_ok()
    {
        let _ = broadcast_tasks_snapshot(state, chat_id).await;
    }

    state.schedule_task_retry(chat_id, delay_ms, next_attempt, Some(short_err));
}

/// Clears `Waiting` state both in memory and in persisted `chat_task_states` (broadcasting SSE),
/// returning whether in-memory waiting was active. Used by `Manage_Tasks(action: "resume")`,
/// mid-turn external wakeups, and upstream content-filter recovery.
pub async fn resume_tasks_from_waiting(state: &AppState, chat_id: &str) -> Result<bool, AppError> {
    let was_waiting = state.clear_task_waiting(chat_id);
    state.cancel_task_retry(chat_id);

    let existing_tasks = db::tasks::list_chat_tasks(&state.db, chat_id).await?;
    if existing_tasks.is_empty() {
        return Ok(was_waiting);
    }

    let stored = db::tasks::get_chat_task_state(&state.db, chat_id).await?;
    let needs_db_sync = was_waiting
        || stored
            .as_ref()
            .is_some_and(|s| s.phase == PHASE_WAITING || s.waiting_reason.is_some());
    if !needs_db_sync {
        return Ok(false);
    }

    let mut next = stored.unwrap_or_else(|| default_chat_task_state(chat_id));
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

    db::tasks::upsert_chat_task_state(&state.db, &next).await?;
    let _ = broadcast_tasks_snapshot(state, chat_id).await?;
    Ok(was_waiting)
}

/// Returns true when a turn error represents an upstream content/safety filter block
/// (including Gemini's HTTP 200 filter placeholder stub and `finish_reason: content_filter`).
pub fn is_upstream_filter_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("upstream content filter blocked response")
        || lower.contains("blocked by gemini's filters")
        || lower.contains("finish_reason: content_filter")
}

/// Classifies whether a turn failure error is transient (safe for automatic backoff retry)
/// or fatal (auth, invalid model, bad request, quota — must pause immediately).
pub fn is_transient_task_error(error: &str) -> bool {
    if is_upstream_filter_error(error) {
        return true;
    }

    let lower = error.to_ascii_lowercase();

    // Explicit fatal errors fail closed immediately.
    const FATAL_PATTERNS: &[&str] = &[
        "upstream http 400",
        "upstream http 401",
        "upstream http 402",
        "upstream http 403",
        "upstream http 404",
        "upstream http 422",
        "invalid api key",
        "invalid_api_key",
        "authentication",
        "unauthorized",
        "permission denied",
        "forbidden",
        "model not found",
        "model_not_found",
        "unsupported model",
        "insufficient_quota",
        "billing",
        "account deactivated",
        "context_length_exceeded",
        "maximum context length",
    ];
    if FATAL_PATTERNS.iter().any(|p| lower.contains(p)) {
        return false;
    }

    const TRANSIENT_PATTERNS: &[&str] = &[
        "upstream http 408",
        "upstream http 429",
        "upstream http 500",
        "upstream http 502",
        "upstream http 503",
        "upstream http 504",
        "upstream http 520",
        "upstream http 521",
        "upstream http 522",
        "upstream http 523",
        "upstream http 524",
        "rate limit",
        "too many requests",
        "overloaded",
        "service unavailable",
        "temporarily unavailable",
        "bad gateway",
        "gateway timeout",
        "request failed:",
        "stream read error:",
        "timed out",
        "timeout",
        "connection reset",
        "connection refused",
        "connection closed",
        "connection aborted",
        "broken pipe",
        "channel closed",
        "unexpected eof",
        "prematurely before [done]",
        "without sending any response tokens",
        "after thinking without response text or tool calls",
        "empty response without text or tool calls",
        "10054",
        "10053",
        "10061",
        "dns",
        "tls",
        "hyper",
    ];
    TRANSIENT_PATTERNS.iter().any(|p| lower.contains(p))
}

/// Computes retry backoff delay in milliseconds (`5s -> 15s -> 30s -> 60s -> 120s`, max 5 retries).
/// Honors `HARNESS_TASK_RETRY_BACKOFF_MS` (comma-separated ms values) when set for automated tests.
pub fn task_retry_delay_ms(attempt: i64) -> u64 {
    let idx = attempt.saturating_sub(1).max(0) as usize;
    if let Ok(raw) = std::env::var("HARNESS_TASK_RETRY_BACKOFF_MS") {
        let custom: Vec<u64> = raw
            .split(',')
            .filter_map(|s| s.trim().parse::<u64>().ok())
            .filter(|&ms| ms >= 50)
            .collect();
        if !custom.is_empty() {
            return custom[idx.min(custom.len() - 1)];
        }
    }
    DEFAULT_TASK_RETRY_BACKOFF_MS[idx.min(DEFAULT_TASK_RETRY_BACKOFF_MS.len() - 1)]
}

/// Produces a clean one-line summary of an error string for UI status display.
pub fn short_error_summary(raw: &str) -> String {
    let single = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if single.is_empty() {
        return "Upstream error".to_string();
    }
    let mut chars = single.chars();
    let taken: String = chars.by_ref().take(MAX_SHORT_ERROR_CHARS).collect();
    if chars.next().is_some() {
        format!("{taken}...")
    } else {
        taken
    }
}

/// Loads tasks and autopilot state for `chat_id` and formats the compact `<chat_tasks>` user-tail block.
pub async fn format_chat_tasks_prompt_tail(pool: &SqlitePool, chat_id: &str) -> Option<String> {
    let tasks = db::tasks::list_chat_tasks(pool, chat_id).await.ok()?;
    if tasks.is_empty() {
        return None;
    }
    let state = db::tasks::get_chat_task_state(pool, chat_id)
        .await
        .ok()
        .flatten();
    format_chat_tasks_tail_from_data(&tasks, state.as_ref())
}

/// Pure formatter for `<chat_tasks>` appended to the last user message (never touches system prompt).
pub fn format_chat_tasks_tail_from_data(
    tasks: &[ChatTaskDto],
    state: Option<&ChatTaskStateDto>,
) -> Option<String> {
    if tasks.is_empty() {
        return None;
    }

    let total = tasks.len();
    let completed = tasks.iter().filter(|t| t.completed).count();
    let phase = state.map(|s| s.phase.as_str()).unwrap_or(PHASE_READY);
    let verify_status = state
        .map(|s| s.verify_status.as_str())
        .unwrap_or(VERIFY_PENDING);
    let pass_count = state.map(|s| s.verify_pass_count).unwrap_or(0);

    let mut out = String::new();
    out.push_str("<chat_tasks>\n");
    out.push_str(&format!(
        "Phase: {phase} | Progress: {completed}/{total} | Final verification: {verify_status}"
    ));
    if pass_count > 0 {
        out.push_str(&format!(" (pass {pass_count})"));
    }
    out.push('\n');

    if let Some(st) = state {
        if let Some(reason) = st.waiting_reason.as_deref() {
            out.push_str(&format!("Waiting reason: {reason}\n"));
        }
        if let Some(note) = st.verify_note.as_deref() {
            out.push_str(&format!("Last verification note: {note}\n"));
        }
    }

    out.push_str("Checklist:\n");
    for task in tasks {
        let short_id = if task.id.len() >= 8 {
            &task.id[..8]
        } else {
            &task.id
        };
        if task.completed {
            out.push_str(&format!("- [x] [{short_id}] {}\n", task.content));
        } else if task.reopened {
            match task.reopen_note.as_deref() {
                Some(note) => out.push_str(&format!(
                    "- [ ] [{short_id}] {} [REOPENED: {note}]\n",
                    task.content
                )),
                None => out.push_str(&format!("- [ ] [{short_id}] {} [REOPENED]\n", task.content)),
            }
        } else {
            out.push_str(&format!("- [ ] [{short_id}] {}\n", task.content));
        }
    }

    if phase == PHASE_VERIFYING || verify_status == VERIFY_RUNNING {
        out.push_str("Active rule: You are in Final verification. Honestly verify files, build, tests, and edge cases. Call Manage_Tasks(action: \"verify_pass\", note: \"...\") ONLY when everything truly passes, or Manage_Tasks(action: \"reopen\", task_id: \"...\", note: \"...\") on specific broken items.\n");
    } else if completed < total {
        out.push_str("Active rule: Keep Manage_Tasks updated as you finish items. When all items are completed, an automatic Final verification turn will run.\n");
    } else if verify_status != VERIFY_PASSED {
        out.push_str("Active rule: All items are checked off; finish your turn so automatic Final verification can run.\n");
    }

    out.push_str("</chat_tasks>");
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_error_classifier_separates_retryable_and_fatal() {
        assert!(is_transient_task_error("Upstream HTTP 429: Too Many Requests"));
        assert!(is_transient_task_error("Upstream HTTP 502: Bad Gateway"));
        assert!(is_transient_task_error("Upstream HTTP 503: Service Unavailable"));
        assert!(is_transient_task_error("Stream read error: unexpected EOF"));
        assert!(is_transient_task_error(
            "Request failed: connection reset by peer (os error 10054)"
        ));
        assert!(is_transient_task_error(
            "Model ended turn after thinking without response text or tool calls"
        ));
        assert!(is_transient_task_error(
            "Upstream SSE stream ended prematurely before [DONE]"
        ));
        assert!(is_upstream_filter_error(
            "Upstream content filter blocked response: Gemini content filter"
        ));
        assert!(is_transient_task_error(
            "Upstream content filter blocked response: Gemini content filter"
        ));
        assert!(is_transient_task_error(
            "Upstream content filter blocked response (finish_reason: content_filter)"
        ));

        assert!(!is_transient_task_error("Upstream HTTP 401: Invalid API key"));
        assert!(!is_transient_task_error("Upstream HTTP 403: Forbidden"));
        assert!(!is_transient_task_error("Upstream HTTP 400: Bad Request"));
        assert!(!is_transient_task_error("Upstream HTTP 404: model_not_found"));
        assert!(!is_transient_task_error("insufficient_quota on billing account"));
        assert!(!is_transient_task_error("maximum context length exceeded"));
        assert!(!is_transient_task_error("Unknown local configuration failure"));
    }

    #[test]
    fn retry_backoff_progression_and_cap() {
        assert_eq!(MAX_TASK_RETRY_ATTEMPTS, 5);
        assert_eq!(DEFAULT_TASK_RETRY_BACKOFF_MS.len(), MAX_TASK_RETRY_ATTEMPTS as usize);
        // Default progression when env override is unset.
        if std::env::var("HARNESS_TASK_RETRY_BACKOFF_MS").is_err() {
            assert_eq!(task_retry_delay_ms(1), 5_000);
            assert_eq!(task_retry_delay_ms(2), 15_000);
            assert_eq!(task_retry_delay_ms(3), 30_000);
            assert_eq!(task_retry_delay_ms(4), 60_000);
            assert_eq!(task_retry_delay_ms(5), 120_000);
        }
    }

    #[test]
    fn chat_tasks_prompt_tail_formats_reopened_and_verifying_states() {
        let now = Utc::now().to_rfc3339();
        let tasks = vec![
            ChatTaskDto {
                id: "11111111-aaaa-bbbb-cccc-000000000001".to_string(),
                chat_id: "c1".to_string(),
                content: "Add migration".to_string(),
                completed: true,
                reopened: false,
                reopen_note: None,
                position: 0,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
            ChatTaskDto {
                id: "22222222-aaaa-bbbb-cccc-000000000002".to_string(),
                chat_id: "c1".to_string(),
                content: "Cancel retry on stop".to_string(),
                completed: false,
                reopened: true,
                reopen_note: Some("Timer leaked after Stop".to_string()),
                position: 1,
                created_at: now.clone(),
                updated_at: now.clone(),
            },
        ];
        let mut st = default_chat_task_state("c1");
        st.phase = PHASE_REOPENED.to_string();
        st.verify_status = VERIFY_REOPENED.to_string();
        st.verify_pass_count = 1;

        let tail = format_chat_tasks_tail_from_data(&tasks, Some(&st)).unwrap();
        assert!(tail.starts_with("<chat_tasks>\n"));
        assert!(tail.ends_with("</chat_tasks>"));
        assert!(tail.contains("Phase: reopened | Progress: 1/2 | Final verification: reopened (pass 1)"));
        assert!(tail.contains("- [x] [11111111] Add migration"));
        assert!(tail.contains("- [ ] [22222222] Cancel retry on stop [REOPENED: Timer leaked after Stop]"));
    }
}
