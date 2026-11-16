use std::{
    collections::{HashMap, HashSet},
    convert::Infallible,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use axum::{
    extract::{Path as AxumPath, State},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    Json,
};
use base64::Engine as _;
use serde::Serialize;
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;
use uuid::Uuid;

use crate::{
    attachments::{AttachmentStore, PreparedImage},
    db::{
        self,
        subagents::{
            agent_handle_of, insert_agent_message, list_recent_or_generating_chats,
            list_root_session_peers, root_id_of,
        },
    },
    error::AppError,
    llm::client::{self, LlmMessage, LlmStreamEvent, RawToolCall},
    models::{
        append_turn_text_block, format_segments_for_llm, format_segments_for_title,
        has_quote_segments, normalize_message_segments, ChatSummary, GlobalEvent, MessageDto,
        MessageImageDto, MessageSegment, ProviderRecord, SendMessageRequest, StageName,
        StageTiming, TurnBlock, TurnTimings, UpdateChatRequest,
    },
    state::{
        AgentInboxNotice, AgentWaitOutcome, AppState, LiveTurnPatch, TurnPermit, WakeupNotice,
    },
    tools::{
        self, job_object::default_workspace_dir, terminal::TerminalExitNotice, AgentPromptContext,
        ToolContext,
    },
};

const SSE_CHANNEL_CAPACITY: usize = 256;
const LLM_CHANNEL_CAPACITY: usize = 256;
const STOPPED_TOOL_RESULT: &str = "[Stopped by user]";
const INTERRUPTED_TOOL_RESULT: &str = "[Interrupted by incoming user message]";
const ENDED_AFTER_TOOLS_FALLBACK: &str = "[Turn ended after tool execution]";
const STREAM_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(300);

#[derive(Serialize)]
struct StageEventPayload<'a> {
    stage: StageName,
    completed: &'a [StageTiming],
    elapsed_total_ms: u64,
}

struct LiveTurnGuard {
    state: AppState,
    chat_id: String,
    run_id: String,
}

impl Drop for LiveTurnGuard {
    fn drop(&mut self) {
        self.state.clear_live_turn_if_run(&self.chat_id, &self.run_id);
    }
}

#[derive(Clone)]
struct SseSink {
    state: AppState,
    chat_id: String,
    run_id: String,
    is_wakeup: bool,
    direct_tx: Option<mpsc::Sender<Result<Event, Infallible>>>,
}

impl SseSink {
    fn try_emit_event<T: Serialize>(
        &self,
        event_name: &str,
        payload: &T,
        patch: LiveTurnPatch<'_>,
    ) {
        let data = match serde_json::to_value(payload) {
            Ok(v) => v,
            Err(err) => {
                tracing::error!(event = event_name, error = %err, "Failed to serialize SSE payload");
                return;
            }
        };
        let seq = self.state.record_and_broadcast_turn_event(
            &self.chat_id,
            &self.run_id,
            self.is_wakeup,
            event_name,
            data.clone(),
            patch,
        );
        if let Some(ref tx) = self.direct_tx {
            let sse_id = format!("{}:{seq}", self.run_id);
            if let Some(event) = build_sse_event(event_name, &data, Some(&sse_id)) {
                let _ = tx.try_send(Ok(event));
            }
        }
    }

    async fn emit_event<T: Serialize>(
        &self,
        event_name: &str,
        payload: &T,
        patch: LiveTurnPatch<'_>,
    ) {
        let data = match serde_json::to_value(payload) {
            Ok(v) => v,
            Err(err) => {
                tracing::error!(event = event_name, error = %err, "Failed to serialize SSE payload");
                return;
            }
        };
        let seq = self.state.record_and_broadcast_turn_event(
            &self.chat_id,
            &self.run_id,
            self.is_wakeup,
            event_name,
            data.clone(),
            patch,
        );
        if let Some(ref tx) = self.direct_tx {
            let sse_id = format!("{}:{seq}", self.run_id);
            if let Some(event) = build_sse_event(event_name, &data, Some(&sse_id)) {
                let _ = tx.send(Ok(event)).await;
            }
        }
    }

    async fn finish_and_emit<T: Serialize>(&self, event_name: &str, payload: &T) {
        let data = match serde_json::to_value(payload) {
            Ok(v) => v,
            Err(err) => {
                tracing::error!(event = event_name, error = %err, "Failed to serialize terminal SSE payload");
                self.state
                    .clear_live_turn_if_run(&self.chat_id, &self.run_id);
                return;
            }
        };
        let seq = self.state.finish_live_turn_and_broadcast(
            &self.chat_id,
            &self.run_id,
            self.is_wakeup,
            event_name,
            data.clone(),
        );
        if let Some(ref tx) = self.direct_tx {
            let sse_id = format!("{}:{seq}", self.run_id);
            if let Some(event) = build_sse_event(event_name, &data, Some(&sse_id)) {
                let _ = tx.send(Ok(event)).await;
            }
        }
    }
}

/// Tracks elapsed millisecond durations across ordered generation pipeline stages.
struct StageTracker {
    turn_started: Instant,
    current_stage: Option<StageName>,
    stage_started: Instant,
    completed: Vec<StageTiming>,
}

impl StageTracker {
    fn new(initial_stage: StageName) -> Self {
        let now = Instant::now();
        Self {
            turn_started: now,
            current_stage: Some(initial_stage),
            stage_started: now,
            completed: Vec::new(),
        }
    }

    fn current(&self) -> Option<StageName> {
        self.current_stage
    }

    fn advance(&mut self, next_stage: StageName) -> bool {
        if self.current_stage == Some(next_stage) {
            return false;
        }

        let now = Instant::now();
        if let Some(prev_stage) = self.current_stage.take() {
            let duration_ms = now
                .duration_since(self.stage_started)
                .as_millis()
                .max(1) as u64;
            self.completed.push(StageTiming {
                stage: prev_stage,
                label: prev_stage.label().to_string(),
                duration_ms,
            });
        }

        self.current_stage = Some(next_stage);
        self.stage_started = now;
        true
    }

    fn elapsed_total_ms(&self) -> u64 {
        let completed_sum: u64 = self.completed.iter().map(|s| s.duration_ms).sum();
        let wall_ms = self.turn_started.elapsed().as_millis() as u64;
        wall_ms.max(completed_sum)
    }

    fn finish(&mut self) -> TurnTimings {
        let now = Instant::now();
        if let Some(prev_stage) = self.current_stage.take() {
            let duration_ms = now
                .duration_since(self.stage_started)
                .as_millis()
                .max(1) as u64;
            self.completed.push(StageTiming {
                stage: prev_stage,
                label: prev_stage.label().to_string(),
                duration_ms,
            });
        }

        let stages = std::mem::take(&mut self.completed);
        let completed_sum: u64 = stages.iter().map(|s| s.duration_ms).sum();
        let wall_ms = now.duration_since(self.turn_started).as_millis() as u64;
        TurnTimings {
            stages,
            total_ms: wall_ms.max(completed_sum),
        }
    }
}

enum StepOutcome {
    Finished { stopped: bool },
    Aborted {
        error: String,
        payload: serde_json::Value,
    },
}

enum TurnRunResult {
    Completed {
        stopped: bool,
        content: String,
        terminal_payload: serde_json::Value,
    },
    Failed {
        error: String,
        terminal_payload: serde_json::Value,
    },
}

fn resolve_incoming_prompt(req: &SendMessageRequest) -> (String, String, Option<Vec<MessageSegment>>) {
    let normalized_segments = normalize_message_segments(&req.segments);
    if has_quote_segments(&normalized_segments) {
        let llm_prompt = format_segments_for_llm(&normalized_segments);
        let title_prompt = format_segments_for_title(&normalized_segments);
        return (llm_prompt, title_prompt, Some(normalized_segments));
    }

    let trimmed = if !req.content.trim().is_empty() {
        req.content.trim().to_string()
    } else {
        normalized_segments
            .into_iter()
            .filter_map(|seg| match seg {
                MessageSegment::Text { text } => Some(text),
                MessageSegment::Quote { .. } => None,
            })
            .collect::<String>()
            .trim()
            .to_string()
    };

    (trimmed.clone(), trimmed, None)
}

/// Validates a user prompt (text and/or images), persists it, and streams the assistant turn over SSE.
pub async fn send_message(
    State(state): State<AppState>,
    AxumPath(chat_id): AxumPath<String>,
    Json(req): Json<SendMessageRequest>,
) -> Result<impl IntoResponse, AppError> {
    let (trimmed_content, title_prompt, persisted_segments) = resolve_incoming_prompt(&req);
    if trimmed_content.is_empty() && persisted_segments.is_none() && req.images.is_empty() {
        return Err(AppError::BadRequest(
            "Message content or images cannot be empty".to_string(),
        ));
    }

    let mut chat = db::chats::get_chat(&state.db, &chat_id).await?;
    let precheck_chat = ChatSummary {
        provider_id: req.provider_id.clone().or_else(|| chat.provider_id.clone()),
        model: req.model.clone().unwrap_or_else(|| chat.model.clone()),
        reasoning: req.reasoning.unwrap_or(chat.reasoning),
        ..chat.clone()
    };
    let _ = resolve_provider_and_model(&state.db, &precheck_chat).await?;
    let prepared_images = AttachmentStore::prepare_incoming_images(&chat_id, &req.images).await?;

    let (permit, was_steered_handoff) = state.acquire_turn_with_steer(&chat_id).await?;
    if was_steered_handoff {
        state.ensure_turn_comm(&chat_id);
    } else {
        state.reset_turn_comm(&chat_id);
    }

    chat = db::chats::get_chat(&state.db, &chat_id).await?;
    if req.provider_id.is_some() || req.model.is_some() || req.reasoning.is_some() {
        let update = UpdateChatRequest {
            title: None,
            project_id: None,
            provider_id: req.provider_id,
            model: req.model,
            reasoning: req.reasoning,
        };
        chat = db::chats::update_chat(&state.db, &chat_id, &update).await?;
    }

    let (provider, model) = resolve_provider_and_model(&state.db, &chat).await?;

    let title_image_urls: Vec<String> = if title_prompt.is_empty() && !prepared_images.is_empty() {
        prepared_images
            .iter()
            .take(2)
            .map(|img| {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&img.bytes);
                format!("data:{};base64,{b64}", img.mime_type)
            })
            .collect()
    } else {
        Vec::new()
    };

    state
        .attachments
        .write_prepared_images(&prepared_images)
        .await?;

    if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "generating").await {
        state.attachments.delete_prepared_files(&prepared_images).await;
        return Err(err);
    }
    if !chat.is_root_chat() {
        let mut live_sub = chat.clone();
        live_sub.status = "generating".to_string();
        state.broadcast_event(GlobalEvent::SubagentUpdated(live_sub));
    }

    let mut flushed_wakeups: Vec<MessageDto> = Vec::new();
    let queued_before_user = state.take_pending_wakeups(&chat_id);
    if !queued_before_user.is_empty() {
        let agent_notices: Vec<AgentInboxNotice> = queued_before_user
            .iter()
            .filter_map(|item| match item {
                WakeupNotice::Agent(a) => Some(a.clone()),
                WakeupNotice::Terminal(_) => None,
            })
            .collect();
        state.attach_agent_notices_to_turn(&chat_id, &agent_notices);

        let mut refreshed = HashSet::new();
        for item in &queued_before_user {
            if let WakeupNotice::Terminal(notice) = item {
                if refreshed.insert(notice.turn_seq) {
                    state
                        .snapshots
                        .finalize_or_refresh_turn_snapshot(&chat_id, notice.turn_seq)
                        .await;
                }
            }
        }

        for item in queued_before_user {
            let (wakeup_text, wakeup_src, explicit_origin) = match item {
                WakeupNotice::Terminal(notice) => (
                    format_terminal_wakeup_text(&notice),
                    notice.id,
                    None,
                ),
                WakeupNotice::Agent(notice) => (
                    format_agent_wakeup_text(&notice),
                    format!("agent:{}", notice.sender_name),
                    notice.origin_root_seq,
                ),
            };
            if let Ok(wakeup_msg) = db::chats::insert_message_with_origin(
                &state.db,
                &chat_id,
                "user",
                "",
                &wakeup_text,
                None,
                Some(&wakeup_src),
                explicit_origin,
                None,
                false,
            )
            .await
            {
                flushed_wakeups.push(wakeup_msg);
            }
        }
    }

    let user_msg = match db::chats::insert_user_message_with_attachments(
        &state.db,
        &chat_id,
        &trimmed_content,
        persisted_segments.as_deref(),
        &prepared_images,
    )
    .await
    {
        Ok(msg) => msg,
        Err(err) => {
            state.attachments.delete_prepared_files(&prepared_images).await;
            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
            return Err(err);
        }
    };

    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    let run_id = Uuid::new_v4().to_string();
    state.begin_live_turn(&chat_id, &run_id, Some(user_msg.seq));
    let sink = SseSink {
        state: state.clone(),
        chat_id: chat_id.clone(),
        run_id,
        is_wakeup: false,
        direct_tx: Some(sse_tx),
    };
    for wakeup_msg in flushed_wakeups {
        sink.try_emit_event(
            "user_saved",
            &json!({ "message": wakeup_msg }),
            LiveTurnPatch::UserSaved {
                seq: wakeup_msg.seq,
            },
        );
    }
    sink.try_emit_event(
        "user_saved",
        &json!({ "message": user_msg }),
        LiveTurnPatch::UserSaved { seq: user_msg.seq },
    );

    tokio::spawn(run_turn_stream(
        state,
        permit,
        chat,
        provider,
        model,
        user_msg.seq,
        title_prompt,
        title_image_urls,
        sink,
    ));

    Ok(Sse::new(ReceiverStream::new(sse_rx)).keep_alive(KeepAlive::default()))
}

/// Runs an autonomous turn when a background terminal finishes with `wake_on_exit = true`.
pub async fn handle_terminal_wakeup(state: AppState, notice: TerminalExitNotice) {
    let chat_id = notice.chat_id.clone();
    handle_wakeup_batch(state, chat_id, vec![WakeupNotice::Terminal(notice)]).await;
}

/// Delivers an incoming inter-agent message (`Spawn_Subagent` task or `Send_Agent_Message`), waking the recipient if idle.
pub fn deliver_agent_wakeup(state: AppState, notice: AgentInboxNotice) {
    let chat_id = notice.recipient_chat_id.clone();
    tokio::spawn(handle_wakeup_batch(
        state,
        chat_id,
        vec![WakeupNotice::Agent(notice)],
    ));
}

/// Runs an autonomous turn for one or more queued wakeup items (terminal exits and/or incoming agent messages) on `chat_id`.
pub fn handle_wakeup_batch(
    state: AppState,
    chat_id: String,
    mut notices: Vec<WakeupNotice>,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    Box::pin(async move {
        if notices.is_empty() {
            return;
        }

        let permit = loop {
            match state.try_begin_turn(&chat_id) {
                Ok(permit) => break permit,
                Err(AppError::Conflict(_)) => {
                    for notice in notices.drain(..) {
                        state.enqueue_wakeup(&chat_id, notice);
                    }
                    if state.is_generating(&chat_id) {
                        return;
                    }
                    notices = state.take_pending_wakeups(&chat_id);
                    if notices.is_empty() {
                        return;
                    }
                }
                Err(err) => {
                    tracing::warn!(chat_id = %chat_id, error = %err, "Failed to start wakeup turn");
                    return;
                }
            }
        };

        state.reset_turn_comm(&chat_id);
        let initial_agent_notices: Vec<AgentInboxNotice> = notices
            .iter()
            .filter_map(|item| match item {
                WakeupNotice::Agent(a) => Some(a.clone()),
                WakeupNotice::Terminal(_) => None,
            })
            .collect();
        state.attach_agent_notices_to_turn(&chat_id, &initial_agent_notices);

        let chat = match db::chats::get_chat(&state.db, &chat_id).await {
            Ok(chat) => chat,
            Err(err) => {
                let _ = state.take_turn_comm(&chat_id);
                tracing::warn!(chat_id = %chat_id, error = %err, "Skipping wakeup: chat not found");
                return;
            }
        };

        let (provider, model) = match resolve_provider_and_model(&state.db, &chat).await {
            Ok(pair) => pair,
            Err(err) => {
                resolve_turn_comm_on_abort(&state, &chat, &err.to_string());
                tracing::warn!(chat_id = %chat_id, error = %err, "Skipping wakeup: provider/model missing");
                return;
            }
        };

        if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "generating").await {
            resolve_turn_comm_on_abort(&state, &chat, &err.to_string());
            tracing::warn!(chat_id = %chat_id, error = %err, "Failed to mark chat generating for wakeup");
            return;
        }
        if !chat.is_root_chat() {
            let mut live_sub = chat.clone();
            live_sub.status = "generating".to_string();
            state.broadcast_event(GlobalEvent::SubagentUpdated(live_sub));
        }

        let run_id = Uuid::new_v4().to_string();
        state.begin_live_turn(&chat_id, &run_id, None);
        let _live_guard = LiveTurnGuard {
            state: state.clone(),
            chat_id: chat_id.clone(),
            run_id: run_id.clone(),
        };
        let sink = SseSink {
            state: state.clone(),
            chat_id: chat_id.clone(),
            run_id,
            is_wakeup: true,
            direct_tx: None,
        };

        let mut refreshed_seqs = HashSet::new();
        for item in &notices {
            if let WakeupNotice::Terminal(notice) = item {
                if refreshed_seqs.insert(notice.turn_seq) {
                    state
                        .snapshots
                        .finalize_or_refresh_turn_snapshot(&chat_id, notice.turn_seq)
                        .await;
                }
            }
        }

        let mut last_wakeup_text = String::new();
        let mut first_wakeup_seq: Option<i64> = None;
        for item in notices {
            let (wakeup_text, wakeup_src, explicit_origin) = match item {
                WakeupNotice::Terminal(notice) => (
                    format_terminal_wakeup_text(&notice),
                    notice.id,
                    None,
                ),
                WakeupNotice::Agent(notice) => (
                    format_agent_wakeup_text(&notice),
                    format!("agent:{}", notice.sender_name),
                    notice.origin_root_seq,
                ),
            };

            match db::chats::insert_message_with_origin(
                &state.db,
                &chat_id,
                "user",
                "",
                &wakeup_text,
                None,
                Some(&wakeup_src),
                explicit_origin,
                None,
                false,
            )
            .await
            {
                Ok(wakeup_msg) => {
                    first_wakeup_seq.get_or_insert(wakeup_msg.seq);
                    sink.emit_event(
                        "user_saved",
                        &json!({ "message": wakeup_msg }),
                        LiveTurnPatch::UserSaved {
                            seq: wakeup_msg.seq,
                        },
                    )
                    .await;
                    last_wakeup_text = wakeup_text;
                }
                Err(err) => {
                    let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
                    if !chat.is_root_chat() {
                        let mut idle_sub = chat.clone();
                        idle_sub.status = "idle".to_string();
                        state.broadcast_event(GlobalEvent::SubagentUpdated(idle_sub));
                    }
                    resolve_turn_comm_on_abort(&state, &chat, &err.to_string());
                    tracing::error!(chat_id = %chat_id, error = %err, "Failed to persist wakeup message");
                    drop(permit);
                    sink.finish_and_emit("error", &json!({ "message": err.to_string() }))
                        .await;
                    return;
                }
            }
        }

        let turn_seq = first_wakeup_seq.unwrap_or(1);
        run_turn_stream(
            state,
            permit,
            chat,
            provider,
            model,
            turn_seq,
            last_wakeup_text,
            Vec::new(),
            sink,
        )
        .await;
    })
}

fn resolve_turn_comm_on_abort(state: &AppState, chat: &ChatSummary, error_msg: &str) {
    let comm = state.take_turn_comm(&chat.id);
    let agent_name = agent_handle_of(chat);
    for senders in comm.sync_waiters.into_values() {
        for shared_tx in senders {
            if let Some(tx) = shared_tx
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                let _ = tx.send(AgentWaitOutcome {
                    agent_id: chat.id.clone(),
                    agent_name: agent_name.clone(),
                    output: error_msg.to_string(),
                    stopped: false,
                    is_error: true,
                });
            }
        }
    }
}

async fn resolve_provider_and_model(
    pool: &sqlx::SqlitePool,
    chat: &ChatSummary,
) -> Result<(ProviderRecord, String), AppError> {
    let provider_id = chat
        .provider_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::BadRequest("Select a provider first".to_string()))?
        .to_string();

    let model = chat.model.trim().to_string();
    if model.is_empty() {
        return Err(AppError::BadRequest("Select a model first".to_string()));
    }

    let provider = db::providers::get_provider_record(pool, &provider_id).await?;
    Ok((provider, model))
}

async fn resolve_chat_workspace(
    pool: &sqlx::SqlitePool,
    project_id: Option<&str>,
) -> (Option<PathBuf>, PathBuf) {
    if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        match db::projects::get_project(pool, pid).await {
            Ok(proj) => {
                let path = PathBuf::from(&proj.path);
                if path.is_dir() {
                    return (Some(path.clone()), path);
                }
                tracing::warn!(
                    project_id = %pid,
                    path = %proj.path,
                    "Project directory no longer exists; falling back to default workspace"
                );
            }
            Err(err) => {
                tracing::warn!(
                    project_id = %pid,
                    error = %err,
                    "Failed to load project for chat; falling back to default workspace"
                );
            }
        }
    }
    (None, default_workspace_dir())
}

fn format_terminal_wakeup_text(notice: &TerminalExitNotice) -> String {
    let output_body = if notice.output.trim().is_empty() {
        "(no output)"
    } else {
        notice.output.as_str()
    };
    format!(
        "[Background Terminal Finished]\nTerminal ID: {}\nCommand: {}\nWorking Directory: {}\nExit Code: {} ({}ms)\nOutput:\n{}",
        notice.id, notice.command, notice.cwd, notice.exit_code, notice.duration_ms, output_body
    )
}

fn format_agent_wakeup_text(notice: &AgentInboxNotice) -> String {
    if notice.is_auto_finish {
        format!(
            "[Subagent @{} Finished Task]\nSender ID: {}\nReport:\n{}",
            notice.sender_name, notice.sender_chat_id, notice.content
        )
    } else {
        format!(
            "[Agent Message from @{}]\nSender ID: {}\nMessage:\n{}",
            notice.sender_name, notice.sender_chat_id, notice.content
        )
    }
}

#[cfg(test)]
fn build_llm_messages(
    history: Vec<MessageDto>,
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    active_cwd: &Path,
    image_data_urls: &HashMap<String, String>,
) -> Vec<LlmMessage> {
    build_llm_messages_with_context(
        history,
        config_dir,
        project_path,
        active_cwd,
        image_data_urls,
        &AgentPromptContext::default(),
    )
}

fn build_llm_messages_with_context(
    history: Vec<MessageDto>,
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    active_cwd: &Path,
    image_data_urls: &HashMap<String, String>,
    agent_ctx: &AgentPromptContext<'_>,
) -> Vec<LlmMessage> {
    let mut out = vec![LlmMessage::system(tools::build_agent_system_prompt(
        config_dir,
        project_path,
        active_cwd,
        agent_ctx,
    ))];

    for msg in history {
        match msg.role.as_str() {
            "user" => {
                let msg_images: Vec<String> = msg
                    .images
                    .iter()
                    .filter_map(|img| image_data_urls.get(&img.id).cloned())
                    .collect();
                let user_text = if has_quote_segments(&msg.segments) {
                    format_segments_for_llm(&msg.segments)
                } else {
                    msg.content
                };
                if !msg_images.is_empty() {
                    out.push(LlmMessage::user_with_images(&user_text, &msg_images));
                } else if !user_text.trim().is_empty() {
                    out.push(LlmMessage::user(user_text));
                }
            }
            "assistant" => {
                let has_tool_calls = msg
                    .blocks
                    .iter()
                    .any(|block| matches!(block, TurnBlock::ToolCall { .. }));

                if !has_tool_calls {
                    if !msg.content.is_empty() {
                        out.push(LlmMessage::assistant(msg.content));
                    } else if (msg.stopped || msg.timings.is_none()) && !msg.thinking.is_empty() {
                        out.push(LlmMessage::assistant(STOPPED_TOOL_RESULT));
                    }
                    continue;
                }

                let mut pending_text = String::new();
                let mut pending_calls: Vec<(RawToolCall, String, Option<Box<MessageImageDto>>)> =
                    Vec::new();

                for block in msg.blocks {
                    match block {
                        TurnBlock::Thinking { .. } => {
                            if !pending_calls.is_empty() {
                                flush_tool_run(
                                    &mut out,
                                    &mut pending_text,
                                    &mut pending_calls,
                                    image_data_urls,
                                );
                            }
                        }
                        TurnBlock::Content { content } => {
                            if !pending_calls.is_empty() {
                                flush_tool_run(
                                    &mut out,
                                    &mut pending_text,
                                    &mut pending_calls,
                                    image_data_urls,
                                );
                            }
                            if !content.is_empty() {
                                if !pending_text.is_empty() {
                                    pending_text.push_str("\n\n");
                                }
                                pending_text.push_str(&content);
                            }
                        }
                        TurnBlock::ToolCall {
                            id,
                            name,
                            arguments,
                            extra_content,
                            result,
                            image,
                            ..
                        } => {
                            pending_calls.push((
                                RawToolCall {
                                    id,
                                    name,
                                    arguments,
                                    extra_content,
                                },
                                result.unwrap_or_else(|| STOPPED_TOOL_RESULT.to_string()),
                                image,
                            ));
                        }
                    }
                }

                if !pending_calls.is_empty() {
                    flush_tool_run(
                        &mut out,
                        &mut pending_text,
                        &mut pending_calls,
                        image_data_urls,
                    );
                }
                if !pending_text.is_empty() {
                    out.push(LlmMessage::assistant(pending_text));
                } else {
                    let fallback = if msg.stopped {
                        STOPPED_TOOL_RESULT
                    } else {
                        ENDED_AFTER_TOOLS_FALLBACK
                    };
                    out.push(LlmMessage::assistant(fallback));
                }
            }
            _ => {}
        }
    }

    if let Some(active_tail) = tools::format_active_agents_tail(agent_ctx) {
        if let Some(last_user) = out.iter_mut().rev().find(|m| m.role == "user") {
            last_user.append_text_suffix(&active_tail);
        } else {
            out.push(LlmMessage::user(active_tail));
        }
    }

    out
}

fn push_tool_images_message(out: &mut Vec<LlmMessage>, images: &[(String, String)]) {
    if images.is_empty() {
        return;
    }
    let names: Vec<&str> = images.iter().map(|(name, _)| name.as_str()).collect();
    let label = format!("Attached media from View_Media: {}", names.join(", "));
    let urls: Vec<String> = images.iter().map(|(_, url)| url.clone()).collect();
    out.push(LlmMessage::user_with_images(&label, &urls));
}

fn flush_tool_run(
    out: &mut Vec<LlmMessage>,
    pending_text: &mut String,
    pending_calls: &mut Vec<(RawToolCall, String, Option<Box<MessageImageDto>>)>,
    image_data_urls: &HashMap<String, String>,
) {
    let text = std::mem::take(pending_text);
    let content_opt = (!text.is_empty()).then_some(text);
    let raw_calls: Vec<RawToolCall> = pending_calls.iter().map(|(c, _, _)| c.clone()).collect();
    out.push(LlmMessage::assistant_with_tools(content_opt, &raw_calls));

    let mut step_images: Vec<(String, String)> = Vec::new();
    for (call, result, image) in pending_calls.drain(..) {
        out.push(LlmMessage::tool(call.id, result));
        if let Some(img) = image {
            if let Some(data_url) = image_data_urls.get(&img.id) {
                step_images.push((img.filename, data_url.clone()));
            }
        }
    }
    push_tool_images_message(out, &step_images);
}

fn push_stopped_tool_blocks(blocks: &mut Vec<TurnBlock>, calls: &[RawToolCall], cwd: &Path) {
    push_cancelled_tool_blocks(blocks, calls, cwd, STOPPED_TOOL_RESULT);
}

fn push_interrupted_tool_blocks(blocks: &mut Vec<TurnBlock>, calls: &[RawToolCall], cwd: &Path) {
    push_cancelled_tool_blocks(blocks, calls, cwd, INTERRUPTED_TOOL_RESULT);
}

fn push_cancelled_tool_blocks(
    blocks: &mut Vec<TurnBlock>,
    calls: &[RawToolCall],
    cwd: &Path,
    reason: &str,
) {
    for call in calls {
        let summary = tools::summarize_tool_call(&call.name, &call.arguments, cwd);
        blocks.push(TurnBlock::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            summary,
            arguments: call.arguments.clone(),
            extra_content: call.extra_content.clone(),
            result: Some(reason.to_string()),
            is_error: true,
            duration_ms: Some(0),
            image: None,
        });
    }
}

#[allow(clippy::too_many_arguments)]
async fn flush_assistant_checkpoint(
    state: &AppState,
    chat_id: &str,
    run_id: &str,
    checkpoint_msg_id: &mut Option<String>,
    thinking_buf: &str,
    content_buf: &str,
    blocks: &mut [TurnBlock],
    turn_tool_attachments: &[PreparedImage],
    committed_attachment_count: &mut usize,
    timings: Option<&TurnTimings>,
    stopped: bool,
    abort_reason: Option<&str>,
) -> Result<Option<MessageDto>, AppError> {
    if thinking_buf.is_empty() && content_buf.is_empty() && blocks.is_empty() {
        return Ok(None);
    }

    if let Some(reason) = abort_reason {
        let fallback = format!("[Interrupted: {reason}]");
        for block in blocks.iter_mut() {
            if let TurnBlock::ToolCall {
                result, is_error, ..
            } = block
            {
                if result.is_none() {
                    *result = Some(fallback.clone());
                    *is_error = true;
                }
            }
        }
    }

    let pending_slice = &turn_tool_attachments[*committed_attachment_count..];
    let saved = db::chats::upsert_assistant_checkpoint(
        &state.db,
        chat_id,
        checkpoint_msg_id.as_deref(),
        thinking_buf,
        content_buf,
        Some(blocks),
        pending_slice,
        timings,
        stopped,
    )
    .await?;

    if !pending_slice.is_empty() {
        state.attachments.clear_pending_images(pending_slice);
        *committed_attachment_count = turn_tool_attachments.len();
    }

    if checkpoint_msg_id.is_none() {
        state.set_live_turn_checkpoint_message_id(chat_id, run_id, &saved.id);
        *checkpoint_msg_id = Some(saved.id.clone());
    }

    Ok(Some(saved))
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_stream(
    state: AppState,
    permit: TurnPermit,
    chat: ChatSummary,
    provider: ProviderRecord,
    model: String,
    turn_seq: i64,
    user_prompt: String,
    title_image_urls: Vec<String>,
    sink: SseSink,
) {
    let chat_id = chat.id.clone();
    let _live_guard = LiveTurnGuard {
        state: state.clone(),
        chat_id: chat_id.clone(),
        run_id: sink.run_id.clone(),
    };
    let (project_path, active_cwd) =
        resolve_chat_workspace(&state.db, chat.project_id.as_deref()).await;

    let mut current_turn_seq = turn_seq;
    let outcome = run_turn_stream_inner(
        &state,
        &permit,
        &chat,
        &provider,
        &model,
        &user_prompt,
        &title_image_urls,
        &sink,
        project_path.as_deref(),
        &active_cwd,
        &mut current_turn_seq,
    )
    .await;

    if matches!(outcome, TurnRunResult::Failed { .. }) {
        state
            .snapshots
            .finalize_or_refresh_turn_snapshot(&chat_id, current_turn_seq)
            .await;
    }

    let (terminal_event_name, terminal_payload) = match &outcome {
        TurnRunResult::Completed {
            terminal_payload, ..
        } => ("done", terminal_payload.clone()),
        TurnRunResult::Failed {
            terminal_payload, ..
        } => ("error", terminal_payload.clone()),
    };

    let handing_off_to_steer = !permit.is_hard_stopped() && permit.has_waiting_handoff();
    let should_auto_delete = !handing_off_to_steer
        && chat.auto_delete_on_finish
        && chat.parent_chat_id.is_some()
        && !chat.is_side_chat;

    if should_auto_delete {
        let comm = state.take_turn_comm(&chat_id);
        let self_handle = agent_handle_of(&chat);
        drop(permit);
        sink.finish_and_emit(terminal_event_name, &terminal_payload)
            .await;

        let _ = crate::api::chats::purge_chat_and_descendants(&state, &chat_id, true).await;

        match &outcome {
            TurnRunResult::Completed {
                stopped, content, ..
            } => {
                for (waiter_id, senders) in comm.sync_waiters {
                    let explicit = comm
                        .explicit_replies_for_waiters
                        .get(&waiter_id)
                        .filter(|v| !v.is_empty())
                        .map(|v| v.join("\n\n"));
                    let reply_text = explicit.unwrap_or_else(|| content.clone());
                    for shared_tx in senders {
                        if let Some(tx) = shared_tx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                        {
                            let _ = tx.send(AgentWaitOutcome {
                                agent_id: chat_id.clone(),
                                agent_name: self_handle.clone(),
                                output: reply_text.clone(),
                                stopped: *stopped,
                                is_error: false,
                            });
                        }
                    }
                }

                if !*stopped {
                    let report_text = if content.trim().is_empty() {
                        "(completed task with no additional text)".to_string()
                    } else {
                        content.clone()
                    };
                    for (target_id, _target_name, origin_seq) in comm.auto_notify_targets {
                        if comm.sent_to.contains(&target_id) || target_id == chat_id {
                            continue;
                        }
                        deliver_agent_wakeup(
                            state.clone(),
                            AgentInboxNotice {
                                sender_chat_id: chat_id.clone(),
                                sender_name: self_handle.clone(),
                                recipient_chat_id: target_id,
                                content: report_text.clone(),
                                origin_root_seq: origin_seq,
                                is_auto_finish: true,
                                notify_sender_on_finish: false,
                                reply_tx: None,
                            },
                        );
                    }
                }
            }
            TurnRunResult::Failed { error, .. } => {
                for senders in comm.sync_waiters.into_values() {
                    for shared_tx in senders {
                        if let Some(tx) = shared_tx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                        {
                            let _ = tx.send(AgentWaitOutcome {
                                agent_id: chat_id.clone(),
                                agent_name: self_handle.clone(),
                                output: error.clone(),
                                stopped: false,
                                is_error: true,
                            });
                        }
                    }
                }
            }
        }
        return;
    }

    let pending_comm = (!handing_off_to_steer).then(|| state.take_turn_comm(&chat_id));
    drop(permit);
    sink.finish_and_emit(terminal_event_name, &terminal_payload)
        .await;

    if let Some(comm) = pending_comm {
        let self_handle = agent_handle_of(&chat);

        match &outcome {
            TurnRunResult::Completed {
                stopped, content, ..
            } => {
                for (waiter_id, senders) in comm.sync_waiters {
                    let explicit = comm
                        .explicit_replies_for_waiters
                        .get(&waiter_id)
                        .filter(|v| !v.is_empty())
                        .map(|v| v.join("\n\n"));
                    let reply_text = explicit.unwrap_or_else(|| content.clone());
                    for shared_tx in senders {
                        if let Some(tx) = shared_tx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                        {
                            let _ = tx.send(AgentWaitOutcome {
                                agent_id: chat_id.clone(),
                                agent_name: self_handle.clone(),
                                output: reply_text.clone(),
                                stopped: *stopped,
                                is_error: false,
                            });
                        }
                    }
                }

                if !*stopped {
                    let root_chat_id = root_id_of(&chat).to_string();
                    let report_text = if content.trim().is_empty() {
                        "(completed task with no additional text)".to_string()
                    } else {
                        content.clone()
                    };
                    for (target_id, target_name, origin_seq) in comm.auto_notify_targets {
                        if comm.sent_to.contains(&target_id) || target_id == chat_id {
                            continue;
                        }
                        if let Ok(edge) = insert_agent_message(
                            &state.db,
                            &root_chat_id,
                            &chat_id,
                            &self_handle,
                            &target_id,
                            &target_name,
                            &report_text,
                            origin_seq,
                        )
                        .await
                        {
                            state.broadcast_event(GlobalEvent::AgentMessageSent(edge));
                        }
                        deliver_agent_wakeup(
                            state.clone(),
                            AgentInboxNotice {
                                sender_chat_id: chat_id.clone(),
                                sender_name: self_handle.clone(),
                                recipient_chat_id: target_id,
                                content: report_text.clone(),
                                origin_root_seq: origin_seq,
                                is_auto_finish: true,
                                notify_sender_on_finish: false,
                                reply_tx: None,
                            },
                        );
                    }
                }
            }
            TurnRunResult::Failed { error, .. } => {
                for senders in comm.sync_waiters.into_values() {
                    for shared_tx in senders {
                        if let Some(tx) = shared_tx
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .take()
                        {
                            let _ = tx.send(AgentWaitOutcome {
                                agent_id: chat_id.clone(),
                                agent_name: self_handle.clone(),
                                output: error.clone(),
                                stopped: false,
                                is_error: true,
                            });
                        }
                    }
                }
            }
        }
    }

    if !chat.is_root_chat() {
        let mut updated_sub = db::chats::get_chat(&state.db, &chat_id)
            .await
            .unwrap_or_else(|_| chat.clone());
        updated_sub.status = if state.is_generating(&chat_id) {
            "generating".to_string()
        } else {
            "idle".to_string()
        };
        state.broadcast_event(GlobalEvent::SubagentUpdated(updated_sub));
    }

    if !state.is_generating(&chat_id)
        && matches!(outcome, TurnRunResult::Completed { stopped: false, .. })
    {
        let queued = state.take_pending_wakeups(&chat_id);
        if !queued.is_empty() {
            tokio::spawn(handle_wakeup_batch(state, chat_id, queued));
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_stream_inner(
    state: &AppState,
    permit: &TurnPermit,
    chat: &ChatSummary,
    provider: &ProviderRecord,
    model: &str,
    user_prompt: &str,
    title_image_urls: &[String],
    sink: &SseSink,
    project_path: Option<&Path>,
    active_cwd: &Path,
    current_turn_seq: &mut i64,
) -> TurnRunResult {
    let chat_id = chat.id.clone();
    let mut tracker = StageTracker::new(StageName::BuildingPrompt);
    send_stage_event(sink, &tracker).await;

    let own_history = match db::chats::list_messages(&state.db, &chat_id).await {
        Ok(msgs) => msgs,
        Err(err) => {
            let timings = tracker.finish();
            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
            tracing::error!(chat_id = %chat_id, error = %err, "Failed to load chat history");
            let err_str = err.to_string();
            return TurnRunResult::Failed {
                terminal_payload: json!({ "message": err_str, "timings": timings }),
                error: err_str,
            };
        }
    };

    let root_id = root_id_of(chat);
    let history = if chat.is_side_chat {
        let mut combined = db::chats::get_chat_snapshot_messages(&state.db, &chat_id)
            .await
            .unwrap_or_default();
        if combined.last().is_some_and(|m| m.role == "user") {
            combined.push(MessageDto {
                id: String::new(),
                chat_id: chat_id.clone(),
                seq: 0,
                role: "assistant".to_string(),
                thinking: String::new(),
                content: "[Side chat branched while @main is still processing the message above. Handle only the side-chat messages below.]".to_string(),
                segments: Vec::new(),
                blocks: Vec::new(),
                images: Vec::new(),
                wakeup_source: None,
                origin_root_seq: None,
                timings: None,
                stopped: false,
                created_at: String::new(),
            });
        } else if let Some(last) = combined
            .last_mut()
            .filter(|m| m.role == "assistant" && m.timings.is_none())
        {
            let branch_note = "[Side chat branched while @main is still working above. Handle only the side-chat messages below.]";
            if !last.content.is_empty() {
                last.content.push_str("\n\n");
            }
            last.content.push_str(branch_note);
            append_turn_text_block(&mut last.blocks, false, branch_note);
        }
        combined.extend(own_history);
        combined
    } else {
        own_history
    };

    let mut image_data_urls = match state.attachments.load_chat_image_data_urls(&chat_id).await {
        Ok(map) => map,
        Err(err) => {
            let timings = tracker.finish();
            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
            tracing::error!(chat_id = %chat_id, error = %err, "Failed to load chat image attachments");
            let err_str = err.to_string();
            return TurnRunResult::Failed {
                terminal_payload: json!({ "message": err_str, "timings": timings }),
                error: err_str,
            };
        }
    };
    if chat.is_side_chat {
        if let Ok(root_imgs) = state.attachments.load_chat_image_data_urls(root_id).await {
            for (k, v) in root_imgs {
                image_data_urls.entry(k).or_insert(v);
            }
        }
    }

    let configured_providers = db::providers::list_providers(&state.db)
        .await
        .unwrap_or_default();
    let since_1h = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let external_chats: Vec<ChatSummary> = list_recent_or_generating_chats(&state.db, &since_1h)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.id != root_id && c.root_chat_id.as_deref() != Some(root_id))
        .map(|mut c| {
            c.status = if state.is_generating(&c.id) {
                "generating".to_string()
            } else {
                "idle".to_string()
            };
            c
        })
        .collect();

    let mut swarm_roster: Vec<ChatSummary> = Vec::new();
    let mut parent_handle_owned: Option<String> = None;
    if let Ok(peers) = list_root_session_peers(&state.db, root_id).await {
        if !peers.is_empty() || !chat.is_root_chat() || !external_chats.is_empty() {
            if let Ok(mut root_row) = db::chats::get_chat(&state.db, root_id).await {
                root_row.status = if state.is_generating(&root_row.id) {
                    "generating".to_string()
                } else {
                    "idle".to_string()
                };
                swarm_roster.push(root_row);
            }
            for mut p in peers {
                p.status = if state.is_generating(&p.id) {
                    "generating".to_string()
                } else {
                    "idle".to_string()
                };
                if chat.parent_chat_id.as_deref() == Some(p.id.as_str()) {
                    parent_handle_owned = Some(agent_handle_of(&p));
                }
                swarm_roster.push(p);
            }
        }
    }
    if chat.parent_chat_id.is_some() && parent_handle_owned.is_none() {
        parent_handle_owned = Some("main".to_string());
    }

    let agent_prompt_ctx = AgentPromptContext {
        self_chat: Some(chat),
        parent_handle: parent_handle_owned.as_deref(),
        providers: &configured_providers,
        teammates: &swarm_roster,
        external_chats: &external_chats,
    };

    let mut llm_messages = build_llm_messages_with_context(
        history,
        Some(state.config_dir.as_path()),
        project_path,
        active_cwd,
        &image_data_urls,
        &agent_prompt_ctx,
    );
    let tools_schema = tools::openai_tool_definitions_for_chat_with_mcp(Some(chat), Some(&state.mcp));

    let mut needs_title = chat.parent_chat_id.is_none()
        && chat.title.trim().is_empty()
        && !state.is_generating_title(&chat_id);
    let mut title_rx: Option<watch::Receiver<Option<String>>> = None;
    let mut title_emitted = false;
    let turn_succeeded = Arc::new(AtomicBool::new(false));

    let mut blocks: Vec<TurnBlock> = Vec::new();
    let mut turn_tool_attachments: Vec<PreparedImage> = Vec::new();
    let mut committed_attachment_count: usize = 0;
    let mut checkpoint_msg_id: Option<String> = None;
    let mut last_checkpoint_at = std::time::Instant::now();
    let mut checkpoint_dirty = false;
    let mut thinking_buf = String::new();
    let mut content_buf = String::new();
    let mut needs_content_separator = false;

    loop {
        let (llm_tx, mut llm_rx) = mpsc::channel::<LlmStreamEvent>(LLM_CHANNEL_CAPACITY);
        let cancel_rx = permit.subscribe();
        let steer_rx = permit.subscribe_steer();
        let llm_cancel_rx = permit.subscribe_llm_cancel();

        tokio::spawn(client::stream_chat_with_tools_and_session(
            state.http.clone(),
            provider.base_url.clone(),
            provider.api_key.clone(),
            model.to_string(),
            chat.reasoning,
            llm_messages.clone(),
            Some(tools_schema.clone()),
            Some(chat_id.clone()),
            llm_cancel_rx,
            llm_tx,
        ));

        let mut iter_thinking = String::new();
        let mut iter_content = String::new();
        let mut pending_calls: Option<Vec<RawToolCall>> = None;

        let step_outcome = loop {
            let event = tokio::select! {
                biased;
                maybe_event = llm_rx.recv() => maybe_event,
                maybe_title = wait_for_title(&mut title_rx), if title_rx.is_some() => {
                    title_rx = None;
                    if let Some(generated_title) = maybe_title.filter(|t| !t.is_empty()) {
                        title_emitted = true;
                        sink.emit_event(
                            "title_updated",
                            &json!({ "chat_id": chat_id, "title": generated_title }),
                            LiveTurnPatch::None,
                        )
                        .await;
                    }
                    continue;
                }
            };

            let Some(stream_event) = event else {
                state.cancel_title_generation(&chat_id);
                let timings = tracker.finish();
                let msg_err = "Stream terminated unexpectedly".to_string();
                let saved_message = flush_assistant_checkpoint(
                    state,
                    &chat_id,
                    &sink.run_id,
                    &mut checkpoint_msg_id,
                    &thinking_buf,
                    &content_buf,
                    &mut blocks,
                    &turn_tool_attachments,
                    &mut committed_attachment_count,
                    Some(&timings),
                    true,
                    Some(&msg_err),
                )
                .await
                .ok()
                .flatten();
                state
                    .attachments
                    .cleanup_pending_and_files(&turn_tool_attachments[committed_attachment_count..])
                    .await;
                let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
                tracing::error!(chat_id = %chat_id, "LLM stream channel closed unexpectedly");
                let payload = json!({
                    "message": msg_err,
                    "timings": timings,
                    "saved_message": saved_message,
                });
                break StepOutcome::Aborted {
                    error: msg_err,
                    payload,
                };
            };

            match stream_event {
                LlmStreamEvent::StageEntered(stage) => {
                    if tracker.advance(stage) {
                        send_stage_event(sink, &tracker).await;
                    }
                    if checkpoint_dirty
                        && stage == StageName::RunningTool
                        && flush_assistant_checkpoint(
                            state,
                            &chat_id,
                            &sink.run_id,
                            &mut checkpoint_msg_id,
                            &thinking_buf,
                            &content_buf,
                            &mut blocks,
                            &turn_tool_attachments,
                            &mut committed_attachment_count,
                            None,
                            false,
                            None,
                        )
                        .await
                        .is_ok()
                    {
                        checkpoint_dirty = false;
                        last_checkpoint_at = std::time::Instant::now();
                    }
                    if needs_title && stage == StageName::WaitingResponse {
                        needs_title = false;
                        title_rx = Some(state.spawn_title_generation(
                            &chat_id,
                            provider.base_url.clone(),
                            provider.api_key.clone(),
                            model.to_string(),
                            user_prompt.to_string(),
                            title_image_urls.to_vec(),
                            permit.subscribe(),
                            Arc::clone(&turn_succeeded),
                        ));
                    }
                }
                LlmStreamEvent::ThinkingDelta(delta) => {
                    thinking_buf.push_str(&delta);
                    iter_thinking.push_str(&delta);
                    append_turn_text_block(&mut blocks, true, &delta);
                    checkpoint_dirty = true;
                    sink.emit_event(
                        "thinking",
                        &json!({ "delta": delta }),
                        LiveTurnPatch::Thinking { delta: &delta },
                    )
                    .await;
                    if (checkpoint_msg_id.is_none()
                        || last_checkpoint_at.elapsed() >= STREAM_CHECKPOINT_INTERVAL)
                        && flush_assistant_checkpoint(
                            state,
                            &chat_id,
                            &sink.run_id,
                            &mut checkpoint_msg_id,
                            &thinking_buf,
                            &content_buf,
                            &mut blocks,
                            &turn_tool_attachments,
                            &mut committed_attachment_count,
                            None,
                            false,
                            None,
                        )
                        .await
                        .is_ok()
                    {
                        checkpoint_dirty = false;
                        last_checkpoint_at = std::time::Instant::now();
                    }
                }
                LlmStreamEvent::ContentDelta(delta) => {
                    if needs_content_separator && !content_buf.is_empty() && !delta.is_empty() {
                        content_buf.push_str("\n\n");
                        needs_content_separator = false;
                    }
                    content_buf.push_str(&delta);
                    iter_content.push_str(&delta);
                    append_turn_text_block(&mut blocks, false, &delta);
                    checkpoint_dirty = true;
                    sink.emit_event(
                        "content",
                        &json!({ "delta": delta }),
                        LiveTurnPatch::Content { delta: &delta },
                    )
                    .await;
                    if (checkpoint_msg_id.is_none()
                        || last_checkpoint_at.elapsed() >= STREAM_CHECKPOINT_INTERVAL)
                        && flush_assistant_checkpoint(
                            state,
                            &chat_id,
                            &sink.run_id,
                            &mut checkpoint_msg_id,
                            &thinking_buf,
                            &content_buf,
                            &mut blocks,
                            &turn_tool_attachments,
                            &mut committed_attachment_count,
                            None,
                            false,
                            None,
                        )
                        .await
                        .is_ok()
                    {
                        checkpoint_dirty = false;
                        last_checkpoint_at = std::time::Instant::now();
                    }
                }
                LlmStreamEvent::ToolCallsReady(calls) => {
                    pending_calls = Some(calls);
                }
                LlmStreamEvent::Finished { stopped } => {
                    break StepOutcome::Finished { stopped };
                }
                LlmStreamEvent::Failed(err_msg) => {
                    state.cancel_title_generation(&chat_id);
                    let timings = tracker.finish();
                    let saved_message = flush_assistant_checkpoint(
                        state,
                        &chat_id,
                        &sink.run_id,
                        &mut checkpoint_msg_id,
                        &thinking_buf,
                        &content_buf,
                        &mut blocks,
                        &turn_tool_attachments,
                        &mut committed_attachment_count,
                        Some(&timings),
                        true,
                        Some(&err_msg),
                    )
                    .await
                    .ok()
                    .flatten();
                    state
                        .attachments
                        .cleanup_pending_and_files(&turn_tool_attachments[committed_attachment_count..])
                        .await;
                    if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "idle").await
                    {
                        tracing::error!(chat_id = %chat_id, error = %err, "Failed to reset chat status");
                    }
                    tracing::error!(
                        chat_id = %chat_id,
                        model = %model,
                        total_ms = timings.total_ms,
                        error = %err_msg,
                        "Chat turn failed"
                    );
                    let payload = json!({
                        "message": err_msg,
                        "timings": timings,
                        "saved_message": saved_message,
                    });
                    break StepOutcome::Aborted {
                        error: err_msg,
                        payload,
                    };
                }
            }
        };

        let mut stopped = match step_outcome {
            StepOutcome::Finished { stopped } => stopped,
            StepOutcome::Aborted { error, payload } => {
                return TurnRunResult::Failed {
                    error,
                    terminal_payload: payload,
                };
            }
        };

        if !stopped {
            if let Some(calls) = pending_calls.take().filter(|c| !c.is_empty()) {
                if tracker.advance(StageName::RunningTool) {
                    send_stage_event(sink, &tracker).await;
                }

                let iter_content_opt = (!iter_content.is_empty()).then_some(iter_content.clone());
                let iter_thinking_opt = (!provider.base_url.contains("://api.openai.com")
                    && !iter_thinking.is_empty())
                .then_some(iter_thinking);
                llm_messages.push(
                    LlmMessage::assistant_with_tools(iter_content_opt, &calls)
                        .with_reasoning(iter_thinking_opt),
                );

                if *cancel_rx.borrow() {
                    stopped = true;
                    push_stopped_tool_blocks(&mut blocks, &calls, active_cwd);
                } else if *steer_rx.borrow() {
                    stopped = true;
                    push_interrupted_tool_blocks(&mut blocks, &calls, active_cwd);
                } else {
                    for call in &calls {
                        let summary = tools::summarize_tool_call_with_mcp(
                            &call.name,
                            &call.arguments,
                            active_cwd,
                            Some(&state.mcp),
                        );
                        blocks.push(TurnBlock::ToolCall {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            summary: summary.clone(),
                            arguments: call.arguments.clone(),
                            extra_content: call.extra_content.clone(),
                            result: None,
                            is_error: false,
                            duration_ms: None,
                            image: None,
                        });

                        sink.emit_event(
                            "tool_call_start",
                            &json!({
                                "id": call.id,
                                "name": call.name,
                                "summary": summary,
                                "arguments": call.arguments,
                            }),
                            LiveTurnPatch::ToolCallStart {
                                id: &call.id,
                                name: &call.name,
                                summary: &summary,
                                arguments: &call.arguments,
                            },
                        )
                        .await;
                    }

                    if flush_assistant_checkpoint(
                        state,
                        &chat_id,
                        &sink.run_id,
                        &mut checkpoint_msg_id,
                        &thinking_buf,
                        &content_buf,
                        &mut blocks,
                        &turn_tool_attachments,
                        &mut committed_attachment_count,
                        None,
                        false,
                        None,
                    )
                    .await
                    .is_ok()
                    {
                        checkpoint_dirty = false;
                        last_checkpoint_at = std::time::Instant::now();
                    }

                    let turn_seq_val = *current_turn_seq;
                    let mut pending_tools: futures::stream::FuturesUnordered<_> = calls
                        .iter()
                        .enumerate()
                        .map(|(idx, call)| {
                            let cancel_rx = cancel_rx.clone();
                            let steer_rx = steer_rx.clone();
                            let chat_id_ref = chat_id.as_str();
                            let project_id_ref = chat.project_id.as_deref();
                            let terminals_ref = &state.terminals;
                            let snapshots_ref = &state.snapshots;
                            let attachments_ref = &state.attachments;
                            async move {
                                let tool_ctx = ToolContext {
                                    chat_id: chat_id_ref,
                                    tool_call_id: call.id.as_str(),
                                    turn_seq: turn_seq_val,
                                    project_id: project_id_ref,
                                    project_path,
                                    default_cwd: active_cwd,
                                    terminals: terminals_ref,
                                    snapshots: Some(snapshots_ref),
                                    attachments: Some(attachments_ref),
                                    state: Some(state),
                                    chat: Some(chat),
                                    cancel_rx,
                                    steer_rx,
                                };
                                (idx, tools::execute_tool(&tool_ctx, &call.name, &call.arguments).await)
                            }
                        })
                        .collect();

                    let mut ordered_tool_outputs: Vec<Option<String>> = vec![None; calls.len()];
                    let mut ordered_tool_images: Vec<Option<(MessageImageDto, String)>> =
                        (0..calls.len()).map(|_| None).collect();

                    while let Some((idx, outcome)) = futures::StreamExt::next(&mut pending_tools).await {
                        let call = &calls[idx];
                        let tool_image_dto = outcome.image.map(|att| {
                            let dto = att.dto.clone();
                            ordered_tool_images[idx] = Some((att.dto, att.data_url));
                            turn_tool_attachments.push(att.prepared);
                            dto
                        });

                        if let Some(TurnBlock::ToolCall {
                            result,
                            is_error,
                            duration_ms,
                            image,
                            ..
                        }) = blocks
                            .iter_mut()
                            .rev()
                            .find(|b| matches!(b, TurnBlock::ToolCall { id, .. } if id == &call.id))
                        {
                            *result = Some(outcome.output.clone());
                            *is_error = outcome.is_error;
                            *duration_ms = Some(outcome.duration_ms);
                            *image = tool_image_dto.clone().map(Box::new);
                        }

                        let mut result_payload = json!({
                            "id": call.id,
                            "result": outcome.output,
                            "is_error": outcome.is_error,
                            "duration_ms": outcome.duration_ms,
                        });
                        if let Some(ref dto) = tool_image_dto {
                            result_payload["image"] = json!(dto);
                        }
                        sink.emit_event(
                            "tool_call_result",
                            &result_payload,
                            LiveTurnPatch::ToolCallResult {
                                id: &call.id,
                                result: &outcome.output,
                                is_error: outcome.is_error,
                                duration_ms: outcome.duration_ms,
                                image: tool_image_dto.as_ref(),
                            },
                        )
                        .await;

                        if flush_assistant_checkpoint(
                            state,
                            &chat_id,
                            &sink.run_id,
                            &mut checkpoint_msg_id,
                            &thinking_buf,
                            &content_buf,
                            &mut blocks,
                            &turn_tool_attachments,
                            &mut committed_attachment_count,
                            None,
                            false,
                            None,
                        )
                        .await
                        .is_ok()
                        {
                            checkpoint_dirty = false;
                            last_checkpoint_at = std::time::Instant::now();
                        }

                        ordered_tool_outputs[idx] = Some(outcome.output);
                    }

                    let mut step_images: Vec<(String, String)> = Vec::new();
                    for (idx, call) in calls.iter().enumerate() {
                        if let Some((dto, data_url)) = ordered_tool_images[idx].take() {
                            step_images.push((dto.filename, data_url));
                        }
                        let output = ordered_tool_outputs[idx].take().unwrap_or_default();
                        llm_messages.push(LlmMessage::tool(call.id.clone(), output));
                    }
                    push_tool_images_message(&mut llm_messages, &step_images);

                    if *cancel_rx.borrow() || *steer_rx.borrow() {
                        stopped = true;
                    }
                }

                needs_content_separator = true;

                if !stopped {
                    let queued = state.take_pending_wakeups(&chat_id);
                    if !queued.is_empty() {
                        let mid_agent_notices: Vec<AgentInboxNotice> = queued
                            .iter()
                            .filter_map(|item| match item {
                                WakeupNotice::Agent(a) => Some(a.clone()),
                                WakeupNotice::Terminal(_) => None,
                            })
                            .collect();
                        state.attach_agent_notices_to_turn(&chat_id, &mid_agent_notices);

                        state
                            .snapshots
                            .finalize_or_refresh_turn_snapshot(&chat_id, *current_turn_seq)
                            .await;
                        let mut refreshed = HashSet::new();
                        refreshed.insert(*current_turn_seq);
                        for item in &queued {
                            if let WakeupNotice::Terminal(notice) = item {
                                if refreshed.insert(notice.turn_seq) {
                                    state
                                        .snapshots
                                        .finalize_or_refresh_turn_snapshot(&chat_id, notice.turn_seq)
                                        .await;
                                }
                            }
                        }

                        let mut next_turn_seq: Option<i64> = None;
                        for item in queued {
                            let (wakeup_text, wakeup_src, explicit_origin) = match item {
                                WakeupNotice::Terminal(notice) => (
                                    format_terminal_wakeup_text(&notice),
                                    notice.id,
                                    None,
                                ),
                                WakeupNotice::Agent(notice) => (
                                    format_agent_wakeup_text(&notice),
                                    format!("agent:{}", notice.sender_name),
                                    notice.origin_root_seq,
                                ),
                            };
                            match db::chats::insert_message_with_origin(
                                &state.db,
                                &chat_id,
                                "user",
                                "",
                                &wakeup_text,
                                None,
                                Some(&wakeup_src),
                                explicit_origin,
                                None,
                                false,
                            )
                            .await
                            {
                                Ok(wakeup_msg) => {
                                    next_turn_seq.get_or_insert(wakeup_msg.seq);
                                    sink.emit_event(
                                        "user_saved",
                                        &json!({ "message": wakeup_msg }),
                                        LiveTurnPatch::UserSaved {
                                            seq: wakeup_msg.seq,
                                        },
                                    )
                                    .await;
                                    llm_messages.push(LlmMessage::user(wakeup_text));
                                }
                                Err(err) => {
                                    state.cancel_title_generation(&chat_id);
                                    let timings = tracker.finish();
                                    let err_str = err.to_string();
                                    let saved_message = flush_assistant_checkpoint(
                                        state,
                                        &chat_id,
                                        &sink.run_id,
                                        &mut checkpoint_msg_id,
                                        &thinking_buf,
                                        &content_buf,
                                        &mut blocks,
                                        &turn_tool_attachments,
                                        &mut committed_attachment_count,
                                        Some(&timings),
                                        true,
                                        Some(&err_str),
                                    )
                                    .await
                                    .ok()
                                    .flatten();
                                    state
                                        .attachments
                                        .cleanup_pending_and_files(
                                            &turn_tool_attachments[committed_attachment_count..],
                                        )
                                        .await;
                                    let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle")
                                        .await;
                                    tracing::error!(
                                        chat_id = %chat_id,
                                        error = %err_str,
                                        "Failed to persist queued wakeup message"
                                    );
                                    let payload = json!({
                                        "message": err_str,
                                        "timings": timings,
                                        "saved_message": saved_message,
                                    });
                                    return TurnRunResult::Failed {
                                        error: err_str,
                                        terminal_payload: payload,
                                    };
                                }
                            }
                        }

                        if let Some(seq) = next_turn_seq {
                            *current_turn_seq = seq;
                        }
                    }

                    if tracker.advance(StageName::BuildingPrompt) {
                        send_stage_event(sink, &tracker).await;
                    }
                    continue;
                }
            }
        }

        let hard_stopped = permit.is_hard_stopped();
        if hard_stopped {
            state.cancel_title_generation(&chat_id);
        } else {
            turn_succeeded.store(true, Ordering::Release);
            if !title_emitted {
                let ready_title = title_rx
                    .as_ref()
                    .and_then(|rx| rx.borrow().clone())
                    .filter(|t| !t.is_empty());
                if let Some(generated_title) = ready_title {
                    title_emitted = true;
                    sink.emit_event(
                        "title_updated",
                        &json!({ "chat_id": chat_id, "title": generated_title }),
                        LiveTurnPatch::None,
                    )
                    .await;
                }
            }
        }

        let title_pending = !hard_stopped && !title_emitted && state.is_generating_title(&chat_id);
        let timings = tracker.finish();

        let _ = checkpoint_dirty;
        let saved_message =
            if !thinking_buf.is_empty() || !content_buf.is_empty() || !blocks.is_empty() {
                match flush_assistant_checkpoint(
                    state,
                    &chat_id,
                    &sink.run_id,
                    &mut checkpoint_msg_id,
                    &thinking_buf,
                    &content_buf,
                    &mut blocks,
                    &turn_tool_attachments,
                    &mut committed_attachment_count,
                    Some(&timings),
                    stopped,
                    None,
                )
                .await
                {
                    Ok(Some(msg)) => Some(msg),
                    Ok(None) => None,
                    Err(err) => {
                        state
                            .attachments
                            .cleanup_pending_and_files(
                                &turn_tool_attachments[committed_attachment_count..],
                            )
                            .await;
                        if !permit.has_waiting_handoff() {
                            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
                        }
                        let err_str = err.to_string();
                        tracing::error!(
                            chat_id = %chat_id,
                            error = %err_str,
                            "Failed to persist assistant message"
                        );
                        return TurnRunResult::Failed {
                            terminal_payload: json!({ "message": err_str, "timings": timings }),
                            error: err_str,
                        };
                    }
                }
            } else {
                state
                    .attachments
                    .cleanup_pending_and_files(&turn_tool_attachments[committed_attachment_count..])
                    .await;
                None
            };

        if !permit.has_waiting_handoff() {
            if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "idle").await {
                tracing::error!(chat_id = %chat_id, error = %err, "Failed to reset chat status");
            }
        }

        state
            .snapshots
            .finalize_or_refresh_turn_snapshot(&chat_id, *current_turn_seq)
            .await;

        tracing::info!(
            chat_id = %chat_id,
            model = %model,
            stopped = stopped,
            total_ms = timings.total_ms,
            stages = ?timings.stages,
            thinking_len = thinking_buf.len(),
            content_len = content_buf.len(),
            block_count = blocks.len(),
            "Completed chat turn"
        );

        return TurnRunResult::Completed {
            stopped,
            content: content_buf,
            terminal_payload: json!({
                "message": saved_message,
                "timings": timings,
                "stopped": stopped,
                "title_pending": title_pending,
            }),
        };
    }
}

async fn wait_for_title(rx: &mut Option<watch::Receiver<Option<String>>>) -> Option<String> {
    let Some(receiver) = rx.as_mut() else {
        return std::future::pending().await;
    };
    if receiver.borrow().is_none() && receiver.changed().await.is_err() {
        return None;
    }
    receiver.borrow().clone()
}

async fn send_stage_event(sink: &SseSink, tracker: &StageTracker) {
    let Some(stage) = tracker.current() else {
        return;
    };
    let payload = StageEventPayload {
        stage,
        completed: &tracker.completed,
        elapsed_total_ms: tracker.elapsed_total_ms(),
    };
    sink.emit_event(
        "stage",
        &payload,
        LiveTurnPatch::Stage {
            stage,
            completed: &tracker.completed,
        },
    )
    .await;
}

fn build_sse_event<T: Serialize>(
    event_name: &str,
    payload: &T,
    sse_id: Option<&str>,
) -> Option<Event> {
    match serde_json::to_string(payload) {
        Ok(data) => {
            let mut ev = Event::default().event(event_name).data(data);
            if let Some(id) = sse_id {
                ev = ev.id(id);
            }
            Some(ev)
        }
        Err(err) => {
            tracing::error!(event = event_name, error = %err, "Failed to serialize SSE payload");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn msg(role: &str, content: &str, blocks: Vec<TurnBlock>) -> MessageDto {
        MessageDto {
            id: "m1".to_string(),
            chat_id: "c1".to_string(),
            seq: 1,
            role: role.to_string(),
            thinking: String::new(),
            content: content.to_string(),
            segments: Vec::new(),
            images: Vec::new(),
            blocks,
            wakeup_source: None,
            origin_root_seq: None,
            timings: None,
            stopped: false,
            created_at: "2026-11-14T10:00:00Z".to_string(),
        }
    }

    #[test]
    fn stage_tracker_records_ordered_stages_and_total_ms() {
        let mut tracker = StageTracker::new(StageName::BuildingPrompt);
        std::thread::sleep(Duration::from_millis(2));
        tracker.advance(StageName::SendingRequest);
        // Duplicate advance to the same stage should be ignored.
        tracker.advance(StageName::SendingRequest);
        std::thread::sleep(Duration::from_millis(2));
        tracker.advance(StageName::WaitingResponse);
        tracker.advance(StageName::Thinking);
        tracker.advance(StageName::RunningTool);
        tracker.advance(StageName::Streaming);

        let timings = tracker.finish();
        assert_eq!(timings.stages.len(), 6);
        assert_eq!(timings.stages[0].stage, StageName::BuildingPrompt);
        assert_eq!(timings.stages[1].stage, StageName::SendingRequest);
        assert_eq!(timings.stages[2].stage, StageName::WaitingResponse);
        assert_eq!(timings.stages[3].stage, StageName::Thinking);
        assert_eq!(timings.stages[4].stage, StageName::RunningTool);
        assert_eq!(timings.stages[5].stage, StageName::Streaming);

        let sum: u64 = timings.stages.iter().map(|s| s.duration_ms).sum();
        assert!(timings.total_ms >= sum);
        assert!(timings.stages.iter().all(|s| s.duration_ms >= 1));
    }

    #[test]
    fn append_text_block_merges_adjacent_matching_variants() {
        let mut blocks = Vec::new();
        append_turn_text_block(&mut blocks, true, "plan ");
        append_turn_text_block(&mut blocks, true, "step");
        append_turn_text_block(&mut blocks, false, "hello ");
        append_turn_text_block(&mut blocks, false, "world");
        blocks.push(TurnBlock::ToolCall {
            id: "call_1".to_string(),
            name: "Read_File".to_string(),
            summary: "a.rs".to_string(),
            arguments: "{}".to_string(),
            extra_content: None,
            result: Some("ok".to_string()),
            is_error: false,
            duration_ms: Some(1),
            image: None,
        });
        append_turn_text_block(&mut blocks, false, "done");

        assert_eq!(blocks.len(), 4);
        assert_eq!(
            blocks[0],
            TurnBlock::Thinking {
                content: "plan step".to_string()
            }
        );
        assert_eq!(
            blocks[1],
            TurnBlock::Content {
                content: "hello world".to_string()
            }
        );
        assert_eq!(
            blocks[3],
            TurnBlock::Content {
                content: "done".to_string()
            }
        );
    }

    #[test]
    fn build_llm_messages_reconstructs_chronological_tool_runs_and_extra_content() {
        let cwd = Path::new("C:\\work\\proj");
        let extra = json!({ "google": { "thought_signature": "sig_1" } });
        let history = vec![
            msg("user", "Inspect files", Vec::new()),
            msg(
                "assistant",
                "Checking\n\nAll done",
                vec![
                    TurnBlock::Thinking {
                        content: "internal".to_string(),
                    },
                    TurnBlock::Content {
                        content: "Checking".to_string(),
                    },
                    TurnBlock::ToolCall {
                        id: "call_1".to_string(),
                        name: "Read_File".to_string(),
                        summary: "a.rs".to_string(),
                        arguments: "{\"path\":\"a.rs\"}".to_string(),
                        extra_content: Some(extra.clone()),
                        result: Some("contents".to_string()),
                        is_error: false,
                        duration_ms: Some(5),
                        image: None,
                    },
                    TurnBlock::ToolCall {
                        id: "call_2".to_string(),
                        name: "Powershell".to_string(),
                        summary: "echo 1".to_string(),
                        arguments: "{\"command\":\"echo 1\"}".to_string(),
                        extra_content: None,
                        result: None,
                        is_error: true,
                        duration_ms: Some(0),
                        image: None,
                    },
                    TurnBlock::Content {
                        content: "All done".to_string(),
                    },
                ],
            ),
        ];

        let empty_images = HashMap::new();
        let messages = build_llm_messages(history, None, Some(cwd), cwd, &empty_images);
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].text_content(), Some("Inspect files"));

        assert_eq!(messages[2].role, "assistant");
        assert_eq!(messages[2].text_content(), Some("Checking"));
        let tool_calls = messages[2].tool_calls.as_ref().expect("tool_calls");
        assert_eq!(tool_calls.len(), 2);
        assert_eq!(tool_calls[0]["extra_content"], extra);

        assert_eq!(messages[3].role, "tool");
        assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(messages[3].text_content(), Some("contents"));

        assert_eq!(messages[4].role, "tool");
        assert_eq!(messages[4].tool_call_id.as_deref(), Some("call_2"));
        assert_eq!(messages[4].text_content(), Some(STOPPED_TOOL_RESULT));

        assert_eq!(messages[5].role, "assistant");
        assert_eq!(messages[5].text_content(), Some("All done"));
    }

    #[test]
    fn build_llm_messages_encodes_user_images_with_and_without_text() {
        let cwd = Path::new("C:\\work\\proj");
        let mut msg_with_text = msg("user", "Check both screenshots", Vec::new());
        msg_with_text.images = vec![crate::models::MessageImageDto {
            id: "att-1".to_string(),
            filename: "one.png".to_string(),
            mime_type: "image/png".to_string(),
            url: "/api/attachments/att-1".to_string(),
        }];

        let mut msg_images_only = msg("user", "", Vec::new());
        msg_images_only.seq = 2;
        msg_images_only.images = vec![crate::models::MessageImageDto {
            id: "att-2".to_string(),
            filename: "two.jpg".to_string(),
            mime_type: "image/jpeg".to_string(),
            url: "/api/attachments/att-2".to_string(),
        }];

        let mut image_urls = HashMap::new();
        image_urls.insert("att-1".to_string(), "data:image/png;base64,AAA".to_string());
        image_urls.insert("att-2".to_string(), "data:image/jpeg;base64,BBB".to_string());

        let out = build_llm_messages(
            vec![msg_with_text, msg_images_only],
            None,
            Some(cwd),
            cwd,
            &image_urls,
        );
        assert_eq!(out.len(), 3);

        let first = serde_json::to_value(&out[1]).expect("serialize first user msg");
        assert_eq!(
            first["content"],
            json!([
                { "type": "text", "text": "Check both screenshots" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAA" } }
            ])
        );

        let second = serde_json::to_value(&out[2]).expect("serialize image-only user msg");
        assert_eq!(
            second["content"],
            json!([
                { "type": "image_url", "image_url": { "url": "data:image/jpeg;base64,BBB" } }
            ])
        );
    }

    #[test]
    fn build_llm_messages_reattaches_view_image_after_tool_responses() {
        let cwd = Path::new("C:\\work\\proj");
        let history = vec![
            msg("user", "Inspect screenshot and config", Vec::new()),
            msg(
                "assistant",
                "Visible login button.",
                vec![
                    TurnBlock::ToolCall {
                        id: "call_img".to_string(),
                        name: "View_Image".to_string(),
                        summary: "shot.png".to_string(),
                        arguments: "{\"path\":\"shot.png\"}".to_string(),
                        extra_content: None,
                        result: Some("Loaded image: shot.png".to_string()),
                        is_error: false,
                        duration_ms: Some(3),
                        image: Some(Box::new(MessageImageDto {
                            id: "att-tool-1".to_string(),
                            filename: "shot.png".to_string(),
                            mime_type: "image/png".to_string(),
                            url: "/api/attachments/att-tool-1".to_string(),
                        })),
                    },
                    TurnBlock::ToolCall {
                        id: "call_txt".to_string(),
                        name: "Read_File".to_string(),
                        summary: "cfg.json".to_string(),
                        arguments: "{\"path\":\"cfg.json\"}".to_string(),
                        extra_content: None,
                        result: Some("{}".to_string()),
                        is_error: false,
                        duration_ms: Some(1),
                        image: None,
                    },
                    TurnBlock::Content {
                        content: "Visible login button.".to_string(),
                    },
                ],
            ),
        ];

        let mut image_urls = HashMap::new();
        image_urls.insert(
            "att-tool-1".to_string(),
            "data:image/png;base64,TOOLIMG".to_string(),
        );

        let out = build_llm_messages(history, None, Some(cwd), cwd, &image_urls);
        assert_eq!(out.len(), 7);
        assert_eq!(out[2].role, "assistant");
        assert_eq!(out[3].role, "tool");
        assert_eq!(out[3].tool_call_id.as_deref(), Some("call_img"));
        assert_eq!(out[4].role, "tool");
        assert_eq!(out[4].tool_call_id.as_deref(), Some("call_txt"));
        assert_eq!(out[5].role, "user");
        let injected = serde_json::to_value(&out[5]).expect("serialize injected user msg");
        assert_eq!(
            injected["content"],
            json!([
                { "type": "text", "text": "Attached media from View_Media: shot.png" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,TOOLIMG" } }
            ])
        );
        assert_eq!(out[6].role, "assistant");
        assert_eq!(out[6].text_content(), Some("Visible login button."));
    }

    #[test]
    fn format_terminal_wakeup_text_includes_required_fields() {
        let notice = TerminalExitNotice {
            id: "term-1234".to_string(),
            chat_id: "chat-1".to_string(),
            turn_seq: 1,
            command: "cargo test".to_string(),
            cwd: "C:\\work".to_string(),
            exit_code: 0,
            duration_ms: 420,
            output: "test result: ok".to_string(),
        };
        let text = format_terminal_wakeup_text(&notice);
        assert!(text.contains("[Background Terminal Finished]"));
        assert!(text.contains("Terminal ID: term-1234"));
        assert!(text.contains("Command: cargo test"));
        assert!(text.contains("Working Directory: C:\\work"));
        assert!(text.contains("Exit Code: 0 (420ms)"));
        assert!(text.contains("test result: ok"));
    }

    #[test]
    fn build_llm_messages_formats_user_quote_segments() {
        let cwd = Path::new("C:\\work\\proj");
        let mut quoted_user = msg("user", "", Vec::new());
        quoted_user.segments = vec![
            MessageSegment::Text {
                text: "Look at ".to_string(),
            },
            MessageSegment::Quote {
                text: "fn main() {}".to_string(),
            },
        ];

        let out = build_llm_messages(vec![quoted_user], None, Some(cwd), cwd, &HashMap::new());
        assert_eq!(out.len(), 2);
        assert_eq!(
            out[1].text_content(),
            Some("Look at [Quote #1]\n\nReferenced quotes:\n[Quote #1]:\n> fn main() {}")
        );
    }

    #[test]
    fn build_llm_messages_closes_assistant_turn_ending_after_tool_calls_without_content() {
        let cwd = Path::new("C:\\work\\proj");
        let tool_block = || TurnBlock::ToolCall {
            id: "call_1".to_string(),
            name: "Read_File".to_string(),
            summary: "a.rs".to_string(),
            arguments: "{\"path\":\"a.rs\"}".to_string(),
            extra_content: None,
            result: Some("contents".to_string()),
            is_error: false,
            duration_ms: Some(2),
            image: None,
        };

        let mut completed_assistant = msg(
            "assistant",
            "",
            vec![
                tool_block(),
                TurnBlock::Thinking {
                    content: "finished silently".to_string(),
                },
            ],
        );
        completed_assistant.seq = 2;

        let mut next_user = msg("user", "continue", Vec::new());
        next_user.seq = 3;

        let out_completed = build_llm_messages(
            vec![
                msg("user", "start", Vec::new()),
                completed_assistant,
                next_user.clone(),
            ],
            None,
            Some(cwd),
            cwd,
            &HashMap::new(),
        );
        assert_eq!(out_completed.len(), 6);
        assert_eq!(out_completed[2].role, "assistant");
        assert_eq!(out_completed[3].role, "tool");
        assert_eq!(out_completed[4].role, "assistant");
        assert_eq!(
            out_completed[4].text_content(),
            Some(ENDED_AFTER_TOOLS_FALLBACK)
        );
        assert_eq!(out_completed[5].role, "user");
        assert_eq!(out_completed[5].text_content(), Some("continue"));

        let mut stopped_assistant = msg(
            "assistant",
            "",
            vec![
                tool_block(),
                TurnBlock::Thinking {
                    content: "interrupted".to_string(),
                },
            ],
        );
        stopped_assistant.seq = 2;
        stopped_assistant.stopped = true;

        let out_stopped = build_llm_messages(
            vec![msg("user", "start", Vec::new()), stopped_assistant, next_user],
            None,
            Some(cwd),
            cwd,
            &HashMap::new(),
        );
        assert_eq!(out_stopped.len(), 6);
        assert_eq!(out_stopped[4].role, "assistant");
        assert_eq!(out_stopped[4].text_content(), Some(STOPPED_TOOL_RESULT));
        assert_eq!(out_stopped[5].role, "user");
    }

    #[test]
    fn build_llm_messages_places_active_agents_at_tail_keeping_system_and_history_static() {
        let cwd = Path::new("C:\\work\\proj");
        let teammate = ChatSummary {
            id: "sub-1".to_string(),
            title: String::new(),
            project_id: None,
            provider_id: None,
            model: "gemini-4".to_string(),
            reasoning: crate::models::ReasoningLevel::Medium,
            status: "generating".to_string(),
            root_chat_id: Some("root-1".to_string()),
            parent_chat_id: Some("root-1".to_string()),
            agent_name: Some("scout".to_string()),
            agent_role: "Inspect files".to_string(),
            read_only: true,
            can_spawn: false,
            include_rules: false,
            allowed_tools: None,
            spawned_on_root_seq: Some(1),
            is_side_chat: false,
            auto_delete_on_finish: false,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        };
        let teammates = [teammate];
        let agent_ctx = AgentPromptContext {
            self_chat: None,
            parent_handle: None,
            providers: &[],
            teammates: &teammates,
            external_chats: &[],
        };

        let mut second_user = msg("user", "second prompt", Vec::new());
        second_user.seq = 3;
        let mut assistant_reply = msg("assistant", "working on it", Vec::new());
        assistant_reply.seq = 2;

        let out = build_llm_messages_with_context(
            vec![
                msg("user", "first prompt", Vec::new()),
                assistant_reply,
                second_user,
            ],
            None,
            Some(cwd),
            cwd,
            &HashMap::new(),
            &agent_ctx,
        );

        assert_eq!(out.len(), 4);
        assert_eq!(out[0].role, "system");
        assert!(!out[0]
            .text_content()
            .unwrap_or_default()
            .contains("<active_agents>"));

        assert_eq!(out[1].role, "user");
        assert_eq!(out[1].text_content(), Some("first prompt"));
        assert!(!out[1]
            .text_content()
            .unwrap_or_default()
            .contains("<active_agents>"));

        assert_eq!(out[2].role, "assistant");
        assert_eq!(out[2].text_content(), Some("working on it"));

        assert_eq!(out[3].role, "user");
        let tail_text = out[3].text_content().unwrap_or_default();
        assert!(tail_text.starts_with("second prompt"));
        assert!(tail_text.contains("<active_agents>"));
        assert!(tail_text.contains("@scout"));
    }
}
