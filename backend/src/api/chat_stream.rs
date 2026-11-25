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
    attachments::{AttachmentMediaMeta, AttachmentStore, PreparedImage},
    compaction::{self, CompactionRunParams},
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
        has_quote_segments, normalize_message_segments, ChatSummary, CompactChatRequest,
        CompactionDto, GlobalEvent, MessageDto, MessageImageDto, MessageSegment, ProviderRecord,
        SendMessageRequest, SseCompactedPayload, SseContextUsagePayload, StageName, StageTiming,
        TurnBlock, TurnTimings, UpdateChatRequest, AUTO_COMPACT_HARD_LIMIT_TOKENS,
    },
    state::{
        AgentInboxNotice, AgentWaitOutcome, AppState, LiveTurnPatch, ScheduledWakeupNotice,
        TurnPermit, WakeupNotice,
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
const STREAM_CHECKPOINT_INTERVAL: Duration = Duration::from_millis(1000);
const LOOP_GUARD_WARN_THRESHOLD: usize = 5;
const LOOP_GUARD_STOP_THRESHOLD: usize = 8;
const LOOP_GUARD_WINDOW_ITERS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopGuardDecision {
    Allow,
    Warn { count: usize },
    Stop { count: usize },
}

#[derive(Debug, Default)]
struct ToolLoopGuard {
    iter_index: usize,
    consecutive_tool_sig_counts: HashMap<String, usize>,
    last_seen_iter: HashMap<String, usize>,
}

impl ToolLoopGuard {
    fn is_exempt(tool_name: &str, arguments: &str) -> bool {
        match tool_name {
            "Schedule_Wakeup" | "Manage_Tasks" | "List_Agents" | "Read_Agent_Chat" => true,
            "Manage_Terminal" => serde_json::from_str::<serde_json::Value>(arguments)
                .ok()
                .and_then(|v| {
                    v.get("action")
                        .and_then(|a| a.as_str())
                        .map(|a| matches!(a, "read" | "list"))
                })
                .unwrap_or(false),
            _ => false,
        }
    }

    fn canonical_signature(tool_name: &str, arguments: &str) -> String {
        format!("{tool_name}:{}", arguments.trim())
    }

    fn evaluate_batch(&mut self, calls: &[RawToolCall]) -> Vec<LoopGuardDecision> {
        self.iter_index = self.iter_index.saturating_add(1);
        let current_iter = self.iter_index;

        let mut decisions = Vec::with_capacity(calls.len());
        for call in calls {
            if Self::is_exempt(&call.name, &call.arguments) {
                decisions.push(LoopGuardDecision::Allow);
                continue;
            }
            let sig = Self::canonical_signature(&call.name, &call.arguments);
            let count = {
                let entry = self
                    .consecutive_tool_sig_counts
                    .entry(sig.clone())
                    .or_insert(0);
                *entry += 1;
                *entry
            };
            self.last_seen_iter.insert(sig, current_iter);

            let decision = if count >= LOOP_GUARD_STOP_THRESHOLD {
                LoopGuardDecision::Stop { count }
            } else if count >= LOOP_GUARD_WARN_THRESHOLD {
                LoopGuardDecision::Warn { count }
            } else {
                LoopGuardDecision::Allow
            };
            decisions.push(decision);
        }

        // Drop signatures absent from the last 2 iterations so single-call loops and A<->B ping-pong are both caught.
        self.last_seen_iter
            .retain(|_, &mut seen_at| current_iter.saturating_sub(seen_at) < LOOP_GUARD_WINDOW_ITERS);
        self.consecutive_tool_sig_counts
            .retain(|sig, _| self.last_seen_iter.contains_key(sig));

        decisions
    }
}

fn format_loop_guard_warning(tool_name: &str, count: usize) -> String {
    format!(
        "\n\n[LOOP GUARD WARNING] You have called {tool_name} with identical arguments {count} times in a row. Stop repeating it and change approach or report what is blocking you."
    )
}

fn format_loop_guard_stop(tool_name: &str, count: usize) -> String {
    format!(
        "[LOOP GUARD STOPPED] Aborted repeated identical tool call ({tool_name}) after {count} consecutive identical invocations. Stop repeating the same call, change approach, or explain the blocker to the user."
    )
}

async fn is_deleted_chat_failure(state: &AppState, chat_id: &str, error: &str) -> bool {
    if error.to_ascii_lowercase().contains("not found") && error.contains(chat_id) {
        return true;
    }
    matches!(
        db::chats::get_chat(&state.db, chat_id).await,
        Err(AppError::NotFound(_))
    )
}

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

struct IdleStatusGuard {
    state: AppState,
    chat: ChatSummary,
    armed: bool,
}

impl IdleStatusGuard {
    fn new(state: AppState, chat: ChatSummary) -> Self {
        Self {
            state,
            chat,
            armed: true,
        }
    }

    async fn reset_now(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let _ = db::chats::set_chat_status(&self.state.db, &self.chat.id, "idle").await;
        if !self.chat.is_root_chat() {
            let mut idle_sub = db::chats::get_chat(&self.state.db, &self.chat.id)
                .await
                .unwrap_or_else(|_| self.chat.clone());
            idle_sub.status = "idle".to_string();
            self.state
                .broadcast_event(GlobalEvent::SubagentUpdated(idle_sub));
        }
    }
}

impl Drop for IdleStatusGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let state = self.state.clone();
        let chat = self.chat.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = db::chats::set_chat_status(&state.db, &chat.id, "idle").await;
                if !chat.is_root_chat() {
                    let mut idle_sub = db::chats::get_chat(&state.db, &chat.id)
                        .await
                        .unwrap_or(chat);
                    idle_sub.status = "idle".to_string();
                    state.broadcast_event(GlobalEvent::SubagentUpdated(idle_sub));
                }
            });
        }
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
    state.clear_chat_manually_stopped(&chat_id);
    state.clear_task_waiting(&chat_id);
    state.cancel_task_retry(&chat_id);
    state.cancel_filter_recovery(&chat_id);
    state.clear_task_progress_in_turn(&chat_id);
    state.clear_chat_turn_failure(&chat_id);
    state.reset_task_wakeup_streak(&chat_id);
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
            access_mode: None,
            pinned: None,
            rule_profile: None,
            rule_overrides: None,
        };
        chat = db::chats::update_chat(&state.db, &chat_id, &update).await?;
    }

    let (provider, model) = resolve_provider_and_model(&state.db, &chat).await?;

    let title_image_urls: Vec<String> = if title_prompt.is_empty() && !prepared_images.is_empty() {
        prepared_images
            .iter()
            .filter(|img| img.mime_type.starts_with("image/"))
            .take(2)
            .map(|img| {
                let b64 = base64::engine::general_purpose::STANDARD.encode(&img.bytes);
                format!("data:{};base64,{b64}", img.mime_type)
            })
            .collect()
    } else {
        Vec::new()
    };
    let effective_title_prompt =
        if title_prompt.is_empty() && title_image_urls.is_empty() && !prepared_images.is_empty() {
            let names: Vec<&str> = prepared_images
                .iter()
                .take(3)
                .map(|img| img.filename.as_str())
                .collect();
            format!("Attached media: {}", names.join(", "))
        } else {
            title_prompt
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
    if chat.is_root_chat() || chat.is_side_chat {
        crate::api::tasks::mark_tasks_turn_started(&state, &chat_id, None).await;
    }

    let mut flushed_wakeups: Vec<MessageDto> = Vec::new();
    let queued_before_user = state.take_pending_wakeups(&chat_id);
    if !queued_before_user.is_empty() {
        let agent_notices: Vec<AgentInboxNotice> = queued_before_user
            .iter()
            .filter_map(|item| match item {
                WakeupNotice::Agent(a) => Some(a.clone()),
                WakeupNotice::Terminal(_)
                | WakeupNotice::Timer(_)
                | WakeupNotice::TaskVerification(_)
                | WakeupNotice::FilterRecovery(_) => None,
            })
            .collect();
        state.attach_agent_notices_to_turn(&chat_id, &agent_notices);

        let mut refreshed = HashSet::new();
        let mut refreshed_tools = HashSet::new();
        for item in &queued_before_user {
            if let WakeupNotice::Terminal(notice) = item {
                if refreshed.insert(notice.turn_seq) {
                    state
                        .snapshots
                        .finalize_or_refresh_turn_snapshot(&chat_id, notice.turn_seq)
                        .await;
                }
                if let Some(tid) = notice.tool_call_id.as_deref() {
                    if refreshed_tools.insert(tid.to_string()) {
                        state.snapshots.finalize_tool_snapshot(&chat_id, tid).await;
                    }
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
                WakeupNotice::Timer(notice) => (
                    format_timer_wakeup_text(&notice),
                    notice.timer_id,
                    None,
                ),
                WakeupNotice::TaskVerification(_) | WakeupNotice::FilterRecovery(_) => continue,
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
        effective_title_prompt,
        title_image_urls,
        sink,
    ));

    Ok(Sse::new(ReceiverStream::new(sse_rx)).keep_alive(KeepAlive::default()))
}

/// Manually compacts a chat's active context into a Self-Handoff checkpoint and streams SSE progress.
pub async fn compact_chat(
    State(state): State<AppState>,
    AxumPath(chat_id): AxumPath<String>,
    req: Option<Json<CompactChatRequest>>,
) -> Result<impl IntoResponse, AppError> {
    let focus = req.map(|Json(r)| r.focus).unwrap_or_default();
    let chat = db::chats::get_chat(&state.db, &chat_id).await?;
    let (provider, model) = resolve_provider_and_model(&state.db, &chat).await?;

    let permit = state.try_begin_turn(&chat_id)?;
    let own_history = db::chats::list_messages(&state.db, &chat_id).await?;
    let latest_compaction = db::chats::get_latest_compaction(&state.db, &chat_id).await?;
    let history =
        build_effective_chat_history(&state, &chat, own_history.clone(), latest_compaction.is_some())
            .await;

    if history.is_empty() && latest_compaction.is_none() {
        return Err(AppError::BadRequest(
            "Cannot compact an empty chat".to_string(),
        ));
    }

    let last_seq = own_history.last().map_or(0, |m| m.seq);
    db::chats::set_chat_status(&state.db, &chat_id, "generating").await?;
    if !chat.is_root_chat() {
        let mut live_sub = chat.clone();
        live_sub.status = "generating".to_string();
        state.broadcast_event(GlobalEvent::SubagentUpdated(live_sub));
    }

    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    let run_id = Uuid::new_v4().to_string();
    state.begin_live_turn(&chat_id, &run_id, (last_seq > 0).then_some(last_seq));
    let sink = SseSink {
        state: state.clone(),
        chat_id: chat_id.clone(),
        run_id,
        is_wakeup: false,
        direct_tx: Some(sse_tx),
    };

    tokio::spawn(run_manual_compaction_stream(
        state,
        permit,
        chat,
        provider,
        model,
        focus,
        last_seq,
        history,
        latest_compaction,
        sink,
    ));

    Ok(Sse::new(ReceiverStream::new(sse_rx)).keep_alive(KeepAlive::default()))
}

#[allow(clippy::too_many_arguments)]
async fn run_manual_compaction_stream(
    state: AppState,
    permit: TurnPermit,
    chat: ChatSummary,
    provider: ProviderRecord,
    model: String,
    focus: String,
    last_seq: i64,
    history: Vec<MessageDto>,
    latest_compaction: Option<CompactionDto>,
    sink: SseSink,
) {
    let chat_id = chat.id.clone();
    let _live_guard = LiveTurnGuard {
        state: state.clone(),
        chat_id: chat_id.clone(),
        run_id: sink.run_id.clone(),
    };
    let mut idle_guard = IdleStatusGuard::new(state.clone(), chat.clone());

    let mut tracker = StageTracker::new(StageName::Compacting);
    send_stage_event(&sink, &tracker).await;

    let (project_path, active_cwd) =
        resolve_chat_workspace(&state.db, chat.project_id.as_deref()).await;
    let root_id = root_id_of(&chat);
    let (image_data_urls, attachment_paths) = load_chat_media_maps(
        &state,
        &chat,
        root_id,
        &history,
        latest_compaction.as_ref(),
        false,
    )
    .await
    .unwrap_or_default();

    let (configured_providers, swarm_roster, external_chats, parent_handle_owned) =
        load_swarm_prompt_inputs(&state, &chat, root_id).await;
    let agent_prompt_ctx = AgentPromptContext {
        self_chat: Some(&chat),
        parent_handle: parent_handle_owned.as_deref(),
        providers: &configured_providers,
        teammates: &swarm_roster,
        external_chats: &external_chats,
    };

    let tools_schema =
        tools::openai_tool_definitions_for_chat_with_mcp(Some(&chat), Some(&state.mcp));
    let chat_tasks_tail = if chat.is_root_chat() || chat.is_side_chat {
        crate::api::tasks::format_chat_tasks_prompt_tail(&state.db, &chat_id).await
    } else {
        None
    };
    let (active_messages, _) = build_llm_messages_with_tasks(
        history,
        latest_compaction.as_ref(),
        Some(state.config_dir.as_path()),
        project_path.as_deref(),
        &active_cwd,
        &image_data_urls,
        &attachment_paths,
        &agent_prompt_ctx,
        chat_tasks_tail.as_deref(),
        Some(tools_schema.as_slice()),
        false,
        false,
    );

    if !active_messages.iter().any(|m| m.role != "system") {
        let timings = tracker.finish();
        idle_guard.reset_now().await;
        sink.finish_and_emit(
            "error",
            &json!({ "message": "Cannot compact an empty chat", "timings": timings }),
        )
        .await;
        drop(permit);
        return;
    }

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut permit_cancel_rx = permit.subscribe_llm_cancel();
    let direct_tx_for_close = sink.direct_tx.clone();
    let cancel_forward_handle = tokio::spawn(async move {
        if *permit_cancel_rx.borrow() {
            let _ = cancel_tx.send(true);
            return;
        }
        tokio::select! {
            _ = permit_cancel_rx.changed() => {
                let _ = cancel_tx.send(true);
            }
            _ = async {
                match direct_tx_for_close {
                    Some(tx) => tx.closed().await,
                    None => std::future::pending().await,
                }
            } => {
                let _ = cancel_tx.send(true);
            }
        }
    });

    let comp_result = compaction::generate_compaction_handoff(
        CompactionRunParams {
            http: state.http.clone(),
            base_url: provider.base_url,
            api_key: provider.api_key,
            model,
            reasoning: chat.reasoning,
            session_id: Some(chat_id.clone()),
            active_messages,
            tools_for_token_estimate: Some(tools_schema),
            focus: focus.clone(),
        },
        cancel_rx,
        |_| {},
    )
    .await;
    cancel_forward_handle.abort();

    let comp_out = match comp_result {
        Ok(out) => out,
        Err(err_msg) => {
            let timings = tracker.finish();
            idle_guard.reset_now().await;
            sink.finish_and_emit("error", &json!({ "message": err_msg, "timings": timings }))
                .await;
            drop(permit);
            return;
        }
    };

    if comp_out.stopped {
        let timings = tracker.finish();
        idle_guard.reset_now().await;
        sink.finish_and_emit(
            "done",
            &json!({
                "message": null,
                "timings": timings,
                "stopped": true,
                "title_pending": false,
            }),
        )
        .await;
        drop(permit);
        return;
    }

    let compaction_dto = match db::chats::insert_compaction(
        &state.db,
        &chat_id,
        last_seq,
        None,
        &focus,
        &comp_out.summary,
        comp_out.tokens_before,
        comp_out.tokens_after,
    )
    .await
    {
        Ok(dto) => dto,
        Err(err) => {
            let timings = tracker.finish();
            let err_str = err.to_string();
            idle_guard.reset_now().await;
            sink.finish_and_emit("error", &json!({ "message": err_str, "timings": timings }))
                .await;
            drop(permit);
            return;
        }
    };

    let timings = tracker.finish();
    let final_stage = StageEventPayload {
        stage: StageName::Compacting,
        completed: &timings.stages,
        elapsed_total_ms: timings.total_ms,
    };
    sink.emit_event(
        "stage",
        &final_stage,
        LiveTurnPatch::Stage {
            stage: StageName::Compacting,
            completed: &timings.stages,
        },
    )
    .await;

    let context_window = chat.context_window();
    sink.emit_event(
        "compacted",
        &SseCompactedPayload {
            compaction: compaction_dto,
            context_tokens: comp_out.tokens_after,
            context_window,
        },
        LiveTurnPatch::ContextTokens(comp_out.tokens_after),
    )
    .await;
    sink.emit_event(
        "context_usage",
        &SseContextUsagePayload {
            context_tokens: comp_out.tokens_after,
            context_window,
        },
        LiveTurnPatch::ContextTokens(comp_out.tokens_after),
    )
    .await;

    idle_guard.reset_now().await;
    sink.finish_and_emit(
        "done",
        &json!({
            "message": null,
            "timings": timings,
            "stopped": false,
            "title_pending": false,
        }),
    )
    .await;
    drop(permit);

    if !state.is_generating(&chat_id) {
        let remaining_wakeups = state.take_pending_wakeups(&chat_id);
        if !remaining_wakeups.is_empty() {
            tokio::spawn(handle_wakeup_batch(state, chat_id, remaining_wakeups));
        }
    }
}

/// Runs an autonomous turn when a background terminal finishes with `wake_on_exit = true`.
pub async fn handle_terminal_wakeup(state: AppState, notice: TerminalExitNotice) {
    let chat_id = notice.chat_id.clone();
    state.clear_task_waiting(&chat_id);
    handle_wakeup_batch(state, chat_id, vec![WakeupNotice::Terminal(notice)]).await;
}

/// Runs an autonomous turn when a scheduled background timer (`Schedule_Wakeup`) fires.
pub fn handle_timer_wakeup(state: AppState, notice: ScheduledWakeupNotice) {
    let chat_id = notice.chat_id.clone();
    state.clear_task_waiting(&chat_id);
    tokio::spawn(handle_wakeup_batch(
        state,
        chat_id,
        vec![WakeupNotice::Timer(notice)],
    ));
}

/// Delivers an incoming inter-agent message (`Spawn_Subagent` task or `Send_Agent_Message`), waking the recipient if idle.
pub fn deliver_agent_wakeup(state: AppState, notice: AgentInboxNotice) {
    let chat_id = notice.recipient_chat_id.clone();
    state.clear_task_waiting(&chat_id);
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
        if notices.iter().any(|item| {
            !matches!(
                item,
                WakeupNotice::TaskVerification(_) | WakeupNotice::FilterRecovery(_)
            )
        }) {
            state.clear_task_waiting(&chat_id);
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

        if notices.iter().any(|item| {
            !matches!(
                item,
                WakeupNotice::TaskVerification(_) | WakeupNotice::FilterRecovery(_)
            )
        }) {
            state.clear_task_waiting(&chat_id);
            state.cancel_task_retry(&chat_id);
            state.cancel_filter_recovery(&chat_id);
        }

        if state.is_chat_manually_stopped(&chat_id) {
            notices.retain(|item| {
                !matches!(
                    item,
                    WakeupNotice::TaskVerification(_) | WakeupNotice::FilterRecovery(_)
                )
            });
        } else if state.task_waiting_reason(&chat_id).is_some() {
            notices.retain(|item| !matches!(item, WakeupNotice::TaskVerification(_)));
        }
        if notices
            .iter()
            .any(|item| matches!(item, WakeupNotice::TaskVerification(_)))
        {
            let all_tasks = db::tasks::list_chat_tasks(&state.db, &chat_id)
                .await
                .unwrap_or_default();
            let task_state = db::tasks::get_chat_task_state(&state.db, &chat_id)
                .await
                .ok()
                .flatten();
            let fresh_incomplete: Vec<(String, String, bool, Option<String>)> = all_tasks
                .iter()
                .filter(|t| !t.completed)
                .map(|t| {
                    let short = if t.id.len() >= 8 {
                        t.id[..8].to_string()
                    } else {
                        t.id.clone()
                    };
                    (short, t.content.clone(), t.reopened, t.reopen_note.clone())
                })
                .collect();
            let already_verified = fresh_incomplete.is_empty()
                && task_state
                    .as_ref()
                    .is_some_and(|s| s.verify_status == db::tasks::VERIFY_PASSED);

            if all_tasks.is_empty() || already_verified {
                notices.retain(|item| !matches!(item, WakeupNotice::TaskVerification(_)));
            } else {
                let current_pass = task_state
                    .as_ref()
                    .map(|s| s.verify_pass_count.max(1))
                    .unwrap_or(1);
                let mut seen_task_notice = false;
                notices.retain_mut(|item| match item {
                    WakeupNotice::TaskVerification(n) => {
                        if seen_task_notice {
                            false
                        } else {
                            seen_task_notice = true;
                            n.tasks = fresh_incomplete.clone();
                            match n.kind {
                                crate::state::TaskWakeupKind::Continue
                                    if fresh_incomplete.is_empty() =>
                                {
                                    n.kind = crate::state::TaskWakeupKind::FinalVerification;
                                    n.pass_number = current_pass;
                                }
                                crate::state::TaskWakeupKind::FinalVerification
                                    if !fresh_incomplete.is_empty() =>
                                {
                                    n.kind = crate::state::TaskWakeupKind::Continue;
                                }
                                crate::state::TaskWakeupKind::FinalVerification => {
                                    n.pass_number = n.pass_number.max(current_pass);
                                }
                                _ => {}
                            }
                            true
                        }
                    }
                    _ => true,
                });
            }
        }
        if notices.is_empty() {
            drop(permit);
            return;
        }
        let batch_task_wakeup_kind = notices.iter().find_map(|item| match item {
            WakeupNotice::TaskVerification(n) => Some(n.kind),
            _ => None,
        });

        state.reset_turn_comm(&chat_id);
        let initial_agent_notices: Vec<AgentInboxNotice> = notices
            .iter()
            .filter_map(|item| match item {
                WakeupNotice::Agent(a) => Some(a.clone()),
                WakeupNotice::Terminal(_)
                | WakeupNotice::Timer(_)
                | WakeupNotice::TaskVerification(_)
                | WakeupNotice::FilterRecovery(_) => None,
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
                let err_msg = err.to_string();
                resolve_turn_comm_on_abort(&state, &chat, &err_msg);
                let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
                state.broadcast_event(GlobalEvent::WakeupTurnEvent {
                    chat_id: chat_id.clone(),
                    run_id: Uuid::new_v4().to_string(),
                    seq: 1,
                    event: "error".to_string(),
                    data: json!({ "message": err_msg }),
                });
                let mut idle_chat = db::chats::get_chat(&state.db, &chat_id)
                    .await
                    .unwrap_or_else(|_| chat.clone());
                idle_chat.status = "idle".to_string();
                if chat.is_root_chat() {
                    state.broadcast_event(GlobalEvent::ChatUpdated(idle_chat));
                } else {
                    state.broadcast_event(GlobalEvent::SubagentUpdated(idle_chat));
                }
                tracing::warn!(chat_id = %chat_id, error = %err, "Skipping wakeup: provider/model missing");
                return;
            }
        };

        if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "generating").await {
            let err_msg = err.to_string();
            resolve_turn_comm_on_abort(&state, &chat, &err_msg);
            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
            state.broadcast_event(GlobalEvent::WakeupTurnEvent {
                chat_id: chat_id.clone(),
                run_id: Uuid::new_v4().to_string(),
                seq: 1,
                event: "error".to_string(),
                data: json!({ "message": err_msg }),
            });
            let mut idle_chat = db::chats::get_chat(&state.db, &chat_id)
                .await
                .unwrap_or_else(|_| chat.clone());
            idle_chat.status = "idle".to_string();
            if chat.is_root_chat() {
                state.broadcast_event(GlobalEvent::ChatUpdated(idle_chat));
            } else {
                state.broadcast_event(GlobalEvent::SubagentUpdated(idle_chat));
            }
            tracing::warn!(chat_id = %chat_id, error = %err, "Failed to mark chat generating for wakeup");
            return;
        }
        let mut live_chat = chat.clone();
        live_chat.status = "generating".to_string();
        if chat.is_root_chat() {
            state.broadcast_event(GlobalEvent::ChatUpdated(live_chat));
        } else {
            state.broadcast_event(GlobalEvent::SubagentUpdated(live_chat));
        }
        if chat.is_root_chat() || chat.is_side_chat {
            crate::api::tasks::mark_tasks_turn_started(&state, &chat_id, batch_task_wakeup_kind)
                .await;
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
        let mut refreshed_tools = HashSet::new();
        for item in &notices {
            if let WakeupNotice::Terminal(notice) = item {
                if refreshed_seqs.insert(notice.turn_seq) {
                    state
                        .snapshots
                        .finalize_or_refresh_turn_snapshot(&chat_id, notice.turn_seq)
                        .await;
                }
                if let Some(tid) = notice.tool_call_id.as_deref() {
                    if refreshed_tools.insert(tid.to_string()) {
                        state.snapshots.finalize_tool_snapshot(&chat_id, tid).await;
                    }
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
                WakeupNotice::Timer(notice) => (
                    format_timer_wakeup_text(&notice),
                    notice.timer_id,
                    None,
                ),
                WakeupNotice::TaskVerification(notice) => (
                    format_task_verification_wakeup_text(&notice),
                    task_wakeup_source(&notice),
                    None,
                ),
                WakeupNotice::FilterRecovery(notice) => (
                    format_filter_recovery_wakeup_text(&notice),
                    filter_recovery_wakeup_source(&notice),
                    None,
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
                    let mut idle_chat = chat.clone();
                    idle_chat.status = "idle".to_string();
                    if chat.is_root_chat() {
                        state.broadcast_event(GlobalEvent::ChatUpdated(idle_chat));
                    } else {
                        state.broadcast_event(GlobalEvent::SubagentUpdated(idle_chat));
                    }
                    resolve_turn_comm_on_abort(&state, &chat, &err.to_string());
                    tracing::error!(chat_id = %chat_id, error = %err, "Failed to persist wakeup message");
                    sink.finish_and_emit("error", &json!({ "message": err.to_string() }))
                        .await;
                    drop(permit);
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
        if notice.sender_name.starts_with("chat ") {
            format!(
                "[Chat {} Finished Turn]\nSender ID: {}\nReport:\n{}",
                notice.sender_name, notice.sender_chat_id, notice.content
            )
        } else {
            format!(
                "[Subagent @{} Finished Task]\nSender ID: {}\nReport:\n{}",
                notice.sender_name, notice.sender_chat_id, notice.content
            )
        }
    } else {
        format!(
            "[Agent Message from @{}]\nSender ID: {}\nMessage:\n{}",
            notice.sender_name, notice.sender_chat_id, notice.content
        )
    }
}

fn format_timer_wakeup_text(notice: &ScheduledWakeupNotice) -> String {
    format!(
        "[Scheduled Wakeup]\nTimer ID: {}\nDelay: {}s\nReason: {}",
        notice.timer_id, notice.delay_secs, notice.reason
    )
}

fn task_wakeup_source(notice: &crate::state::TaskVerificationNotice) -> String {
    match notice.kind {
        crate::state::TaskWakeupKind::Continue => {
            format!("tasks:continue:{}", notice.notice_id)
        }
        crate::state::TaskWakeupKind::FinalVerification => {
            format!(
                "tasks:verify:{}:{}",
                notice.pass_number.max(1),
                notice.notice_id
            )
        }
        crate::state::TaskWakeupKind::Recovery => {
            format!(
                "tasks:retry:{}:{}",
                notice.retry_attempt.max(1),
                notice.notice_id
            )
        }
    }
}

fn filter_recovery_wakeup_source(notice: &crate::state::FilterRecoveryNotice) -> String {
    format!("filter:retry:{}:{}", notice.attempt.max(1), notice.notice_id)
}

fn format_filter_recovery_wakeup_text(notice: &crate::state::FilterRecoveryNotice) -> String {
    let err_summary = crate::api::tasks::short_error_summary(&notice.error);
    format!(
        "[Content Filter Recovery]\nAttempt #{}/{} — The previous response was mistakenly blocked by an upstream content filter ({err_summary}).\n\nContinue your response from where you left off. Use tool calls if needed or slightly rephrase your wording so the upstream filter does not trigger again.",
        notice.attempt.max(1),
        notice.max_attempts.max(1),
    )
}

fn detect_task_wakeup_kind(
    is_wakeup: bool,
    user_prompt: &str,
) -> Option<crate::state::TaskWakeupKind> {
    if !is_wakeup {
        return None;
    }
    if user_prompt.starts_with("[Final Verification]\n") {
        Some(crate::state::TaskWakeupKind::FinalVerification)
    } else if user_prompt.starts_with("[Task Recovery]\n") {
        Some(crate::state::TaskWakeupKind::Recovery)
    } else if user_prompt.starts_with("[Task Verification]\n") {
        Some(crate::state::TaskWakeupKind::Continue)
    } else {
        None
    }
}

fn format_task_bullets(tasks: &[(String, String, bool, Option<String>)]) -> String {
    let mut list = String::new();
    for (short_id, content, reopened, reopen_note) in tasks {
        if *reopened {
            match reopen_note.as_deref() {
                Some(note) => {
                    list.push_str(&format!("- [{short_id}] {content} [REOPENED: {note}]\n"))
                }
                None => list.push_str(&format!("- [{short_id}] {content} [REOPENED]\n")),
            }
        } else {
            list.push_str(&format!("- [{short_id}] {content}\n"));
        }
    }
    list.trim_end().to_string()
}

fn format_task_verification_wakeup_text(
    notice: &crate::state::TaskVerificationNotice,
) -> String {
    match notice.kind {
        crate::state::TaskWakeupKind::FinalVerification => {
            let pass = notice.pass_number.max(1);
            format!(
                "[Final Verification]\nPass #{pass} — All checklist tasks are marked completed.\n\nHonestly inspect changed files, run build and tests, and check edge cases before finishing:\n- If everything truly passes, call `Manage_Tasks` with `action: \"verify_pass\"` and a concise `note` summarizing what was verified.\n- If you find any bug, missing requirement, or failing check, call `Manage_Tasks` with `action: \"reopen\"`, `task_id` (only the specific broken task — do not reset unrelated tasks), and `note` explaining the issue, then fix it."
            )
        }
        crate::state::TaskWakeupKind::Recovery => {
            let attempt = notice.retry_attempt.max(1);
            let err_summary = notice
                .retry_error
                .as_deref()
                .unwrap_or("transient upstream/network interruption");
            let filter_hint = if crate::api::tasks::is_upstream_filter_error(err_summary) {
                "\nNote: The upstream content filter mistakenly blocked the last response. Continue via tool calls or slightly rephrase your response to avoid re-triggering the filter."
            } else {
                ""
            };
            if notice.tasks.is_empty() {
                format!(
                    "[Task Recovery]\nAttempt #{attempt} — The previous turn was interrupted by a transient error ({err_summary}).{filter_hint}\n\nAll tasks are checked off and awaiting Final Verification. Inspect current workspace/tool state, verify build and tests, then call `Manage_Tasks` with `action: \"verify_pass\"` (or `action: \"reopen\"` on any specific broken item)."
                )
            } else {
                let list = format_task_bullets(&notice.tasks);
                format!(
                    "[Task Recovery]\nAttempt #{attempt} — The previous turn was interrupted by a transient error ({err_summary}).{filter_hint}\n\nInspect current workspace state and continue working through the remaining tasks:\n{list}\n\nKeep `Manage_Tasks` updated as you complete items."
                )
            }
        }
        crate::state::TaskWakeupKind::Continue => {
            if notice.tasks.len() == 1 {
                let (short_id, content, reopened, reopen_note) = &notice.tasks[0];
                let reopened_suffix = if *reopened {
                    match reopen_note.as_deref() {
                        Some(note) => format!(" [REOPENED: {note}]"),
                        None => " [REOPENED]".to_string(),
                    }
                } else {
                    String::new()
                };
                format!(
                    "[Task Verification]\nMake sure you have truly finished the work and completed this task:\n- [{short_id}] {content}{reopened_suffix}\n\nDouble-check everything thoroughly (code, edge cases, builds, and tests) to be 100% confident it is complete. Fix anything unfinished or broken, then mark the task completed with `Manage_Tasks` (`action: \"complete\"`, `task_id: \"{short_id}\"`)."
                )
            } else {
                let list = format_task_bullets(&notice.tasks);
                format!(
                    "[Task Verification]\nMake sure you have truly finished the work and completed all remaining tasks:\n{list}\n\nDouble-check everything thoroughly (code, edge cases, builds, and tests) to be 100% confident every item is complete. Fix anything unfinished or broken, then mark completed tasks with `Manage_Tasks` (`action: \"complete\"` or `action: \"complete_all\"`)."
                )
            }
        }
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
        None,
        config_dir,
        project_path,
        active_cwd,
        image_data_urls,
        &HashMap::new(),
        &AgentPromptContext::default(),
        None,
        false,
        false,
    )
    .0
}

fn filter_history_after_compaction(
    history: Vec<MessageDto>,
    comp: &CompactionDto,
) -> Vec<MessageDto> {
    let mut filtered = Vec::with_capacity(history.len());
    for msg in history {
        if msg.seq == 0
            || (!comp.chat_id.is_empty()
                && !msg.chat_id.is_empty()
                && msg.chat_id != comp.chat_id)
        {
            continue;
        }
        if msg.seq < comp.after_seq {
            continue;
        }
        if msg.seq == comp.after_seq {
            if let Some(block_idx) = comp.after_block_idx {
                if let Some(sliced) = compaction::slice_message_blocks_from(msg, block_idx) {
                    filtered.push(sliced);
                }
            }
            continue;
        }
        filtered.push(msg);
    }
    filtered
}

const ATTACHMENT_URL_PREFIX: &str = "/api/attachments/";
const MAX_INLINE_ALT_BYTES: usize = 512;
const MAX_INLINE_DATA_URL_BYTES: usize = 70 * 1024 * 1024;

fn is_image_generation_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("image")
}

fn expand_attachment_urls_to_data_urls(
    text: &str,
    image_data_urls: &HashMap<String, String>,
) -> String {
    if image_data_urls.is_empty() || !text.contains(ATTACHMENT_URL_PREFIX) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(ATTACHMENT_URL_PREFIX) {
        out.push_str(&rest[..pos]);
        let after_prefix = &rest[pos + ATTACHMENT_URL_PREFIX.len()..];
        let id_len = after_prefix
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        let id = &after_prefix[..id_len];
        if !id.is_empty() {
            if let Some(data_url) = image_data_urls.get(id) {
                out.push_str(data_url);
                rest = &after_prefix[id_len..];
                continue;
            }
        }
        out.push_str(ATTACHMENT_URL_PREFIX);
        rest = after_prefix;
    }
    out.push_str(rest);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SanitizedSegment {
    Text(String),
    DataImage { alt: String, data_url: String },
}

#[derive(Default)]
struct InlineImageSanitizer {
    buf: String,
}

impl InlineImageSanitizer {
    fn push(&mut self, delta: &str) -> Vec<SanitizedSegment> {
        self.buf.push_str(delta);
        let mut segments: Vec<SanitizedSegment> = Vec::new();
        let mut text_acc = String::new();

        loop {
            if self.buf.is_empty() {
                break;
            }
            let Some(bang_idx) = self.buf.find('!') else {
                text_acc.push_str(&self.buf);
                self.buf.clear();
                break;
            };
            if bang_idx > 0 {
                text_acc.push_str(&self.buf[..bang_idx]);
                self.buf.drain(..bang_idx);
            }

            if self.buf.len() == 1 {
                break;
            }
            if self.buf.as_bytes()[1] != b'[' {
                text_acc.push('!');
                self.buf.drain(..1);
                continue;
            }

            let after_open = &self.buf[2..];
            if let Some(inner_bang) = after_open.find("![") {
                if !after_open[..inner_bang].contains(']') {
                    let cut = 2 + inner_bang;
                    text_acc.push_str(&self.buf[..cut]);
                    self.buf.drain(..cut);
                    continue;
                }
            }

            let Some(close_bracket_rel) = after_open.find(']') else {
                if after_open.contains('\n') || after_open.len() > MAX_INLINE_ALT_BYTES {
                    text_acc.push_str("![");
                    self.buf.drain(..2);
                    continue;
                }
                break;
            };
            let close_bracket_idx = 2 + close_bracket_rel;
            let after_bracket = close_bracket_idx + 1;
            if after_bracket == self.buf.len() {
                break;
            }
            if self.buf.as_bytes()[after_bracket] != b'(' {
                text_acc.push_str(&self.buf[..after_bracket]);
                self.buf.drain(..after_bracket);
                continue;
            }

            let url_start = after_bracket + 1;
            let after_paren = &self.buf[url_start..];
            let data_prefix = "data:image/";
            let cmp_len = after_paren.len().min(data_prefix.len());
            if !after_paren[..cmp_len].eq_ignore_ascii_case(&data_prefix[..cmp_len]) {
                text_acc.push_str(&self.buf[..url_start]);
                self.buf.drain(..url_start);
                continue;
            }
            if after_paren.len() < data_prefix.len() {
                break;
            }

            let Some(close_paren_rel) = after_paren.find(')') else {
                if after_paren.contains("\n\n") || after_paren.len() > MAX_INLINE_DATA_URL_BYTES {
                    text_acc.push_str(&self.buf[..url_start]);
                    self.buf.drain(..url_start);
                    continue;
                }
                break;
            };

            if !text_acc.is_empty() {
                segments.push(SanitizedSegment::Text(std::mem::take(&mut text_acc)));
            }
            let alt = self.buf[2..close_bracket_idx].to_string();
            let data_url = after_paren[..close_paren_rel].to_string();
            let close_paren_idx = url_start + close_paren_rel;
            self.buf.drain(..=close_paren_idx);
            segments.push(SanitizedSegment::DataImage { alt, data_url });
        }

        if !text_acc.is_empty() {
            segments.push(SanitizedSegment::Text(text_acc));
        }
        segments
    }

    fn flush(&mut self) -> String {
        std::mem::take(&mut self.buf)
    }

    fn clear(&mut self) {
        self.buf.clear();
    }
}

fn extract_attachment_ids_from_markdown(text: &str, out: &mut Vec<String>) {
    let mut rest = text;
    while let Some(pos) = rest.find(ATTACHMENT_URL_PREFIX) {
        let after = &rest[pos + ATTACHMENT_URL_PREFIX.len()..];
        let id_len = after
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        if id_len > 0 {
            out.push(after[..id_len].to_string());
            rest = &after[id_len..];
        } else {
            rest = after;
        }
    }
}

fn format_lazy_omitted_media_note(
    attachment_id: &str,
    path: &str,
    attachment_meta: &HashMap<String, AttachmentMediaMeta>,
) -> String {
    let is_oversized = attachment_meta
        .get(attachment_id)
        .is_some_and(|meta| meta.estimated_data_url_bytes > client::MAX_ACTIVE_MEDIA_BYTES);
    if is_oversized {
        client::format_oversized_media_placeholder(Some(path))
    } else {
        client::format_omitted_media_placeholder(Some(path))
    }
}

fn collect_recent_active_attachment_ids(
    history: &[MessageDto],
    latest_compaction: Option<&CompactionDto>,
    expand_generated_images: bool,
    attachment_meta: &HashMap<String, AttachmentMediaMeta>,
    max_keep: usize,
    max_total_bytes: usize,
) -> HashSet<String> {
    let filtered = match latest_compaction {
        Some(comp) => filter_history_after_compaction(history.to_vec(), comp),
        None => history.to_vec(),
    };

    let mut inline_ids: Vec<String> = Vec::new();

    for msg in &filtered {
        match msg.role.as_str() {
            "user" => {
                for img in &msg.images {
                    inline_ids.push(img.id.clone());
                }
            }
            "assistant" => {
                let has_structured_blocks = msg.blocks.iter().any(|block| {
                    matches!(block, TurnBlock::ToolCall { .. } | TurnBlock::Wakeup { .. })
                });
                if !has_structured_blocks {
                    if expand_generated_images {
                        extract_attachment_ids_from_markdown(&msg.content, &mut inline_ids);
                    }
                    continue;
                }
                for block in &msg.blocks {
                    match block {
                        TurnBlock::ToolCall { image, images, .. } => {
                            if !images.is_empty() {
                                for img in images {
                                    inline_ids.push(img.id.clone());
                                }
                            } else if let Some(img) = image {
                                inline_ids.push(img.id.clone());
                            }
                        }
                        TurnBlock::Content { content } if expand_generated_images => {
                            extract_attachment_ids_from_markdown(content, &mut inline_ids);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let sizes: Vec<usize> = inline_ids
        .iter()
        .map(|id| {
            attachment_meta
                .get(id)
                .map_or(0, |meta| meta.estimated_data_url_bytes)
        })
        .collect();
    let keep_mask = client::select_recent_media_to_keep(&sizes, max_keep, max_total_bytes);

    let mut active = HashSet::new();
    for (id, keep) in inline_ids.into_iter().zip(keep_mask) {
        if keep {
            active.insert(id);
        }
    }
    active
}

async fn load_chat_media_maps(
    state: &AppState,
    chat: &ChatSummary,
    root_id: &str,
    history: &[MessageDto],
    latest_compaction: Option<&CompactionDto>,
    expand_generated_images: bool,
) -> Result<(HashMap<String, String>, HashMap<String, AttachmentMediaMeta>), AppError> {
    let mut attachment_meta = state
        .attachments
        .load_chat_attachment_meta(&chat.id)
        .await?;

    if chat.is_side_chat {
        if let Ok(root_meta) = state.attachments.load_chat_attachment_meta(root_id).await {
            for (k, v) in root_meta {
                attachment_meta.entry(k).or_insert(v);
            }
        }
    }

    let active_ids = collect_recent_active_attachment_ids(
        history,
        latest_compaction,
        expand_generated_images,
        &attachment_meta,
        client::MAX_ACTIVE_MEDIA_ATTACHMENTS,
        client::MAX_ACTIVE_MEDIA_BYTES,
    );

    let mut image_data_urls = state
        .attachments
        .load_chat_image_data_urls_for_ids(&chat.id, &active_ids)
        .await?;

    if chat.is_side_chat && !active_ids.is_empty() {
        if let Ok(root_imgs) = state
            .attachments
            .load_chat_image_data_urls_for_ids(root_id, &active_ids)
            .await
        {
            for (k, v) in root_imgs {
                image_data_urls.entry(k).or_insert(v);
            }
        }
    }

    Ok((image_data_urls, attachment_meta))
}

fn extract_loaded_media_path(result: &str, mime_type: &str) -> Option<String> {
    let rest = result
        .strip_prefix("Loaded image: ")
        .or_else(|| result.strip_prefix("Loaded media: "))?;
    let marker = format!(" ({mime_type}, ");
    let raw = if let Some((path, _)) = rest.rsplit_once(&marker) {
        path
    } else if let Some((path, _)) = rest.split_once(" (") {
        path
    } else {
        rest.lines().next().unwrap_or(rest)
    };
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn resolve_tool_media_path(
    call: &RawToolCall,
    result: &str,
    img: &MessageImageDto,
    attachment_meta: &HashMap<String, AttachmentMediaMeta>,
) -> String {
    if let Some(path) = extract_loaded_media_path(result, &img.mime_type) {
        return path;
    }
    if let Ok(args) = serde_json::from_str::<serde_json::Value>(&call.arguments) {
        if let Some(path) = args
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            return path.to_string();
        }
    }
    if let Some(meta) = attachment_meta.get(&img.id) {
        return meta.disk_path.clone();
    }
    img.filename.clone()
}

fn build_assistant_turn_llm_messages(
    msg: MessageDto,
    image_data_urls: &HashMap<String, String>,
    attachment_paths: &HashMap<String, AttachmentMediaMeta>,
    expand_generated_images: bool,
) -> Vec<LlmMessage> {
    let has_structured_blocks = msg
        .blocks
        .iter()
        .any(|block| matches!(block, TurnBlock::ToolCall { .. } | TurnBlock::Wakeup { .. }));

    if !has_structured_blocks {
        if !msg.content.is_empty() {
            let content = if expand_generated_images {
                expand_attachment_urls_to_data_urls(&msg.content, image_data_urls)
            } else {
                msg.content
            };
            return vec![LlmMessage::assistant(content)];
        }
        if (msg.stopped || msg.timings.is_none()) && !msg.thinking.is_empty() {
            return vec![LlmMessage::assistant(STOPPED_TOOL_RESULT)];
        }
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut pending_text = String::new();
    let mut pending_calls: Vec<(RawToolCall, String, Vec<MessageImageDto>)> = Vec::new();

    for block in msg.blocks {
        match block {
            TurnBlock::Thinking { .. } | TurnBlock::Retry { .. } => {
                if !pending_calls.is_empty() {
                    flush_tool_run(
                        &mut out,
                        &mut pending_text,
                        &mut pending_calls,
                        image_data_urls,
                        attachment_paths,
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
                        attachment_paths,
                    );
                }
                if !content.is_empty() {
                    if !pending_text.is_empty() {
                        pending_text.push_str("\n\n");
                    }
                    if expand_generated_images {
                        pending_text.push_str(&expand_attachment_urls_to_data_urls(
                            &content,
                            image_data_urls,
                        ));
                    } else {
                        pending_text.push_str(&content);
                    }
                }
            }
            TurnBlock::ToolCall {
                id,
                name,
                arguments,
                extra_content,
                result,
                image,
                images,
                ..
            } => {
                let call_images = if !images.is_empty() {
                    images
                } else if let Some(img) = image {
                    vec![*img]
                } else {
                    Vec::new()
                };
                pending_calls.push((
                    RawToolCall {
                        id,
                        name,
                        arguments,
                        extra_content,
                    },
                    result.unwrap_or_else(|| STOPPED_TOOL_RESULT.to_string()),
                    call_images,
                ));
            }
            TurnBlock::Wakeup { content, .. } => {
                if !pending_calls.is_empty() {
                    flush_tool_run(
                        &mut out,
                        &mut pending_text,
                        &mut pending_calls,
                        image_data_urls,
                        attachment_paths,
                    );
                } else if !pending_text.is_empty() {
                    out.push(LlmMessage::assistant(std::mem::take(&mut pending_text)));
                }
                if out.is_empty() || out.last().is_some_and(|m| m.role == "user") {
                    out.push(LlmMessage::assistant(
                        compaction::COMPACT_HANDOFF_ACK.to_string(),
                    ));
                }
                out.push(LlmMessage::user(content));
            }
        }
    }

    if !pending_calls.is_empty() {
        flush_tool_run(
            &mut out,
            &mut pending_text,
            &mut pending_calls,
            image_data_urls,
            attachment_paths,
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
    out
}

fn append_or_push_user_tail(out: &mut Vec<LlmMessage>, tail: &str) {
    if tail.is_empty() {
        return;
    }
    if let Some(last_user) = out.iter_mut().rev().find(|m| m.role == "user") {
        last_user.append_text_suffix(tail);
    } else {
        out.push(LlmMessage::user(tail.to_string()));
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn build_llm_messages_with_context(
    history: Vec<MessageDto>,
    latest_compaction: Option<&CompactionDto>,
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    active_cwd: &Path,
    image_data_urls: &HashMap<String, String>,
    attachment_meta: &HashMap<String, AttachmentMediaMeta>,
    agent_ctx: &AgentPromptContext<'_>,
    tools_schema: Option<&[serde_json::Value]>,
    append_context_window: bool,
    expand_generated_images: bool,
) -> (Vec<LlmMessage>, u64) {
    build_llm_messages_with_tasks(
        history,
        latest_compaction,
        config_dir,
        project_path,
        active_cwd,
        image_data_urls,
        attachment_meta,
        agent_ctx,
        None,
        tools_schema,
        append_context_window,
        expand_generated_images,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_llm_messages_with_tasks(
    history: Vec<MessageDto>,
    latest_compaction: Option<&CompactionDto>,
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    active_cwd: &Path,
    image_data_urls: &HashMap<String, String>,
    attachment_meta: &HashMap<String, AttachmentMediaMeta>,
    agent_ctx: &AgentPromptContext<'_>,
    chat_tasks_tail: Option<&str>,
    tools_schema: Option<&[serde_json::Value]>,
    append_context_window: bool,
    expand_generated_images: bool,
) -> (Vec<LlmMessage>, u64) {
    let mut out = vec![LlmMessage::system(tools::build_agent_system_prompt(
        config_dir,
        project_path,
        active_cwd,
        agent_ctx,
    ))];

    let filtered_history = if let Some(comp) = latest_compaction {
        out.push(LlmMessage::user(
            compaction::format_compacted_handoff_user_message(&comp.summary),
        ));
        filter_history_after_compaction(history, comp)
    } else {
        history
    };

    for msg in filtered_history {
        match msg.role.as_str() {
            "user" => {
                let mut msg_media: Vec<(String, Option<String>)> = Vec::new();
                let mut omitted_notes: Vec<String> = Vec::new();
                for img in &msg.images {
                    let disk_path = attachment_meta
                        .get(&img.id)
                        .map(|m| m.disk_path.clone())
                        .unwrap_or_else(|| img.filename.clone());
                    if let Some(data_url) = image_data_urls.get(&img.id) {
                        msg_media.push((data_url.clone(), Some(disk_path)));
                    } else {
                        omitted_notes.push(format_lazy_omitted_media_note(
                            &img.id,
                            &disk_path,
                            attachment_meta,
                        ));
                    }
                }
                let mut user_text = if has_quote_segments(&msg.segments) {
                    format_segments_for_llm(&msg.segments)
                } else {
                    msg.content
                };
                if !omitted_notes.is_empty() {
                    if !user_text.trim().is_empty() {
                        user_text.push('\n');
                    }
                    user_text.push_str(&omitted_notes.join("\n"));
                }
                if msg_media.is_empty() && user_text.trim().is_empty() {
                    continue;
                }
                if latest_compaction.is_some()
                    && out.last().is_some_and(|last| last.role == "user")
                {
                    out.push(LlmMessage::assistant(
                        compaction::COMPACT_HANDOFF_ACK.to_string(),
                    ));
                }
                if !msg_media.is_empty() {
                    out.push(LlmMessage::user_with_media(&user_text, &msg_media));
                } else {
                    out.push(LlmMessage::user(user_text));
                }
            }
            "assistant" => {
                let prev_is_synthetic_ack = out.last().is_some_and(|last| {
                    last.role == "assistant"
                        && last.tool_calls.is_none()
                        && last.text_content() == Some(compaction::COMPACT_HANDOFF_ACK)
                });
                let assistant_msgs = build_assistant_turn_llm_messages(
                    msg,
                    image_data_urls,
                    attachment_meta,
                    expand_generated_images,
                );
                if !assistant_msgs.is_empty() {
                    if prev_is_synthetic_ack {
                        out.pop();
                    }
                    out.extend(assistant_msgs);
                }
            }
            _ => {}
        }
    }

    client::prune_old_media_attachments(
        &mut out,
        client::MAX_ACTIVE_MEDIA_ATTACHMENTS,
        client::MAX_ACTIVE_MEDIA_BYTES,
    );

    if let Some(active_tail) = tools::format_active_agents_tail(agent_ctx) {
        append_or_push_user_tail(&mut out, &active_tail);
    }

    if let Some(tasks_tail) = chat_tasks_tail {
        if !tasks_tail.trim().is_empty() {
            append_or_push_user_tail(&mut out, tasks_tail);
        }
    }

    let estimated_tokens = client::estimate_llm_context_tokens(&out, tools_schema);
    if append_context_window {
        let context_tail = tools::format_context_window_tail(estimated_tokens);
        append_or_push_user_tail(&mut out, &context_tail);
    }

    (out, estimated_tokens)
}

fn push_tool_images_message(
    out: &mut Vec<LlmMessage>,
    images: &[(String, String, String)],
    omitted_notes: &[String],
) {
    if images.is_empty() && omitted_notes.is_empty() {
        return;
    }

    if images.is_empty() {
        out.push(LlmMessage::user(omitted_notes.join("\n")));
        return;
    }

    let names: Vec<&str> = images.iter().map(|(name, _, _)| name.as_str()).collect();
    let mut label = format!("{} {}", client::VIEW_MEDIA_ATTACHMENT_PREFIX, names.join(", "));
    if !omitted_notes.is_empty() {
        label.push('\n');
        label.push_str(&omitted_notes.join("\n"));
    }
    let media: Vec<(String, Option<String>)> = images
        .iter()
        .map(|(_, url, path)| (url.clone(), Some(path.clone())))
        .collect();
    out.push(LlmMessage::user_with_media(&label, &media));
    client::prune_old_media_attachments(
        out,
        client::MAX_ACTIVE_MEDIA_ATTACHMENTS,
        client::MAX_ACTIVE_MEDIA_BYTES,
    );
}

fn flush_tool_run(
    out: &mut Vec<LlmMessage>,
    pending_text: &mut String,
    pending_calls: &mut Vec<(RawToolCall, String, Vec<MessageImageDto>)>,
    image_data_urls: &HashMap<String, String>,
    attachment_meta: &HashMap<String, AttachmentMediaMeta>,
) {
    let text = std::mem::take(pending_text);
    let content_opt = (!text.is_empty()).then_some(text);
    let raw_calls: Vec<RawToolCall> = pending_calls.iter().map(|(c, _, _)| c.clone()).collect();
    out.push(LlmMessage::assistant_with_tools(content_opt, &raw_calls));

    let mut step_images: Vec<(String, String, String)> = Vec::new();
    let mut omitted_notes: Vec<String> = Vec::new();
    for (call, result, imgs) in pending_calls.drain(..) {
        for img in imgs {
            let resolved_path = resolve_tool_media_path(&call, &result, &img, attachment_meta);
            if let Some(data_url) = image_data_urls.get(&img.id) {
                step_images.push((img.filename, data_url.clone(), resolved_path));
            } else {
                omitted_notes.push(format_lazy_omitted_media_note(
                    &img.id,
                    &resolved_path,
                    attachment_meta,
                ));
            }
        }
        out.push(LlmMessage::tool(call.id, result));
    }
    push_tool_images_message(out, &step_images, &omitted_notes);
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
            images: Vec::new(),
            truncated: None,
        });
    }
}

async fn materialize_generated_image_url(
    state: &AppState,
    chat_id: &str,
    raw_url: &str,
    generated_image_idx: &mut usize,
    materialized_data_urls: &mut HashMap<String, String>,
    image_data_urls: &mut HashMap<String, String>,
    turn_tool_attachments: &mut Vec<PreparedImage>,
) -> String {
    if let Some(existing) = materialized_data_urls.get(raw_url) {
        return existing.clone();
    }
    let trimmed = raw_url.trim();
    if trimmed.len() >= 11 && trimmed[..11].eq_ignore_ascii_case("data:image/") {
        let idx = *generated_image_idx;
        *generated_image_idx += 1;
        match state.attachments.save_data_url_image(chat_id, trimmed, idx).await {
            Ok((prepared, attachment_url)) => {
                image_data_urls.insert(prepared.id.clone(), trimmed.to_string());
                materialized_data_urls.insert(raw_url.to_string(), attachment_url.clone());
                turn_tool_attachments.push(prepared);
                return attachment_url;
            }
            Err(err) => {
                tracing::warn!(
                    chat_id = %chat_id,
                    error = %err,
                    "Failed to persist generated image data URL; keeping original URL"
                );
            }
        }
    }
    raw_url.to_string()
}

#[allow(clippy::too_many_arguments)]
async fn emit_content_text_delta(
    state: &AppState,
    sink: &SseSink,
    chat_id: &str,
    delta: &str,
    needs_content_separator: &mut bool,
    content_buf: &mut String,
    iter_content: &mut String,
    blocks: &mut Vec<TurnBlock>,
    turn_tool_attachments: &[PreparedImage],
    committed_attachment_count: &mut usize,
    checkpoint_msg_id: &mut Option<String>,
    thinking_buf: &str,
    checkpoint_dirty: &mut bool,
    last_checkpoint_at: &mut std::time::Instant,
) {
    if delta.is_empty() {
        return;
    }
    if *needs_content_separator && !content_buf.is_empty() {
        content_buf.push_str("\n\n");
        *needs_content_separator = false;
    }
    content_buf.push_str(delta);
    iter_content.push_str(delta);
    append_turn_text_block(blocks, false, delta);
    *checkpoint_dirty = true;
    sink.emit_event(
        "content",
        &json!({ "delta": delta }),
        LiveTurnPatch::Content { delta },
    )
    .await;
    if (checkpoint_msg_id.is_none()
        || last_checkpoint_at.elapsed() >= STREAM_CHECKPOINT_INTERVAL)
        && flush_assistant_checkpoint(
            state,
            chat_id,
            &sink.run_id,
            checkpoint_msg_id,
            thinking_buf,
            content_buf,
            blocks,
            turn_tool_attachments,
            committed_attachment_count,
            None,
            false,
            None,
        )
        .await
        .is_ok()
    {
        *checkpoint_dirty = false;
        *last_checkpoint_at = std::time::Instant::now();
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
        if let Some(existing_id) = checkpoint_msg_id.take() {
            let _ = db::chats::delete_assistant_checkpoint(&state.db, chat_id, &existing_id).await;
            state.clear_live_turn_checkpoint_message_id(chat_id, run_id);
        }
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

    let deleted_chat_failure = match &outcome {
        TurnRunResult::Failed { error, .. } => {
            is_deleted_chat_failure(&state, &chat_id, error).await
        }
        TurnRunResult::Completed { .. } => false,
    };

    if matches!(outcome, TurnRunResult::Failed { .. }) && !deleted_chat_failure {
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

    match &outcome {
        TurnRunResult::Completed { stopped: false, .. } => {
            state.clear_chat_turn_failure(&chat_id);
        }
        TurnRunResult::Failed { error, .. }
            if !deleted_chat_failure
                && !should_auto_delete
                && !permit.is_hard_stopped()
                && !state.is_chat_manually_stopped(&chat_id) =>
        {
            state.record_chat_turn_failure(&chat_id, error);
        }
        _ => {}
    }

    if deleted_chat_failure {
        let _ = state.take_turn_comm(&chat_id);
        state.clear_chat_turn_failure(&chat_id);
        sink.finish_and_emit("done", &json!({ "stopped": true }))
            .await;
        drop(permit);
        tracing::info!(
            chat_id = %chat_id,
            "Silently exiting turn after chat/subagent was deleted"
        );
        return;
    }

    if should_auto_delete {
        let comm = state.take_turn_comm(&chat_id);
        let self_handle = agent_handle_of(&chat);
        sink.finish_and_emit(terminal_event_name, &terminal_payload)
            .await;
        drop(permit);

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
                let fail_body = format!("[Subagent Failed] {error}");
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
                            content: fail_body.clone(),
                            origin_root_seq: origin_seq,
                            is_auto_finish: true,
                            notify_sender_on_finish: false,
                            reply_tx: None,
                        },
                    );
                }
            }
        }
        return;
    }

    let turn_task_wakeup_kind = detect_task_wakeup_kind(sink.is_wakeup, &user_prompt);
    let had_task_progress = state.take_task_progress_in_turn(&chat_id);
    let was_hard_stopped = permit.is_hard_stopped();
    let pending_comm = (!handing_off_to_steer).then(|| state.take_turn_comm(&chat_id));
    sink.finish_and_emit(terminal_event_name, &terminal_payload)
        .await;
    drop(permit);

    if let Some(comm) = pending_comm {
        let self_handle = agent_handle_of(&chat);
        let notify_sender_label = if chat.is_root_chat() {
            let trimmed_title = chat.title.trim();
            if trimmed_title.is_empty() {
                format!("chat {}", chat.short_id())
            } else {
                format!("chat {} ({})", chat.short_id(), trimmed_title)
            }
        } else {
            self_handle.clone()
        };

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
                            &notify_sender_label,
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
                                sender_name: notify_sender_label.clone(),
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
                let root_chat_id = root_id_of(&chat).to_string();
                let fail_body = if chat.is_root_chat() {
                    format!("[Chat Failed] {error}")
                } else {
                    format!("[Subagent Failed] {error}")
                };
                for (target_id, target_name, origin_seq) in comm.auto_notify_targets {
                    if comm.sent_to.contains(&target_id) || target_id == chat_id {
                        continue;
                    }
                    if let Ok(edge) = insert_agent_message(
                        &state.db,
                        &root_chat_id,
                        &chat_id,
                        &notify_sender_label,
                        &target_id,
                        &target_name,
                        &fail_body,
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
                            sender_name: notify_sender_label.clone(),
                            recipient_chat_id: target_id,
                            content: fail_body.clone(),
                            origin_root_seq: origin_seq,
                            is_auto_finish: true,
                            notify_sender_on_finish: false,
                            reply_tx: None,
                        },
                    );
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
    } else if sink.is_wakeup {
        let mut updated_root = db::chats::get_chat(&state.db, &chat_id)
            .await
            .unwrap_or_else(|_| chat.clone());
        updated_root.status = if state.is_generating(&chat_id) {
            "generating".to_string()
        } else {
            "idle".to_string()
        };
        state.broadcast_event(GlobalEvent::ChatUpdated(updated_root));
    }

    if !state.is_generating(&chat_id)
        && !was_hard_stopped
        && matches!(
            outcome,
            TurnRunResult::Completed { stopped: false, .. } | TurnRunResult::Failed { .. }
        )
    {
        let queued = state.take_pending_wakeups(&chat_id);
        if !queued.is_empty() {
            tokio::spawn(handle_wakeup_batch(state, chat_id, queued));
            return;
        }

        // If the turn aborted on an upstream safety/content-filter stub, force-clear any
        // prior Manage_Tasks(wait) so Tasks Autopilot wakes the agent instead of sleeping.
        if let TurnRunResult::Failed { error, .. } = &outcome {
            if crate::api::tasks::is_upstream_filter_error(error) {
                let _ = crate::api::tasks::resume_tasks_from_waiting(&state, &chat_id).await;
            }
        }

        let eligible_for_autopilot = (chat.is_root_chat() || chat.is_side_chat)
            && !state.is_chat_manually_stopped(&chat_id)
            && state.task_waiting_reason(&chat_id).is_none();
        let mut continuation_scheduled = false;

        if eligible_for_autopilot {
            match &outcome {
                TurnRunResult::Failed { error, .. } => {
                    let all_tasks = db::tasks::list_chat_tasks(&state.db, &chat_id)
                        .await
                        .unwrap_or_default();
                    let stored_state = if all_tasks.is_empty() {
                        None
                    } else {
                        db::tasks::get_chat_task_state(&state.db, &chat_id)
                            .await
                            .ok()
                            .flatten()
                    };
                    let all_done = !all_tasks.is_empty() && all_tasks.iter().all(|t| t.completed);
                    let already_verified = all_done
                        && stored_state
                            .as_ref()
                            .is_some_and(|s| s.verify_status == db::tasks::VERIFY_PASSED);

                    if !all_tasks.is_empty() && !already_verified {
                        if crate::api::tasks::is_transient_task_error(error) {
                            crate::api::tasks::schedule_transient_task_retry(
                                &state, &chat_id, error,
                            )
                            .await;
                            continuation_scheduled = true;
                        } else {
                            let short_err = crate::api::tasks::short_error_summary(error);
                            let streak = stored_state
                                .as_ref()
                                .map(|s| s.no_progress_wakeups)
                                .unwrap_or(0);
                            crate::api::tasks::mark_tasks_paused(
                                &state,
                                &chat_id,
                                short_err.clone(),
                                Some("Paused after non-retryable upstream error".to_string()),
                                Some(short_err),
                                streak,
                            )
                            .await;
                        }
                    } else if crate::api::tasks::is_upstream_filter_error(error) {
                        // Even without active tasks, wake the agent after a false-positive
                        // upstream filter stub — strictly capped at 3 wakeups per 60s.
                        match state.schedule_filter_recovery_wakeup(&chat_id, error.clone()) {
                            Some(attempt) => {
                                continuation_scheduled = true;
                                tracing::info!(
                                    chat_id = %chat_id,
                                    attempt = attempt,
                                    max_attempts = crate::state::AppState::MAX_FILTER_WAKEUPS_PER_WINDOW,
                                    "Scheduled no-task content-filter recovery wakeup"
                                );
                            }
                            None => {
                                tracing::warn!(
                                    chat_id = %chat_id,
                                    max_attempts = crate::state::AppState::MAX_FILTER_WAKEUPS_PER_WINDOW,
                                    "Suppressed no-task content-filter recovery wakeup: per-minute rate limit reached"
                                );
                            }
                        }
                    }
                }
                TurnRunResult::Completed { stopped: false, .. } => {
                    if let Ok(all_tasks) = db::tasks::list_chat_tasks(&state.db, &chat_id).await {
                        if all_tasks.is_empty() {
                            state.reset_task_wakeup_streak(&chat_id);
                        } else {
                            let mut st = db::tasks::get_chat_task_state(&state.db, &chat_id)
                                .await
                                .ok()
                                .flatten()
                                .unwrap_or_else(|| db::tasks::default_chat_task_state(&chat_id));
                            st.retry_attempt = 0;
                            st.retry_at = None;
                            st.retry_error = None;

                            let incomplete: Vec<crate::models::ChatTaskDto> =
                                all_tasks.iter().filter(|t| !t.completed).cloned().collect();
                            let is_autopilot_continue_or_verify = matches!(
                                turn_task_wakeup_kind,
                                Some(
                                    crate::state::TaskWakeupKind::Continue
                                        | crate::state::TaskWakeupKind::FinalVerification
                                )
                            );

                            if !incomplete.is_empty() {
                                if had_task_progress || !is_autopilot_continue_or_verify {
                                    st.no_progress_wakeups = 0;
                                    state.reset_task_wakeup_streak(&chat_id);
                                } else {
                                    st.no_progress_wakeups += 1;
                                }

                                if st.no_progress_wakeups
                                    >= crate::api::tasks::MAX_NO_PROGRESS_TASK_WAKEUPS
                                {
                                    tracing::warn!(
                                        chat_id = %chat_id,
                                        no_progress_wakeups = st.no_progress_wakeups,
                                        "Loop guard paused task autopilot after consecutive turns with no task progress"
                                    );
                                    crate::api::tasks::mark_tasks_paused(
                                        &state,
                                        &chat_id,
                                        format!(
                                            "No task progress after {} turns · waiting for input",
                                            st.no_progress_wakeups
                                        ),
                                        Some(
                                            "Loop guard paused autopilot until you reply"
                                                .to_string(),
                                        ),
                                        None,
                                        st.no_progress_wakeups,
                                    )
                                    .await;
                                } else if !state.is_chat_manually_stopped(&chat_id) {
                                    let first_reopened = incomplete.iter().find(|t| t.reopened);
                                    if let Some(reopened_item) = first_reopened {
                                        st.phase = db::tasks::PHASE_REOPENED.to_string();
                                        st.verify_status = db::tasks::VERIFY_REOPENED.to_string();
                                        st.detail = reopened_item
                                            .reopen_note
                                            .clone()
                                            .or_else(|| Some("Fixing reopened item".to_string()));
                                    } else {
                                        st.phase = db::tasks::PHASE_WORKING.to_string();
                                        st.detail = None;
                                        if st.verify_status == db::tasks::VERIFY_BLOCKED
                                            || st.verify_status == db::tasks::VERIFY_PASSED
                                        {
                                            st.verify_status =
                                                db::tasks::VERIFY_PENDING.to_string();
                                        }
                                    }
                                    let _ = db::tasks::upsert_chat_task_state(&state.db, &st).await;
                                    let _ = crate::api::tasks::broadcast_tasks_snapshot(
                                        &state, &chat_id,
                                    )
                                    .await;

                                    let tasks_payload: Vec<(
                                        String,
                                        String,
                                        bool,
                                        Option<String>,
                                    )> = incomplete
                                        .into_iter()
                                        .map(|t| {
                                            let short = if t.id.len() >= 8 {
                                                t.id[..8].to_string()
                                            } else {
                                                t.id
                                            };
                                            (short, t.content, t.reopened, t.reopen_note)
                                        })
                                        .collect();
                                    let notice = WakeupNotice::TaskVerification(
                                        crate::state::TaskVerificationNotice {
                                            notice_id: format!(
                                                "tsk-{}",
                                                &Uuid::new_v4().simple().to_string()[..8]
                                            ),
                                            kind: crate::state::TaskWakeupKind::Continue,
                                            tasks: tasks_payload,
                                            pass_number: st.verify_pass_count,
                                            retry_attempt: 0,
                                            retry_error: None,
                                        },
                                    );
                                    tokio::spawn(handle_wakeup_batch(
                                        state,
                                        chat_id,
                                        vec![notice],
                                    ));
                                    return;
                                }
                            } else if st.verify_status != db::tasks::VERIFY_PASSED {
                                let repeated_unconcluded_verify = turn_task_wakeup_kind
                                    == Some(crate::state::TaskWakeupKind::FinalVerification)
                                    && !had_task_progress;

                                if repeated_unconcluded_verify {
                                    st.no_progress_wakeups += 1;
                                } else {
                                    st.no_progress_wakeups = 0;
                                    state.reset_task_wakeup_streak(&chat_id);
                                    if st.verify_status != db::tasks::VERIFY_RUNNING {
                                        st.verify_pass_count += 1;
                                    }
                                }
                                st.verify_pass_count = st.verify_pass_count.max(1);

                                if st.no_progress_wakeups
                                    >= crate::api::tasks::MAX_NO_PROGRESS_TASK_WAKEUPS
                                {
                                    tracing::warn!(
                                        chat_id = %chat_id,
                                        no_progress_wakeups = st.no_progress_wakeups,
                                        "Loop guard paused Final Verification after consecutive turns without verify_pass or reopen"
                                    );
                                    crate::api::tasks::mark_tasks_paused(
                                        &state,
                                        &chat_id,
                                        format!(
                                            "No verification result after {} turns · waiting for input",
                                            st.no_progress_wakeups
                                        ),
                                        Some(
                                            "Loop guard paused autopilot until you reply"
                                                .to_string(),
                                        ),
                                        None,
                                        st.no_progress_wakeups,
                                    )
                                    .await;
                                } else if !state.is_chat_manually_stopped(&chat_id) {
                                    st.phase = db::tasks::PHASE_VERIFYING.to_string();
                                    st.verify_status = db::tasks::VERIFY_RUNNING.to_string();
                                    st.detail = Some(format!(
                                        "Pass {} · Checking build, tests, and edge cases",
                                        st.verify_pass_count
                                    ));
                                    let _ = db::tasks::upsert_chat_task_state(&state.db, &st).await;
                                    let _ = crate::api::tasks::broadcast_tasks_snapshot(
                                        &state, &chat_id,
                                    )
                                    .await;

                                    let notice = WakeupNotice::TaskVerification(
                                        crate::state::TaskVerificationNotice {
                                            notice_id: format!(
                                                "vfy-{}",
                                                &Uuid::new_v4().simple().to_string()[..8]
                                            ),
                                            kind: crate::state::TaskWakeupKind::FinalVerification,
                                            tasks: Vec::new(),
                                            pass_number: st.verify_pass_count,
                                            retry_attempt: 0,
                                            retry_error: None,
                                        },
                                    );
                                    tokio::spawn(handle_wakeup_batch(
                                        state,
                                        chat_id,
                                        vec![notice],
                                    ));
                                    return;
                                }
                            } else {
                                st.no_progress_wakeups = 0;
                                state.reset_task_wakeup_streak(&chat_id);
                                if st.phase != db::tasks::PHASE_VERIFIED {
                                    st.phase = db::tasks::PHASE_VERIFIED.to_string();
                                    let _ = db::tasks::upsert_chat_task_state(&state.db, &st).await;
                                    let _ = crate::api::tasks::broadcast_tasks_snapshot(
                                        &state, &chat_id,
                                    )
                                    .await;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if !continuation_scheduled
            && (chat.is_root_chat() || chat.is_side_chat)
            && !state.is_chat_manually_stopped(&chat_id)
        {
            match outcome {
                TurnRunResult::Completed {
                    stopped: false,
                    content,
                    ..
                } => {
                    spawn_completion_notification(state, chat_id, chat, content, false);
                }
                TurnRunResult::Failed { error, .. } => {
                    let short_err = crate::api::tasks::short_error_summary(&error);
                    spawn_completion_notification(state, chat_id, chat, short_err, true);
                }
                _ => {}
            }
        }
    }
}

const COMPLETION_TITLE_WAIT_TIMEOUT: Duration = Duration::from_millis(1200);

fn spawn_completion_notification(
    state: AppState,
    chat_id: String,
    fallback_chat: ChatSummary,
    preview_source: String,
    is_error: bool,
) {
    tokio::spawn(async move {
        let mut latest_chat = db::chats::get_chat(&state.db, &chat_id)
            .await
            .unwrap_or(fallback_chat);

        if latest_chat.title.trim().is_empty() {
            if let Some(mut title_rx) = state.subscribe_active_title(&chat_id) {
                let wait_title = async {
                    loop {
                        if let Some(title) = title_rx
                            .borrow()
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                        {
                            return Some(title);
                        }
                        if title_rx.changed().await.is_err() {
                            return None;
                        }
                    }
                };
                if let Ok(Some(generated)) =
                    tokio::time::timeout(COMPLETION_TITLE_WAIT_TIMEOUT, wait_title).await
                {
                    latest_chat.title = generated;
                } else if let Ok(refreshed) = db::chats::get_chat(&state.db, &chat_id).await {
                    latest_chat = refreshed;
                }
            }
        }

        if state.is_chat_manually_stopped(&chat_id) {
            return;
        }
        state.notify_chat_work_finished(&latest_chat, &preview_source, is_error);
    });
}

async fn build_effective_chat_history(
    state: &AppState,
    chat: &ChatSummary,
    own_history: Vec<MessageDto>,
    has_own_compaction: bool,
) -> Vec<MessageDto> {
    if !chat.is_side_chat || has_own_compaction {
        return own_history;
    }

    let mut combined = db::chats::get_chat_snapshot_messages(&state.db, &chat.id)
        .await
        .unwrap_or_default();
    if combined.last().is_some_and(|m| m.role == "user") {
        combined.push(MessageDto {
            id: String::new(),
            chat_id: chat.id.clone(),
            seq: 0,
            role: "assistant".to_string(),
            thinking: String::new(),
            content: "[Side chat branched while @main is still processing the message above. Handle only the side-chat messages below.]".to_string(),
            segments: Vec::new(),
            blocks: Vec::new(),
            file_changes: Vec::new(),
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
}

fn uses_subagent_llm_slot(chat: &ChatSummary) -> bool {
    !chat.is_root_chat() && !chat.is_side_chat
}

fn live_agent_status_label(state: &AppState, chat_id: &str) -> String {
    if state.is_subagent_queued(chat_id) {
        "queued".to_string()
    } else if state.is_generating(chat_id) {
        "generating".to_string()
    } else {
        "idle".to_string()
    }
}

async fn load_swarm_prompt_inputs(
    state: &AppState,
    chat: &ChatSummary,
    root_id: &str,
) -> (
    Vec<crate::models::ProviderDto>,
    Vec<ChatSummary>,
    Vec<ChatSummary>,
    Option<String>,
) {
    let configured_providers = db::providers::list_providers(&state.db)
        .await
        .unwrap_or_default();
    let configured_providers =
        crate::tools::enrich_providers_with_live_models(state, configured_providers).await;
    let since_1h = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let external_chats: Vec<ChatSummary> = list_recent_or_generating_chats(&state.db, &since_1h)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|c| c.id != root_id && c.root_chat_id.as_deref() != Some(root_id))
        .map(|mut c| {
            c.status = live_agent_status_label(state, &c.id);
            c
        })
        .collect();

    let mut swarm_roster: Vec<ChatSummary> = Vec::new();
    let mut parent_handle_owned: Option<String> = None;
    if let Ok(peers) = list_root_session_peers(&state.db, root_id).await {
        if !peers.is_empty() || !chat.is_root_chat() || !external_chats.is_empty() {
            if let Ok(mut root_row) = db::chats::get_chat(&state.db, root_id).await {
                root_row.status = live_agent_status_label(state, &root_row.id);
                swarm_roster.push(root_row);
            }
            for mut p in peers {
                p.status = live_agent_status_label(state, &p.id);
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

    (
        configured_providers,
        swarm_roster,
        external_chats,
        parent_handle_owned,
    )
}

async fn persist_and_emit_context_usage(
    state: &AppState,
    sink: &SseSink,
    chat: &ChatSummary,
    context_tokens: u64,
) {
    if let Err(err) = db::chats::update_chat_context_tokens(&state.db, &chat.id, context_tokens).await
    {
        tracing::warn!(chat_id = %chat.id, error = %err, "Failed to update chat context_tokens");
    }
    let payload = SseContextUsagePayload {
        context_tokens,
        context_window: chat.context_window(),
    };
    sink.emit_event(
        "context_usage",
        &payload,
        LiveTurnPatch::ContextTokens(context_tokens),
    )
    .await;
}

fn extract_compact_focus(raw_arguments: &str) -> Result<String, String> {
    let trimmed = raw_arguments.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("Invalid JSON arguments for Compact: {e}"))?;
    let Some(obj) = parsed.as_object() else {
        return Err("Arguments for Compact must be a JSON object".to_string());
    };
    match obj.get("focus") {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(s)) => Ok(s.trim().to_string()),
        Some(_) => Err("Optional parameter 'focus' for tool 'Compact' must be a string".to_string()),
    }
}

fn record_tool_result_in_blocks(
    blocks: &mut [TurnBlock],
    call_id: &str,
    output: String,
    is_error: bool,
    duration_ms: u64,
    tool_images: Vec<MessageImageDto>,
) {
    if let Some(TurnBlock::ToolCall {
        result,
        is_error: err_slot,
        duration_ms: dur_slot,
        image,
        images,
        ..
    }) = blocks
        .iter_mut()
        .rev()
        .find(|b| matches!(b, TurnBlock::ToolCall { id, .. } if id == call_id))
    {
        *result = Some(output);
        *err_slot = is_error;
        *dur_slot = Some(duration_ms);
        *image = tool_images.first().cloned().map(Box::new);
        *images = if tool_images.len() > 1 {
            tool_images
        } else {
            Vec::new()
        };
    }
}

async fn emit_tool_call_result_sse(
    sink: &SseSink,
    call_id: &str,
    output: &str,
    is_error: bool,
    duration_ms: u64,
    tool_images: &[MessageImageDto],
) {
    sink.state.touch_turn_activity(&sink.chat_id);
    let mut result_payload = json!({
        "id": call_id,
        "result": output,
        "is_error": is_error,
        "duration_ms": duration_ms,
    });
    let first_image = tool_images.first();
    if let Some(dto) = first_image {
        result_payload["image"] = json!(dto);
    }
    if tool_images.len() > 1 {
        result_payload["images"] = json!(tool_images);
    }
    sink.emit_event(
        "tool_call_result",
        &result_payload,
        LiveTurnPatch::ToolCallResult {
            id: call_id,
            result: output,
            is_error,
            duration_ms,
            image: first_image,
            images: tool_images,
        },
    )
    .await;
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

    let latest_compaction = match db::chats::get_latest_compaction(&state.db, &chat_id).await {
        Ok(comp) => comp,
        Err(err) => {
            tracing::warn!(chat_id = %chat_id, error = %err, "Failed to load latest compaction");
            None
        }
    };

    let root_id = root_id_of(chat);
    let last_own_seq = own_history.last().map_or(*current_turn_seq, |m| m.seq);
    let history =
        build_effective_chat_history(state, chat, own_history, latest_compaction.is_some()).await;

    let expand_generated_images = is_image_generation_model(model);
    let (mut image_data_urls, attachment_paths) = match load_chat_media_maps(
        state,
        chat,
        root_id,
        &history,
        latest_compaction.as_ref(),
        expand_generated_images,
    )
    .await
    {
        Ok(maps) => maps,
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

    let (configured_providers, swarm_roster, external_chats, parent_handle_owned) =
        load_swarm_prompt_inputs(state, chat, root_id).await;

    let mut active_chat = chat.clone();
    let initial_prompt_ctx = AgentPromptContext {
        self_chat: Some(&active_chat),
        parent_handle: parent_handle_owned.as_deref(),
        providers: &configured_providers,
        teammates: &swarm_roster,
        external_chats: &external_chats,
    };

    let mut tools_schema =
        tools::openai_tool_definitions_for_chat_with_mcp(Some(&active_chat), Some(&state.mcp));
    let chat_tasks_tail = if chat.is_root_chat() || chat.is_side_chat {
        crate::api::tasks::format_chat_tasks_prompt_tail(&state.db, &chat_id).await
    } else {
        None
    };
    let (mut llm_messages, mut current_context_tokens) = build_llm_messages_with_tasks(
        history.clone(),
        latest_compaction.as_ref(),
        Some(state.config_dir.as_path()),
        project_path,
        active_cwd,
        &image_data_urls,
        &attachment_paths,
        &initial_prompt_ctx,
        chat_tasks_tail.as_deref(),
        Some(tools_schema.as_slice()),
        true,
        expand_generated_images,
    );
    persist_and_emit_context_usage(state, sink, chat, current_context_tokens).await;

    let mut auto_compact_failed_in_turn = false;
    if current_context_tokens >= AUTO_COMPACT_HARD_LIMIT_TOKENS {
        if tracker.advance(StageName::Compacting) {
            send_stage_event(sink, &tracker).await;
        }
        let (active_for_compaction, _) = build_llm_messages_with_tasks(
            history.clone(),
            latest_compaction.as_ref(),
            Some(state.config_dir.as_path()),
            project_path,
            active_cwd,
            &image_data_urls,
            &attachment_paths,
            &initial_prompt_ctx,
            chat_tasks_tail.as_deref(),
            Some(tools_schema.as_slice()),
            false,
            false,
        );
        if active_for_compaction.iter().any(|m| m.role != "system") {
            let auto_focus = "Automatic emergency compaction triggered at 312,000 tokens. Preserve all active task context, file paths, findings, live resources, and immediate next steps.".to_string();
            let maybe_compact_slot = if uses_subagent_llm_slot(chat) {
                state
                    .acquire_subagent_slot_for_root(
                        &chat_id,
                        root_id,
                        Some(permit.subscribe()),
                        Some(permit.subscribe_steer()),
                    )
                    .await
            } else {
                None
            };
            if !uses_subagent_llm_slot(chat) || maybe_compact_slot.is_some() {
                if maybe_compact_slot.is_some() {
                    state.touch_turn_activity(&chat_id);
                }
                let comp_result = compaction::generate_compaction_handoff(
                    CompactionRunParams {
                        http: state.http.clone(),
                        base_url: provider.base_url.clone(),
                        api_key: provider.api_key.clone(),
                        model: model.to_string(),
                        reasoning: chat.reasoning,
                        session_id: Some(chat_id.clone()),
                        active_messages: active_for_compaction,
                        tools_for_token_estimate: Some(tools_schema.clone()),
                        focus: auto_focus.clone(),
                    },
                    permit.subscribe_llm_cancel(),
                    |_| {},
                )
                .await;
                drop(maybe_compact_slot);

                match comp_result {
                    Ok(comp_out) if !comp_out.stopped => {
                        if comp_out.tokens_after >= AUTO_COMPACT_HARD_LIMIT_TOKENS {
                            auto_compact_failed_in_turn = true;
                        }
                        let covering_up_to_seq = last_own_seq.max(*current_turn_seq);
                        match db::chats::insert_compaction(
                            &state.db,
                            &chat_id,
                            covering_up_to_seq,
                            None,
                            &auto_focus,
                            &comp_out.summary,
                            comp_out.tokens_before,
                            comp_out.tokens_after,
                        )
                        .await
                        {
                            Ok(compaction_dto) => {
                                let (rebuilt_msgs, rebuilt_tokens) = build_llm_messages_with_tasks(
                                    history,
                                    Some(&compaction_dto),
                                    Some(state.config_dir.as_path()),
                                    project_path,
                                    active_cwd,
                                    &image_data_urls,
                                    &attachment_paths,
                                    &initial_prompt_ctx,
                                    chat_tasks_tail.as_deref(),
                                    Some(tools_schema.as_slice()),
                                    true,
                                    expand_generated_images,
                                );
                                llm_messages = rebuilt_msgs;
                                current_context_tokens = rebuilt_tokens;
                                if current_context_tokens >= AUTO_COMPACT_HARD_LIMIT_TOKENS {
                                    auto_compact_failed_in_turn = true;
                                }
                                sink.emit_event(
                                    "compacted",
                                    &SseCompactedPayload {
                                        compaction: compaction_dto,
                                        context_tokens: current_context_tokens,
                                        context_window: chat.context_window(),
                                    },
                                    LiveTurnPatch::ContextTokens(current_context_tokens),
                                )
                                .await;
                                persist_and_emit_context_usage(
                                    state,
                                    sink,
                                    chat,
                                    current_context_tokens,
                                )
                                .await;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    chat_id = %chat_id,
                                    error = %err,
                                    "Failed to save start-of-turn emergency compaction checkpoint"
                                );
                                auto_compact_failed_in_turn = true;
                            }
                        }
                    }
                    Ok(_) => {
                        auto_compact_failed_in_turn = true;
                    }
                    Err(err_msg) => {
                        tracing::warn!(
                            chat_id = %chat_id,
                            error = %err_msg,
                            "Start-of-turn emergency auto-compaction failed; continuing turn without compaction"
                        );
                        auto_compact_failed_in_turn = true;
                    }
                }
            }
        }
    }

    let mut needs_title = (chat.parent_chat_id.is_none() || chat.is_side_chat)
        && chat.title.trim().is_empty()
        && !state.is_generating_title(&chat_id);
    let mut title_rx: Option<watch::Receiver<Option<String>>> = None;
    let mut title_emitted = false;
    let turn_succeeded = Arc::new(AtomicBool::new(false));

    let mut blocks: Vec<TurnBlock> = Vec::new();
    let mut turn_tool_attachments: Vec<PreparedImage> = Vec::new();
    let mut committed_attachment_count: usize = 0;
    let mut checkpoint_msg_id: Option<String> = None;
    let mut mid_turn_compacted_seq: Option<i64> = None;
    let mut last_checkpoint_at = std::time::Instant::now();
    let mut checkpoint_dirty = false;
    let mut thinking_buf = String::new();
    let mut content_buf = String::new();
    let mut needs_content_separator = false;
    let mut loop_guard = ToolLoopGuard::default();
    let mut step_idx: usize = 0;

    loop {
        // Re-read per-chat MCP server list and access mode before every follow-up step
        // so Manage_Mcp and Read Only <-> All toggles take effect immediately inside the same turn.
        if step_idx > 0 {
            if let Ok(latest_mcp) =
                db::chats::get_chat_enabled_mcp_servers(&state.db, &chat_id).await
            {
                active_chat.enabled_mcp_servers = latest_mcp;
            }
            let prev_access_mode = active_chat.access_mode;
            if let Ok(latest_mode) = db::chats::get_chat_access_mode(&state.db, &chat_id).await {
                active_chat.access_mode = latest_mode;
            }
            if active_chat.access_mode != prev_access_mode {
                if let Some(first) = llm_messages.first_mut() {
                    if first.role == "system" {
                        let refreshed_prompt_ctx = AgentPromptContext {
                            self_chat: Some(&active_chat),
                            parent_handle: parent_handle_owned.as_deref(),
                            providers: &configured_providers,
                            teammates: &swarm_roster,
                            external_chats: &external_chats,
                        };
                        *first = LlmMessage::system(tools::build_agent_system_prompt(
                            Some(state.config_dir.as_path()),
                            project_path,
                            active_cwd,
                            &refreshed_prompt_ctx,
                        ));
                    }
                }
            }
            tools_schema = tools::openai_tool_definitions_for_chat_with_mcp(
                Some(&active_chat),
                Some(&state.mcp),
            );
        }
        step_idx += 1;

        let cancel_rx = permit.subscribe();
        let steer_rx = permit.subscribe_steer();
        let llm_cancel_rx = permit.subscribe_llm_cancel();

        // Subagents acquire an LLM concurrency slot ONLY for the upstream HTTP stream
        // and drop it before executing any tools, eliminating nested Matryoshka deadlocks.
        let subagent_llm_slot = if uses_subagent_llm_slot(chat) {
            match state
                .acquire_subagent_slot_for_root(
                    &chat_id,
                    root_id,
                    Some(cancel_rx.clone()),
                    Some(steer_rx.clone()),
                )
                .await
            {
                Some(slot) => {
                    state.touch_turn_activity(&chat_id);
                    Some(slot)
                }
                None => None,
            }
        } else {
            None
        };

        let cancelled_while_queued =
            uses_subagent_llm_slot(chat) && subagent_llm_slot.is_none();

        let (llm_tx, mut llm_rx) = mpsc::channel::<LlmStreamEvent>(LLM_CHANNEL_CAPACITY);
        if !cancelled_while_queued {
            tokio::spawn(client::stream_chat_with_tools_and_session(
                state.http.clone(),
                provider.base_url.clone(),
                provider.api_key.clone(),
                model.to_string(),
                chat.reasoning,
                llm_messages.clone(),
                Some(tools_schema.clone()),
                Some(chat_id.clone()),
                llm_cancel_rx.clone(),
                llm_tx,
            ));
        }

        let step_base_thinking_len = thinking_buf.len();
        let step_base_content_len = content_buf.len();
        let mut step_base_blocks = blocks.clone();
        let step_base_needs_sep = needs_content_separator;
        let step_base_attachment_len = turn_tool_attachments.len();
        let mut iter_thinking = String::new();
        let mut iter_content = String::new();
        let mut pending_calls: Option<Vec<RawToolCall>> = None;
        let mut step_usage_total: Option<u64> = None;
        let mut inline_sanitizer = InlineImageSanitizer::default();
        let mut generated_image_idx: usize = turn_tool_attachments.len();
        let mut materialized_data_urls: HashMap<String, String> = HashMap::new();

        let step_outcome = if cancelled_while_queued {
            StepOutcome::Finished { stopped: true }
        } else {
            loop {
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
                let tail = inline_sanitizer.flush();
                if !tail.is_empty() {
                    if needs_content_separator && !content_buf.is_empty() {
                        content_buf.push_str("\n\n");
                    }
                    content_buf.push_str(&tail);
                    iter_content.push_str(&tail);
                    append_turn_text_block(&mut blocks, false, &tail);
                }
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
                    state.touch_turn_activity(&chat_id);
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
                    state.touch_turn_activity(&chat_id);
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
                    state.touch_turn_activity(&chat_id);
                    let segments = inline_sanitizer.push(&delta);
                    let mut out_delta = String::new();
                    for seg in segments {
                        match seg {
                            SanitizedSegment::Text(text) => out_delta.push_str(&text),
                            SanitizedSegment::DataImage { alt, data_url } => {
                                let url = materialize_generated_image_url(
                                    state,
                                    &chat_id,
                                    &data_url,
                                    &mut generated_image_idx,
                                    &mut materialized_data_urls,
                                    &mut image_data_urls,
                                    &mut turn_tool_attachments,
                                )
                                .await;
                                out_delta.push_str(&format!("![{alt}]({url})"));
                            }
                        }
                    }
                    emit_content_text_delta(
                        state,
                        sink,
                        &chat_id,
                        &out_delta,
                        &mut needs_content_separator,
                        &mut content_buf,
                        &mut iter_content,
                        &mut blocks,
                        &turn_tool_attachments,
                        &mut committed_attachment_count,
                        &mut checkpoint_msg_id,
                        &thinking_buf,
                        &mut checkpoint_dirty,
                        &mut last_checkpoint_at,
                    )
                    .await;
                }
                LlmStreamEvent::GeneratedImage(raw_url) => {
                    state.touch_turn_activity(&chat_id);
                    let tail = inline_sanitizer.flush();
                    emit_content_text_delta(
                        state,
                        sink,
                        &chat_id,
                        &tail,
                        &mut needs_content_separator,
                        &mut content_buf,
                        &mut iter_content,
                        &mut blocks,
                        &turn_tool_attachments,
                        &mut committed_attachment_count,
                        &mut checkpoint_msg_id,
                        &thinking_buf,
                        &mut checkpoint_dirty,
                        &mut last_checkpoint_at,
                    )
                    .await;
                    if !materialized_data_urls.contains_key(&raw_url) {
                        let url = materialize_generated_image_url(
                            state,
                            &chat_id,
                            &raw_url,
                            &mut generated_image_idx,
                            &mut materialized_data_urls,
                            &mut image_data_urls,
                            &mut turn_tool_attachments,
                        )
                        .await;
                        let prefix = if content_buf.is_empty()
                            || needs_content_separator
                            || content_buf.ends_with("\n\n")
                        {
                            ""
                        } else if content_buf.ends_with('\n') {
                            "\n"
                        } else {
                            "\n\n"
                        };
                        let md = format!("{prefix}![Generated image]({url})");
                        emit_content_text_delta(
                            state,
                            sink,
                            &chat_id,
                            &md,
                            &mut needs_content_separator,
                            &mut content_buf,
                            &mut iter_content,
                            &mut blocks,
                            &turn_tool_attachments,
                            &mut committed_attachment_count,
                            &mut checkpoint_msg_id,
                            &thinking_buf,
                            &mut checkpoint_dirty,
                            &mut last_checkpoint_at,
                        )
                        .await;
                    }
                }
                LlmStreamEvent::ToolCallsReady(calls) => {
                    state.touch_turn_activity(&chat_id);
                    let tail = inline_sanitizer.flush();
                    emit_content_text_delta(
                        state,
                        sink,
                        &chat_id,
                        &tail,
                        &mut needs_content_separator,
                        &mut content_buf,
                        &mut iter_content,
                        &mut blocks,
                        &turn_tool_attachments,
                        &mut committed_attachment_count,
                        &mut checkpoint_msg_id,
                        &thinking_buf,
                        &mut checkpoint_dirty,
                        &mut last_checkpoint_at,
                    )
                    .await;
                    pending_calls = Some(calls);
                }
                LlmStreamEvent::Usage(usage) => {
                    let total = if usage.total_tokens > 0 {
                        usage.total_tokens
                    } else {
                        usage.prompt_tokens.saturating_add(usage.completion_tokens)
                    };
                    if total > 0 {
                        step_usage_total = Some(total);
                    }
                }
                LlmStreamEvent::RetryReset {
                    attempt,
                    max_attempts,
                    delay_ms,
                    reason,
                    detail,
                    coalesce,
                } => {
                    inline_sanitizer.clear();
                    materialized_data_urls.clear();
                    let rollback_from = step_base_attachment_len.max(committed_attachment_count);
                    if turn_tool_attachments.len() > rollback_from {
                        let discarded: Vec<PreparedImage> =
                            turn_tool_attachments.drain(rollback_from..).collect();
                        for item in &discarded {
                            image_data_urls.remove(&item.id);
                        }
                        state.attachments.cleanup_pending_and_files(&discarded).await;
                    }
                    thinking_buf.truncate(step_base_thinking_len);
                    content_buf.truncate(step_base_content_len);
                    crate::models::push_turn_retry_block(
                        &mut step_base_blocks,
                        attempt,
                        max_attempts,
                        delay_ms,
                        reason.clone(),
                        detail.clone(),
                        coalesce,
                    );
                    blocks = step_base_blocks.clone();
                    needs_content_separator = step_base_needs_sep;
                    iter_thinking.clear();
                    iter_content.clear();
                    pending_calls = None;
                    step_usage_total = None;

                    sink.emit_event(
                        "step_reset",
                        &json!({
                            "thinking": &thinking_buf,
                            "content": &content_buf,
                            "blocks": &blocks,
                            "attempt": attempt,
                            "max_attempts": max_attempts,
                            "delay_ms": delay_ms,
                            "reason": reason,
                            "detail": detail,
                        }),
                        LiveTurnPatch::ResetStep {
                            thinking: &thinking_buf,
                            content: &content_buf,
                            blocks: &blocks,
                        },
                    )
                    .await;

                    if tracker.advance(StageName::WaitingResponse) {
                        send_stage_event(sink, &tracker).await;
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
                }
                LlmStreamEvent::Finished { stopped } => {
                    let tail = inline_sanitizer.flush();
                    emit_content_text_delta(
                        state,
                        sink,
                        &chat_id,
                        &tail,
                        &mut needs_content_separator,
                        &mut content_buf,
                        &mut iter_content,
                        &mut blocks,
                        &turn_tool_attachments,
                        &mut committed_attachment_count,
                        &mut checkpoint_msg_id,
                        &thinking_buf,
                        &mut checkpoint_dirty,
                        &mut last_checkpoint_at,
                    )
                    .await;
                    break StepOutcome::Finished { stopped };
                }
                LlmStreamEvent::Failed(err_msg) => {
                    if crate::api::tasks::is_upstream_filter_error(&err_msg) {
                        // Discard the blocked step's filter stub so it neither remains in the live
                        // stream nor pollutes history on the subsequent Task Recovery turn.
                        inline_sanitizer.clear();
                        materialized_data_urls.clear();
                        let rollback_from =
                            step_base_attachment_len.max(committed_attachment_count);
                        if turn_tool_attachments.len() > rollback_from {
                            let discarded: Vec<PreparedImage> =
                                turn_tool_attachments.drain(rollback_from..).collect();
                            for item in &discarded {
                                image_data_urls.remove(&item.id);
                            }
                            state.attachments.cleanup_pending_and_files(&discarded).await;
                        }
                        thinking_buf.truncate(step_base_thinking_len);
                        content_buf.truncate(step_base_content_len);
                        crate::models::push_turn_retry_block(
                            &mut step_base_blocks,
                            0,
                            None,
                            0,
                            err_msg.clone(),
                            None,
                            false,
                        );
                        blocks = step_base_blocks.clone();
                        iter_thinking.clear();
                        iter_content.clear();
                        pending_calls = None;
                        step_usage_total = None;

                        sink.emit_event(
                            "step_reset",
                            &json!({
                                "thinking": &thinking_buf,
                                "content": &content_buf,
                                "blocks": &blocks,
                                "attempt": 0,
                                "delay_ms": 0,
                                "reason": &err_msg,
                            }),
                            LiveTurnPatch::ResetStep {
                                thinking: &thinking_buf,
                                content: &content_buf,
                                blocks: &blocks,
                            },
                        )
                        .await;
                    } else {
                        let tail = inline_sanitizer.flush();
                        if !tail.is_empty() {
                            if needs_content_separator && !content_buf.is_empty() {
                                content_buf.push_str("\n\n");
                            }
                            content_buf.push_str(&tail);
                            iter_content.push_str(&tail);
                            append_turn_text_block(&mut blocks, false, &tail);
                        }
                    }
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
            }
        };

        // Release the LLM slot immediately after the upstream response completes,
        // before running any tools (Spawn_Subagent, Send_Agent_Message, Powershell, etc.).
        drop(subagent_llm_slot);

        let mut stopped = match step_outcome {
            StepOutcome::Finished { stopped } => stopped,
            StepOutcome::Aborted { error, payload } => {
                return TurnRunResult::Failed {
                    error,
                    terminal_payload: payload,
                };
            }
        };

        let iter_thinking_len = iter_thinking.len();
        if !stopped {
            if let Some(calls) = pending_calls.take().filter(|c| !c.is_empty()) {
                if let Some(usage_total) = step_usage_total {
                    current_context_tokens = usage_total;
                    persist_and_emit_context_usage(state, sink, chat, current_context_tokens).await;
                }

                let iter_content_opt = (!iter_content.is_empty()).then(|| {
                    if expand_generated_images {
                        expand_attachment_urls_to_data_urls(&iter_content, &image_data_urls)
                    } else {
                        iter_content.clone()
                    }
                });
                let iter_thinking_opt = (!provider.base_url.contains("://api.openai.com")
                    && !iter_thinking.is_empty())
                .then_some(iter_thinking);
                llm_messages.push(
                    LlmMessage::assistant_with_tools(iter_content_opt, &calls)
                        .with_reasoning(iter_thinking_opt),
                );
                let tool_outputs_msg_start = llm_messages.len();

                let mut normal_calls: Vec<RawToolCall> = Vec::new();
                let mut compact_calls: Vec<RawToolCall> = Vec::new();
                for call in &calls {
                    if call.name == tools::COMPACT_TOOL_NAME {
                        compact_calls.push(call.clone());
                    } else {
                        normal_calls.push(call.clone());
                    }
                }

                let mut compacted_in_step = false;

                if *cancel_rx.borrow() {
                    stopped = true;
                    push_stopped_tool_blocks(&mut blocks, &calls, active_cwd);
                } else if *steer_rx.borrow() {
                    stopped = true;
                    push_interrupted_tool_blocks(&mut blocks, &calls, active_cwd);
                } else {
                    let mut step_images: Vec<(String, String, String)> = Vec::new();

                    if !normal_calls.is_empty() {
                        let loop_decisions = loop_guard.evaluate_batch(&normal_calls);
                        state.touch_turn_activity(&chat_id);
                        if tracker.advance(StageName::RunningTool) {
                            send_stage_event(sink, &tracker).await;
                        }

                        for call in &normal_calls {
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
                                images: Vec::new(),
                                truncated: None,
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
                        let project_path_owned = project_path.map(Path::to_path_buf);
                        let active_cwd_owned = active_cwd.to_path_buf();

                        let mut join_set = tokio::task::JoinSet::new();
                        let mut task_indices: HashMap<tokio::task::Id, usize> =
                            HashMap::with_capacity(normal_calls.len());
                        let mut ordered_tool_outputs: Vec<Option<String>> =
                            vec![None; normal_calls.len()];
                        let mut ordered_tool_images: Vec<Vec<(MessageImageDto, String, String)>> =
                            (0..normal_calls.len()).map(|_| Vec::new()).collect();
                        let mut recorded_loop_stop = false;

                        for (idx, call) in normal_calls.iter().enumerate() {
                            if let LoopGuardDecision::Stop { count } = loop_decisions[idx] {
                                let stop_output = format_loop_guard_stop(&call.name, count);
                                tracing::warn!(
                                    chat_id = %chat_id,
                                    tool_name = %call.name,
                                    count,
                                    "Loop guard aborted repeated identical tool call"
                                );
                                state.touch_turn_activity(&chat_id);
                                record_tool_result_in_blocks(
                                    &mut blocks,
                                    &call.id,
                                    stop_output.clone(),
                                    true,
                                    0,
                                    Vec::new(),
                                );
                                emit_tool_call_result_sse(
                                    sink,
                                    &call.id,
                                    &stop_output,
                                    true,
                                    0,
                                    &[],
                                )
                                .await;
                                ordered_tool_outputs[idx] = Some(stop_output);
                                recorded_loop_stop = true;
                                continue;
                            }

                            let cancel_rx = cancel_rx.clone();
                            let steer_rx = steer_rx.clone();
                            let state_owned = state.clone();
                            let chat_owned = active_chat.clone();
                            let chat_id_owned = chat_id.clone();
                            let call_owned = call.clone();
                            let project_path_task = project_path_owned.clone();
                            let active_cwd_task = active_cwd_owned.clone();
                            let handle = join_set.spawn(async move {
                                let tool_ctx = ToolContext {
                                    chat_id: chat_id_owned.as_str(),
                                    tool_call_id: call_owned.id.as_str(),
                                    turn_seq: turn_seq_val,
                                    project_id: chat_owned.project_id.as_deref(),
                                    project_path: project_path_task.as_deref(),
                                    default_cwd: active_cwd_task.as_path(),
                                    terminals: &state_owned.terminals,
                                    snapshots: Some(&state_owned.snapshots),
                                    attachments: Some(&state_owned.attachments),
                                    state: Some(&state_owned),
                                    chat: Some(&chat_owned),
                                    cancel_rx,
                                    steer_rx,
                                };
                                (
                                    idx,
                                    tools::execute_tool(
                                        &tool_ctx,
                                        &call_owned.name,
                                        &call_owned.arguments,
                                    )
                                    .await,
                                )
                            });
                            task_indices.insert(handle.id(), idx);
                        }

                        if recorded_loop_stop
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

                        while let Some(joined) = join_set.join_next_with_id().await {
                            let (idx, mut outcome) = match joined {
                                Ok((task_id, (idx, outcome))) => {
                                    task_indices.remove(&task_id);
                                    (idx, outcome)
                                }
                                Err(err) => {
                                    let Some(idx) = task_indices.remove(&err.id()) else {
                                        tracing::error!(error = %err, "Unmapped tool task failure");
                                        continue;
                                    };
                                    tracing::error!(
                                        chat_id = %chat_id,
                                        tool_name = %normal_calls[idx].name,
                                        error = %err,
                                        "Tool execution task failed"
                                    );
                                    (
                                        idx,
                                        tools::ToolOutcome {
                                            output: format!("Tool task failed: {err}"),
                                            is_error: true,
                                            duration_ms: 0,
                                            images: Vec::new(),
                                        },
                                    )
                                }
                            };
                            let call = &normal_calls[idx];
                            if let LoopGuardDecision::Warn { count } = loop_decisions[idx] {
                                outcome
                                    .output
                                    .push_str(&format_loop_guard_warning(&call.name, count));
                            }
                            state.touch_turn_activity(&chat_id);
                            let mut tool_image_dtos: Vec<MessageImageDto> =
                                Vec::with_capacity(outcome.images.len());
                            for att in outcome.images {
                                let dto = att.dto.clone();
                                let source_path = att
                                    .source_path
                                    .or_else(|| {
                                        state
                                            .attachments
                                            .resolve_disk_path(&att.prepared.storage_rel_path)
                                            .ok()
                                    })
                                    .unwrap_or_else(|| att.dto.filename.clone());
                                ordered_tool_images[idx].push((att.dto, att.data_url, source_path));
                                turn_tool_attachments.push(att.prepared);
                                tool_image_dtos.push(dto);
                            }

                            record_tool_result_in_blocks(
                                &mut blocks,
                                &call.id,
                                outcome.output.clone(),
                                outcome.is_error,
                                outcome.duration_ms,
                                tool_image_dtos.clone(),
                            );
                            emit_tool_call_result_sse(
                                sink,
                                &call.id,
                                &outcome.output,
                                outcome.is_error,
                                outcome.duration_ms,
                                &tool_image_dtos,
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

                        for (idx, call) in normal_calls.iter().enumerate() {
                            for (dto, data_url, source_path) in ordered_tool_images[idx].drain(..) {
                                step_images.push((dto.filename, data_url, source_path));
                            }
                            let output = ordered_tool_outputs[idx].take().unwrap_or_default();
                            llm_messages.push(LlmMessage::tool(call.id.clone(), output));
                        }
                        if compact_calls.is_empty() {
                            push_tool_images_message(&mut llm_messages, &step_images, &[]);
                        }
                    }

                    if *cancel_rx.borrow() {
                        stopped = true;
                        push_stopped_tool_blocks(&mut blocks, &compact_calls, active_cwd);
                    } else if *steer_rx.borrow() {
                        stopped = true;
                        push_interrupted_tool_blocks(&mut blocks, &compact_calls, active_cwd);
                    } else if !compact_calls.is_empty() {
                        state.touch_turn_activity(&chat_id);
                        if tracker.advance(StageName::Compacting) {
                            send_stage_event(sink, &tracker).await;
                        }

                        for call in &compact_calls {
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
                                images: Vec::new(),
                                truncated: None,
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

                        let cp_before_compact = match flush_assistant_checkpoint(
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
                        {
                            Ok(cp) => {
                                checkpoint_dirty = false;
                                last_checkpoint_at = std::time::Instant::now();
                                cp
                            }
                            Err(err) => {
                                state.cancel_title_generation(&chat_id);
                                let timings = tracker.finish();
                                let err_str = err.to_string();
                                state
                                    .attachments
                                    .cleanup_pending_and_files(
                                        &turn_tool_attachments[committed_attachment_count..],
                                    )
                                    .await;
                                let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle")
                                    .await;
                                return TurnRunResult::Failed {
                                    terminal_payload: json!({
                                        "message": err_str,
                                        "timings": timings,
                                    }),
                                    error: err_str,
                                };
                            }
                        };
                        let assistant_seq = cp_before_compact
                            .as_ref()
                            .map_or(*current_turn_seq, |m| m.seq);

                        let primary_compact = &compact_calls[0];
                        match extract_compact_focus(&primary_compact.arguments) {
                            Err(arg_err) => {
                                for c in &compact_calls {
                                    record_tool_result_in_blocks(
                                        &mut blocks,
                                        &c.id,
                                        arg_err.clone(),
                                        true,
                                        0,
                                        Vec::new(),
                                    );
                                    emit_tool_call_result_sse(sink, &c.id, &arg_err, true, 0, &[])
                                        .await;
                                    llm_messages.push(LlmMessage::tool(c.id.clone(), arg_err.clone()));
                                }
                                push_tool_images_message(&mut llm_messages, &step_images, &[]);
                                let _ = flush_assistant_checkpoint(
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
                                .await;
                            }
                            Ok(focus) => {
                                let mut active_for_compaction = llm_messages.clone();
                                for c in &compact_calls {
                                    active_for_compaction.push(LlmMessage::tool(
                                        c.id.clone(),
                                        "Compacting active session context into a self-handoff..."
                                            .to_string(),
                                    ));
                                }
                                push_tool_images_message(&mut active_for_compaction, &step_images, &[]);

                                let compact_started = Instant::now();
                                let maybe_compact_slot = if uses_subagent_llm_slot(chat) {
                                    state
                                        .acquire_subagent_slot_for_root(
                                            &chat_id,
                                            root_id,
                                            Some(cancel_rx.clone()),
                                            Some(steer_rx.clone()),
                                        )
                                        .await
                                } else {
                                    None
                                };
                                let comp_result =
                                    if uses_subagent_llm_slot(chat) && maybe_compact_slot.is_none()
                                    {
                                        Ok(compaction::CompactionRunOutput {
                                            thinking: String::new(),
                                            summary: String::new(),
                                            tokens_before: current_context_tokens,
                                            tokens_after: current_context_tokens,
                                            stopped: true,
                                        })
                                    } else {
                                        if maybe_compact_slot.is_some() {
                                            state.touch_turn_activity(&chat_id);
                                        }
                                        let res = compaction::generate_compaction_handoff(
                                            CompactionRunParams {
                                                http: state.http.clone(),
                                                base_url: provider.base_url.clone(),
                                                api_key: provider.api_key.clone(),
                                                model: model.to_string(),
                                                reasoning: chat.reasoning,
                                                session_id: Some(chat_id.clone()),
                                                active_messages: active_for_compaction,
                                                tools_for_token_estimate: Some(tools_schema.clone()),
                                                focus: focus.clone(),
                                            },
                                            llm_cancel_rx.clone(),
                                            |_| {},
                                        )
                                        .await;
                                        drop(maybe_compact_slot);
                                        res
                                    };
                                let compact_dur_ms = compact_started.elapsed().as_millis() as u64;

                                match comp_result {
                                    Ok(comp_out) if comp_out.stopped => {
                                        stopped = true;
                                        let reason = if *cancel_rx.borrow() {
                                            STOPPED_TOOL_RESULT
                                        } else {
                                            INTERRUPTED_TOOL_RESULT
                                        };
                                        for c in &compact_calls {
                                            record_tool_result_in_blocks(
                                                &mut blocks,
                                                &c.id,
                                                reason.to_string(),
                                                true,
                                                compact_dur_ms,
                                                Vec::new(),
                                            );
                                            emit_tool_call_result_sse(
                                                sink,
                                                &c.id,
                                                reason,
                                                true,
                                                compact_dur_ms,
                                                &[],
                                            )
                                            .await;
                                            llm_messages.push(LlmMessage::tool(
                                                c.id.clone(),
                                                reason.to_string(),
                                            ));
                                        }
                                        push_tool_images_message(&mut llm_messages, &step_images, &[]);
                                    }
                                    Err(err_msg) => {
                                        let fail_text =
                                            format!("Context compaction failed: {err_msg}");
                                        for c in &compact_calls {
                                            record_tool_result_in_blocks(
                                                &mut blocks,
                                                &c.id,
                                                fail_text.clone(),
                                                true,
                                                compact_dur_ms,
                                                Vec::new(),
                                            );
                                            emit_tool_call_result_sse(
                                                sink,
                                                &c.id,
                                                &fail_text,
                                                true,
                                                compact_dur_ms,
                                                &[],
                                            )
                                            .await;
                                            llm_messages.push(LlmMessage::tool(
                                                c.id.clone(),
                                                fail_text.clone(),
                                            ));
                                        }
                                        push_tool_images_message(&mut llm_messages, &step_images, &[]);
                                        let _ = flush_assistant_checkpoint(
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
                                        .await;
                                    }
                                    Ok(comp_out) => {
                                        let ok_text = format!(
                                            "Context compacted ({} -> {} tokens).",
                                            comp_out.tokens_before, comp_out.tokens_after
                                        );
                                        for c in &compact_calls {
                                            record_tool_result_in_blocks(
                                                &mut blocks,
                                                &c.id,
                                                ok_text.clone(),
                                                false,
                                                compact_dur_ms,
                                                Vec::new(),
                                            );
                                            emit_tool_call_result_sse(
                                                sink,
                                                &c.id,
                                                &ok_text,
                                                false,
                                                compact_dur_ms,
                                                &[],
                                            )
                                            .await;
                                        }
                                        let after_block_idx = Some(blocks.len());

                                        match db::chats::insert_compaction(
                                            &state.db,
                                            &chat_id,
                                            assistant_seq,
                                            after_block_idx,
                                            &focus,
                                            &comp_out.summary,
                                            comp_out.tokens_before,
                                            comp_out.tokens_after,
                                        )
                                        .await
                                        {
                                            Ok(mut compaction_dto) => {
                                                if let Ok(maybe_cp) = flush_assistant_checkpoint(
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
                                                {
                                                    checkpoint_dirty = false;
                                                    last_checkpoint_at = std::time::Instant::now();
                                                    if let Some(cp) = maybe_cp {
                                                        compaction_dto.after_seq = cp.seq;
                                                    }
                                                }
                                                mid_turn_compacted_seq =
                                                    Some(compaction_dto.after_seq);

                                                let refreshed_prompt_ctx = AgentPromptContext {
                                                    self_chat: Some(&active_chat),
                                                    parent_handle: parent_handle_owned.as_deref(),
                                                    providers: &configured_providers,
                                                    teammates: &swarm_roster,
                                                    external_chats: &external_chats,
                                                };
                                                let system_prompt = llm_messages
                                                    .first()
                                                    .and_then(|m| m.text_content())
                                                    .map(str::to_string)
                                                    .unwrap_or_else(|| {
                                                        tools::build_agent_system_prompt(
                                                            Some(state.config_dir.as_path()),
                                                            project_path,
                                                            active_cwd,
                                                            &refreshed_prompt_ctx,
                                                        )
                                                    });

                                                let mut tail_parts: Vec<String> = Vec::new();
                                                if let Some(active_tail) =
                                                    tools::format_active_agents_tail(
                                                        &refreshed_prompt_ctx,
                                                    )
                                                {
                                                    tail_parts.push(active_tail);
                                                }
                                                if chat.is_root_chat() || chat.is_side_chat {
                                                    if let Some(tasks_tail) =
                                                        crate::api::tasks::format_chat_tasks_prompt_tail(
                                                            &state.db, &chat_id,
                                                        )
                                                        .await
                                                    {
                                                        tail_parts.push(tasks_tail);
                                                    }
                                                }
                                                tail_parts.push(tools::format_context_window_tail(
                                                    comp_out.tokens_after,
                                                ));
                                                let tail_context = tail_parts.join("\n\n");

                                                llm_messages =
                                                    compaction::build_post_compaction_continuation_messages(
                                                        system_prompt,
                                                        &comp_out.summary,
                                                        comp_out.tokens_before,
                                                        comp_out.tokens_after,
                                                        &tail_context,
                                                    );
                                                current_context_tokens = comp_out.tokens_after;
                                                compacted_in_step = true;

                                                sink.emit_event(
                                                    "compacted",
                                                    &SseCompactedPayload {
                                                        compaction: compaction_dto,
                                                        context_tokens: current_context_tokens,
                                                        context_window: chat.context_window(),
                                                    },
                                                    LiveTurnPatch::ContextTokens(
                                                        current_context_tokens,
                                                    ),
                                                )
                                                .await;
                                                persist_and_emit_context_usage(
                                                    state,
                                                    sink,
                                                    chat,
                                                    current_context_tokens,
                                                )
                                                .await;
                                            }
                                            Err(db_err) => {
                                                let db_fail = format!(
                                                    "Failed to save compaction checkpoint: {db_err}"
                                                );
                                                for c in &compact_calls {
                                                    record_tool_result_in_blocks(
                                                        &mut blocks,
                                                        &c.id,
                                                        db_fail.clone(),
                                                        true,
                                                        compact_dur_ms,
                                                        Vec::new(),
                                                    );
                                                    emit_tool_call_result_sse(
                                                        sink,
                                                        &c.id,
                                                        &db_fail,
                                                        true,
                                                        compact_dur_ms,
                                                        &[],
                                                    )
                                                    .await;
                                                    llm_messages.push(LlmMessage::tool(
                                                        c.id.clone(),
                                                        db_fail.clone(),
                                                    ));
                                                }
                                                push_tool_images_message(
                                                    &mut llm_messages,
                                                    &step_images,
                                                    &[],
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if *cancel_rx.borrow() || *steer_rx.borrow() {
                        stopped = true;
                    }
                }

                needs_content_separator = true;

                if !stopped {
                    let queued = state.take_pending_wakeups(&chat_id);
                    let had_wakeups = !queued.is_empty();
                    if had_wakeups {
                        // External wakeups (subagent/terminal/timer) delivered mid-turn must clear
                        // any active Manage_Tasks(wait) state so the turn does not end stuck in
                        // Waiting unless the agent explicitly re-arms wait on a subsequent step.
                        if queued.iter().any(|item| {
                            !matches!(
                                item,
                                WakeupNotice::TaskVerification(_) | WakeupNotice::FilterRecovery(_)
                            )
                        }) {
                            let _ =
                                crate::api::tasks::resume_tasks_from_waiting(state, &chat_id).await;
                        }
                        let mid_agent_notices: Vec<AgentInboxNotice> = queued
                            .iter()
                            .filter_map(|item| match item {
                                WakeupNotice::Agent(a) => Some(a.clone()),
                                WakeupNotice::Terminal(_)
                                | WakeupNotice::Timer(_)
                                | WakeupNotice::TaskVerification(_)
                                | WakeupNotice::FilterRecovery(_) => None,
                            })
                            .collect();
                        state.attach_agent_notices_to_turn(&chat_id, &mid_agent_notices);

                        state
                            .snapshots
                            .finalize_or_refresh_turn_snapshot(&chat_id, *current_turn_seq)
                            .await;
                        let mut refreshed = HashSet::new();
                        let mut refreshed_tools = HashSet::new();
                        refreshed.insert(*current_turn_seq);
                        for item in &queued {
                            if let WakeupNotice::Terminal(notice) = item {
                                if refreshed.insert(notice.turn_seq) {
                                    state
                                        .snapshots
                                        .finalize_or_refresh_turn_snapshot(&chat_id, notice.turn_seq)
                                        .await;
                                }
                                if let Some(tid) = notice.tool_call_id.as_deref() {
                                    if refreshed_tools.insert(tid.to_string()) {
                                        state.snapshots.finalize_tool_snapshot(&chat_id, tid).await;
                                    }
                                }
                            }
                        }

                        for item in queued {
                            let (wakeup_text, wakeup_src, _explicit_origin) = match item {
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
                                WakeupNotice::Timer(notice) => (
                                    format_timer_wakeup_text(&notice),
                                    notice.timer_id,
                                    None,
                                ),
                                WakeupNotice::TaskVerification(notice) => (
                                    format_task_verification_wakeup_text(&notice),
                                    task_wakeup_source(&notice),
                                    None,
                                ),
                                WakeupNotice::FilterRecovery(notice) => (
                                    format_filter_recovery_wakeup_text(&notice),
                                    filter_recovery_wakeup_source(&notice),
                                    None,
                                ),
                            };
                            blocks.push(TurnBlock::Wakeup {
                                wakeup_source: wakeup_src.clone(),
                                content: wakeup_text.clone(),
                            });
                            checkpoint_dirty = true;
                            sink.emit_event(
                                "wakeup_block",
                                &json!({
                                    "wakeup_source": wakeup_src,
                                    "content": wakeup_text,
                                }),
                                LiveTurnPatch::WakeupBlock {
                                    wakeup_source: &wakeup_src,
                                    content: &wakeup_text,
                                },
                            )
                            .await;
                            if llm_messages.last().is_some_and(|m| m.role == "user") {
                                llm_messages.push(LlmMessage::assistant(
                                    compaction::COMPACT_HANDOFF_ACK.to_string(),
                                ));
                            }
                            llm_messages.push(LlmMessage::user(wakeup_text));
                        }
                    }

                    if !compacted_in_step {
                        current_context_tokens = if let Some(usage_total) = step_usage_total {
                            let added = client::estimate_llm_context_tokens(
                                &llm_messages[tool_outputs_msg_start..],
                                None,
                            );
                            usage_total.saturating_add(added)
                        } else {
                            client::estimate_llm_context_tokens(&llm_messages, Some(&tools_schema))
                        };

                        let inline_meter = tools::format_inline_context_meter(current_context_tokens);
                        if let Some(last_tool_msg) =
                            llm_messages.iter_mut().rev().find(|m| m.role == "tool")
                        {
                            last_tool_msg.append_text_suffix(&inline_meter);
                        }
                        persist_and_emit_context_usage(state, sink, chat, current_context_tokens)
                            .await;
                    } else if had_wakeups {
                        current_context_tokens =
                            client::estimate_llm_context_tokens(&llm_messages, Some(&tools_schema));
                        persist_and_emit_context_usage(state, sink, chat, current_context_tokens)
                            .await;
                    }

                    if !compacted_in_step
                        && !auto_compact_failed_in_turn
                        && current_context_tokens >= AUTO_COMPACT_HARD_LIMIT_TOKENS
                    {
                        if tracker.advance(StageName::Compacting) {
                            send_stage_event(sink, &tracker).await;
                        }

                        let cp_before_auto = match flush_assistant_checkpoint(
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
                        {
                            Ok(cp) => {
                                checkpoint_dirty = false;
                                last_checkpoint_at = std::time::Instant::now();
                                Some(cp)
                            }
                            Err(err) => {
                                tracing::warn!(
                                    chat_id = %chat_id,
                                    error = %err,
                                    "Failed to flush assistant checkpoint before mid-turn emergency compaction"
                                );
                                auto_compact_failed_in_turn = true;
                                None
                            }
                        };

                        if let Some(cp_before_compact) = cp_before_auto {
                            let assistant_seq = cp_before_compact
                                .as_ref()
                                .map_or(*current_turn_seq, |m| m.seq);
                            let covering_up_to_seq = (*current_turn_seq).max(assistant_seq);
                            let after_block_idx = if covering_up_to_seq == assistant_seq {
                                Some(blocks.len())
                            } else {
                                None
                            };
                            let auto_focus = "Automatic emergency compaction triggered at 312,000 tokens. Preserve all active task context, file paths, findings, live resources, and immediate next steps.".to_string();
                            let maybe_compact_slot = if uses_subagent_llm_slot(chat) {
                                state
                                    .acquire_subagent_slot_for_root(
                                        &chat_id,
                                        root_id,
                                        Some(cancel_rx.clone()),
                                        Some(steer_rx.clone()),
                                    )
                                    .await
                            } else {
                                None
                            };
                            let comp_result =
                                if uses_subagent_llm_slot(chat) && maybe_compact_slot.is_none() {
                                    Ok(compaction::CompactionRunOutput {
                                        thinking: String::new(),
                                        summary: String::new(),
                                        tokens_before: current_context_tokens,
                                        tokens_after: current_context_tokens,
                                        stopped: true,
                                    })
                                } else {
                                    if maybe_compact_slot.is_some() {
                                        state.touch_turn_activity(&chat_id);
                                    }
                                    let res = compaction::generate_compaction_handoff(
                                        CompactionRunParams {
                                            http: state.http.clone(),
                                            base_url: provider.base_url.clone(),
                                            api_key: provider.api_key.clone(),
                                            model: model.to_string(),
                                            reasoning: chat.reasoning,
                                            session_id: Some(chat_id.clone()),
                                            active_messages: llm_messages.clone(),
                                            tools_for_token_estimate: Some(tools_schema.clone()),
                                            focus: auto_focus.clone(),
                                        },
                                        llm_cancel_rx.clone(),
                                        |_| {},
                                    )
                                    .await;
                                    drop(maybe_compact_slot);
                                    res
                                };

                            match comp_result {
                                Ok(comp_out) if comp_out.stopped => {
                                    stopped = true;
                                }
                                Err(err_msg) => {
                                    tracing::warn!(
                                        chat_id = %chat_id,
                                        error = %err_msg,
                                        "Mid-turn emergency auto-compaction failed; continuing turn without compaction"
                                    );
                                    auto_compact_failed_in_turn = true;
                                }
                                Ok(comp_out) => {
                                    if comp_out.tokens_after >= AUTO_COMPACT_HARD_LIMIT_TOKENS {
                                        auto_compact_failed_in_turn = true;
                                    }
                                    match db::chats::insert_compaction(
                                        &state.db,
                                        &chat_id,
                                        covering_up_to_seq,
                                        after_block_idx,
                                        &auto_focus,
                                        &comp_out.summary,
                                        comp_out.tokens_before,
                                        comp_out.tokens_after,
                                    )
                                    .await
                                    {
                                        Ok(mut compaction_dto) => {
                                            if after_block_idx.is_some() {
                                                if let Ok(maybe_cp) = flush_assistant_checkpoint(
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
                                                {
                                                    checkpoint_dirty = false;
                                                    last_checkpoint_at = std::time::Instant::now();
                                                    if let Some(cp) = maybe_cp {
                                                        compaction_dto.after_seq = cp.seq;
                                                    }
                                                }
                                                mid_turn_compacted_seq =
                                                    Some(compaction_dto.after_seq);
                                            }

                                            let refreshed_prompt_ctx = AgentPromptContext {
                                                self_chat: Some(&active_chat),
                                                parent_handle: parent_handle_owned.as_deref(),
                                                providers: &configured_providers,
                                                teammates: &swarm_roster,
                                                external_chats: &external_chats,
                                            };
                                            let system_prompt = llm_messages
                                                .first()
                                                .and_then(|m| m.text_content())
                                                .map(str::to_string)
                                                .unwrap_or_else(|| {
                                                    tools::build_agent_system_prompt(
                                                        Some(state.config_dir.as_path()),
                                                        project_path,
                                                        active_cwd,
                                                        &refreshed_prompt_ctx,
                                                    )
                                                });

                                            let mut tail_parts: Vec<String> = Vec::new();
                                            if let Some(active_tail) =
                                                tools::format_active_agents_tail(
                                                    &refreshed_prompt_ctx,
                                                )
                                            {
                                                tail_parts.push(active_tail);
                                            }
                                            if chat.is_root_chat() || chat.is_side_chat {
                                                if let Some(tasks_tail) =
                                                    crate::api::tasks::format_chat_tasks_prompt_tail(
                                                        &state.db, &chat_id,
                                                    )
                                                    .await
                                                {
                                                    tail_parts.push(tasks_tail);
                                                }
                                            }
                                            tail_parts.push(tools::format_context_window_tail(
                                                comp_out.tokens_after,
                                            ));
                                            let tail_context = tail_parts.join("\n\n");

                                            llm_messages =
                                                compaction::build_post_compaction_continuation_messages(
                                                    system_prompt,
                                                    &comp_out.summary,
                                                    comp_out.tokens_before,
                                                    comp_out.tokens_after,
                                                    &tail_context,
                                                );
                                            current_context_tokens = comp_out.tokens_after;
                                            needs_content_separator = true;

                                            sink.emit_event(
                                                "compacted",
                                                &SseCompactedPayload {
                                                    compaction: compaction_dto,
                                                    context_tokens: current_context_tokens,
                                                    context_window: chat.context_window(),
                                                },
                                                LiveTurnPatch::ContextTokens(
                                                    current_context_tokens,
                                                ),
                                            )
                                            .await;
                                            persist_and_emit_context_usage(
                                                state,
                                                sink,
                                                chat,
                                                current_context_tokens,
                                            )
                                            .await;
                                        }
                                        Err(db_err) => {
                                            tracing::warn!(
                                                chat_id = %chat_id,
                                                error = %db_err,
                                                "Failed to save mid-turn emergency compaction checkpoint"
                                            );
                                            auto_compact_failed_in_turn = true;
                                        }
                                    }
                                }
                            }
                        }
                    }

                    if !stopped {
                        if tracker.advance(StageName::BuildingPrompt) {
                            send_stage_event(sink, &tracker).await;
                        }
                        continue;
                    }
                }
            } else {
                current_context_tokens = if let Some(usage_total) = step_usage_total {
                    usage_total
                } else {
                    client::estimate_llm_context_tokens(&llm_messages, Some(&tools_schema))
                        .saturating_add(client::estimate_text_tokens(&iter_thinking))
                        .saturating_add(client::estimate_text_tokens(&iter_content))
                };
                persist_and_emit_context_usage(state, sink, chat, current_context_tokens).await;
            }
        } else {
            current_context_tokens = if let Some(usage_total) = step_usage_total {
                usage_total
            } else {
                client::estimate_llm_context_tokens(&llm_messages, Some(&tools_schema))
                    .saturating_add(client::estimate_text_tokens(&iter_thinking))
                    .saturating_add(client::estimate_text_tokens(&iter_content))
            };
            persist_and_emit_context_usage(state, sink, chat, current_context_tokens).await;
        }

        if !stopped && iter_content.trim().is_empty() {
            state.cancel_title_generation(&chat_id);
            let timings = tracker.finish();
            let err_msg = if iter_thinking_len > 0 {
                "Model ended turn after thinking without response text or tool calls".to_string()
            } else {
                "Model returned an empty response".to_string()
            };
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
            if !permit.has_waiting_handoff() {
                if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "idle").await {
                    tracing::error!(chat_id = %chat_id, error = %err, "Failed to reset chat status");
                }
            }
            tracing::error!(
                chat_id = %chat_id,
                model = %model,
                total_ms = timings.total_ms,
                iter_thinking_len = iter_thinking_len,
                prior_blocks = blocks.len(),
                error = %err_msg,
                "Model ended turn without final response text or tool calls"
            );
            return TurnRunResult::Failed {
                terminal_payload: json!({
                    "message": err_msg,
                    "timings": timings,
                    "saved_message": saved_message,
                }),
                error: err_msg,
            };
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
        let mut saved_message =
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
                    Ok(Some(msg)) => {
                        if mid_turn_compacted_seq.is_some_and(|prev_seq| msg.seq != prev_seq) {
                            if let Ok(compactions) =
                                db::chats::list_compactions(&state.db, &chat_id).await
                            {
                                for comp in compactions
                                    .into_iter()
                                    .filter(|c| c.after_seq == msg.seq && c.after_block_idx.is_some())
                                {
                                    sink.emit_event(
                                        "compacted",
                                        &SseCompactedPayload {
                                            compaction: comp,
                                            context_tokens: current_context_tokens,
                                            context_window: chat.context_window(),
                                        },
                                        LiveTurnPatch::ContextTokens(current_context_tokens),
                                    )
                                    .await;
                                }
                            }
                        }
                        Some(msg)
                    }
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

        if let Some(ref mut msg) = saved_message {
            if let Ok(changes) =
                db::file_changes::list_for_turn(&state.db, &chat_id, *current_turn_seq).await
            {
                msg.file_changes = changes;
            }
        }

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
            stopped: stopped || hard_stopped,
            content: content_buf,
            terminal_payload: json!({
                "message": saved_message,
                "timings": timings,
                "stopped": stopped || hard_stopped,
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
            file_changes: Vec::new(),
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
            images: Vec::new(),
            truncated: None,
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
                        images: Vec::new(),
                        truncated: None,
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
                        images: Vec::new(),
                        truncated: None,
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
                        images: Vec::new(),
                        truncated: None,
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
                        images: Vec::new(),
                        truncated: None,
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
            tool_call_id: None,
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
    fn format_timer_wakeup_text_includes_required_fields() {
        let notice = ScheduledWakeupNotice {
            timer_id: "tmr-abcd1234".to_string(),
            chat_id: "chat-1".to_string(),
            turn_seq: 3,
            delay_secs: 60,
            reason: "Bump FunPay lots".to_string(),
        };
        let text = format_timer_wakeup_text(&notice);
        assert_eq!(
            text,
            "[Scheduled Wakeup]\nTimer ID: tmr-abcd1234\nDelay: 60s\nReason: Bump FunPay lots"
        );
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
            images: Vec::new(),
            truncated: None,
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
            access_mode: crate::models::AccessMode::default(),
            status: "generating".to_string(),
            root_chat_id: Some("root-1".to_string()),
            parent_chat_id: Some("root-1".to_string()),
            agent_name: Some("scout".to_string()),
            agent_role: "Inspect files".to_string(),
            read_only: true,
            can_spawn: false,
            can_create_chat: false,
            include_rules: false,
            rule_profile: None,
            rule_overrides: None,
            allowed_tools: None,
            denied_tools: None,
            enabled_mcp_servers: Vec::new(),
            spawned_on_root_seq: Some(1),
            spawned_on_tool_call_id: None,
            is_side_chat: false,
            auto_delete_on_finish: false,
            no_tools: false,
            context_tokens: 0,
            pinned_at: None,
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

        let (out, estimated_tokens) = build_llm_messages_with_context(
            vec![
                msg("user", "first prompt", Vec::new()),
                assistant_reply,
                second_user,
            ],
            None,
            None,
            Some(cwd),
            cwd,
            &HashMap::new(),
            &HashMap::new(),
            &agent_ctx,
            None,
            true,
            false,
        );

        assert!(estimated_tokens > 0);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].role, "system");
        assert!(!out[0]
            .text_content()
            .unwrap_or_default()
            .contains("<active_agents>"));
        assert!(!out[0]
            .text_content()
            .unwrap_or_default()
            .contains("Current context window:"));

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
        assert!(tail_text.contains("<context_window>"));
    }

    #[test]
    fn build_llm_messages_with_compaction_after_full_message_truncates_and_preserves_role_alternation() {
        let cwd = Path::new("C:\\work\\proj");
        let mut snap_user = msg("user", "ancient side-chat snapshot", Vec::new());
        snap_user.seq = 0;
        let mut m1 = msg("user", "turn 1 user", Vec::new());
        m1.seq = 1;
        let mut m2 = msg("assistant", "turn 1 assistant", Vec::new());
        m2.seq = 2;
        let mut m3 = msg("user", "turn 2 user after compact", Vec::new());
        m3.seq = 3;

        let comp = CompactionDto {
            id: "comp-1".to_string(),
            chat_id: String::new(),
            after_seq: 2,
            after_block_idx: None,
            focus: "keep architecture".to_string(),
            summary: "## 1. Mission, Persona & Explicit User Rules\nShip clean code.".to_string(),
            tokens_before: 120_000,
            tokens_after: 5_000,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        let (out, estimated_tokens) = build_llm_messages_with_context(
            vec![snap_user, m1, m2, m3],
            Some(&comp),
            None,
            Some(cwd),
            cwd,
            &HashMap::new(),
            &HashMap::new(),
            &AgentPromptContext::default(),
            None,
            true,
            false,
        );

        assert!(estimated_tokens > 0);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].role, "system");

        assert_eq!(out[1].role, "user");
        let handoff_text = out[1].text_content().unwrap_or_default();
        assert!(handoff_text.starts_with("<context_compacted>"));
        assert!(handoff_text.contains("Ship clean code."));
        assert!(!handoff_text.contains("turn 1 user"));
        assert!(!handoff_text.contains("ancient side-chat snapshot"));
        assert!(!handoff_text.contains("<context_window>"));

        assert_eq!(out[2].role, "assistant");
        assert_eq!(out[2].text_content(), Some(compaction::COMPACT_HANDOFF_ACK));

        assert_eq!(out[3].role, "user");
        let latest_user_text = out[3].text_content().unwrap_or_default();
        assert!(latest_user_text.starts_with("turn 2 user after compact"));
        assert!(latest_user_text.contains("<context_window>"));
    }

    #[test]
    fn build_llm_messages_with_compaction_after_block_idx_slices_mid_turn_blocks_and_handles_boundary() {
        let cwd = Path::new("C:\\work\\proj");
        let mut m1 = msg("user", "initial heavy task", Vec::new());
        m1.seq = 1;

        let mut m2 = msg(
            "assistant",
            "Before compact\n\nAfter compact done",
            vec![
                TurnBlock::Content {
                    content: "Before compact".to_string(),
                },
                TurnBlock::ToolCall {
                    id: "call_read".to_string(),
                    name: "Read_File".to_string(),
                    summary: "big.log".to_string(),
                    arguments: "{\"path\":\"big.log\"}".to_string(),
                    extra_content: None,
                    result: Some("huge log".to_string()),
                    is_error: false,
                    duration_ms: Some(10),
                    image: None,
                    images: Vec::new(),
                    truncated: None,
                },
                TurnBlock::ToolCall {
                    id: "call_compact".to_string(),
                    name: "Compact".to_string(),
                    summary: "Compact".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                    result: Some("Context compacted".to_string()),
                    is_error: false,
                    duration_ms: Some(100),
                    image: None,
                    images: Vec::new(),
                    truncated: None,
                },
                TurnBlock::ToolCall {
                    id: "call_after".to_string(),
                    name: "Powershell".to_string(),
                    summary: "cargo test".to_string(),
                    arguments: "{\"command\":\"cargo test\"}".to_string(),
                    extra_content: None,
                    result: Some("ok".to_string()),
                    is_error: false,
                    duration_ms: Some(50),
                    image: None,
                    images: Vec::new(),
                    truncated: None,
                },
                TurnBlock::Content {
                    content: "After compact done".to_string(),
                },
            ],
        );
        m2.seq = 2;

        let mut m3 = msg("user", "next user question", Vec::new());
        m3.seq = 3;

        let comp_mid = CompactionDto {
            id: "comp-mid".to_string(),
            chat_id: String::new(),
            after_seq: 2,
            after_block_idx: Some(3),
            focus: String::new(),
            summary: "Mid-turn handoff state".to_string(),
            tokens_before: 180_000,
            tokens_after: 7_000,
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };

        let (out_mid, _) = build_llm_messages_with_context(
            vec![m1.clone(), m2.clone(), m3.clone()],
            Some(&comp_mid),
            None,
            Some(cwd),
            cwd,
            &HashMap::new(),
            &HashMap::new(),
            &AgentPromptContext::default(),
            None,
            false,
            false,
        );

        assert_eq!(out_mid.len(), 6);
        assert_eq!(out_mid[0].role, "system");
        assert_eq!(out_mid[1].role, "user");
        assert!(out_mid[1]
            .text_content()
            .unwrap_or_default()
            .contains("Mid-turn handoff state"));
        assert_eq!(out_mid[2].role, "assistant");
        assert_eq!(out_mid[2].text_content(), None);
        let kept_calls = out_mid[2].tool_calls.as_ref().expect("kept tool calls");
        assert_eq!(kept_calls.len(), 1);
        assert_eq!(kept_calls[0]["id"], "call_after");
        assert_eq!(out_mid[3].role, "tool");
        assert_eq!(out_mid[3].tool_call_id.as_deref(), Some("call_after"));
        assert_eq!(out_mid[3].text_content(), Some("ok"));
        assert_eq!(out_mid[4].role, "assistant");
        assert_eq!(out_mid[4].text_content(), Some("After compact done"));
        assert_eq!(out_mid[5].role, "user");
        assert_eq!(out_mid[5].text_content(), Some("next user question"));

        let comp_end = CompactionDto {
            after_block_idx: Some(5),
            ..comp_mid
        };
        let (out_end, _) = build_llm_messages_with_context(
            vec![m1, m2, m3],
            Some(&comp_end),
            None,
            Some(cwd),
            cwd,
            &HashMap::new(),
            &HashMap::new(),
            &AgentPromptContext::default(),
            None,
            false,
            false,
        );
        assert_eq!(out_end.len(), 4);
        assert_eq!(out_end[0].role, "system");
        assert_eq!(out_end[1].role, "user");
        assert_eq!(out_end[2].role, "assistant");
        assert_eq!(out_end[2].text_content(), Some(compaction::COMPACT_HANDOFF_ACK));
        assert_eq!(out_end[3].role, "user");
        assert_eq!(out_end[3].text_content(), Some("next user question"));
    }

    #[test]
    fn build_assistant_turn_llm_messages_preserves_mid_turn_wakeup_chronology() {
        let msg = MessageDto {
            id: "a1".to_string(),
            chat_id: "c1".to_string(),
            seq: 2,
            role: "assistant".to_string(),
            thinking: "first thought\nsecond thought".to_string(),
            content: "Final reply after wakeup".to_string(),
            segments: Vec::new(),
            blocks: vec![
                TurnBlock::Thinking {
                    content: "first thought".to_string(),
                },
                TurnBlock::ToolCall {
                    id: "call_1".to_string(),
                    name: "Read_File".to_string(),
                    summary: "foo.rs".to_string(),
                    arguments: "{}".to_string(),
                    extra_content: None,
                    result: Some("file contents".to_string()),
                    is_error: false,
                    duration_ms: Some(12),
                    image: None,
                    images: Vec::new(),
                    truncated: None,
                },
                TurnBlock::Wakeup {
                    wakeup_source: "agent:worker".to_string(),
                    content: "[Agent Message from @worker]\nMessage:\ndone!".to_string(),
                },
                TurnBlock::Thinking {
                    content: "second thought".to_string(),
                },
                TurnBlock::Content {
                    content: "Final reply after wakeup".to_string(),
                },
            ],
            images: Vec::new(),
            wakeup_source: None,
            origin_root_seq: None,
            timings: None,
            stopped: false,
            file_changes: Vec::new(),
            created_at: String::new(),
        };

        let out = build_assistant_turn_llm_messages(msg, &HashMap::new(), &HashMap::new(), false);
        assert_eq!(out.len(), 4);
        assert_eq!(out[0].role, "assistant");
        assert!(out[0].tool_calls.is_some());
        assert_eq!(out[1].role, "tool");
        assert_eq!(out[2].role, "user");
        assert!(out[2]
            .text_content()
            .unwrap_or("")
            .contains("@worker"));
        assert_eq!(out[3].role, "assistant");
        assert_eq!(out[3].text_content(), Some("Final reply after wakeup"));
    }

    #[tokio::test]
    async fn inline_image_sanitizer_replaces_single_and_multi_chunk_data_urls() {
        use base64::Engine as _;

        let root = std::env::temp_dir().join(format!("h2k_inline_img_test_{}", uuid::Uuid::new_v4()));
        let db_path = root.join("test.db");
        let att_dir = root.join("attachments");
        let pool = crate::db::init_pool(&db_path).await.expect("init pool");
        let store = crate::attachments::AttachmentStore::new(pool.clone(), att_dir.clone());
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"png-image-payload");

        async fn run_chunks(
            store: &crate::attachments::AttachmentStore,
            chat_id: &str,
            chunks: &[&str],
        ) -> (String, Vec<PreparedImage>) {
            let mut sanitizer = InlineImageSanitizer::default();
            let mut out = String::new();
            let mut saved = Vec::new();
            for chunk in chunks {
                for seg in sanitizer.push(chunk) {
                    match seg {
                        SanitizedSegment::Text(t) => out.push_str(&t),
                        SanitizedSegment::DataImage { alt, data_url } => {
                            let (prep, url) = store
                                .save_data_url_image(chat_id, &data_url, saved.len())
                                .await
                                .expect("save data url image");
                            saved.push(prep);
                            out.push_str(&format!("![{alt}]({url})"));
                        }
                    }
                }
            }
            out.push_str(&sanitizer.flush());
            (out, saved)
        }

        // Single-chunk inline markdown data URL (like AGYtoAPI)
        let single_chunk = format!("Look:\n![image](data:image/png;base64,{b64})\nDone!");
        let (single_out, single_saved) = run_chunks(&store, "chat-single", &[&single_chunk]).await;
        assert_eq!(single_saved.len(), 1);
        let expected_single_url =
            crate::attachments::AttachmentStore::attachment_url(&single_saved[0].id);
        assert_eq!(
            single_out,
            format!("Look:\n![image]({expected_single_url})\nDone!")
        );

        // Multi-chunk split across ![alt](data:image/png;base64,...) boundaries
        let mid = b64.len() / 2;
        let c1 = "Here is ![gen";
        let c2 = " pic](data:ima";
        let c3 = format!("ge/png;base64,{}", &b64[..mid]);
        let c4 = format!("{}) and ![ok](https://example.com/a.png)!", &b64[mid..]);
        let (multi_out, multi_saved) =
            run_chunks(&store, "chat-multi", &[c1, c2, &c3, &c4]).await;
        assert_eq!(multi_saved.len(), 1);
        let expected_multi_url =
            crate::attachments::AttachmentStore::attachment_url(&multi_saved[0].id);
        assert_eq!(
            multi_out,
            format!("Here is ![gen pic]({expected_multi_url}) and ![ok](https://example.com/a.png)!")
        );

        store.cleanup_pending_and_files(&single_saved).await;
        store.cleanup_pending_and_files(&multi_saved).await;
        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_assistant_turn_llm_messages_expands_attachment_urls_only_for_image_models() {
        let mut image_data_urls = HashMap::new();
        image_data_urls.insert(
            "att-123".to_string(),
            "data:image/png;base64,QUJD".to_string(),
        );

        let message = msg(
            "assistant",
            "Here is the render:\n![Generated image](/api/attachments/att-123)",
            Vec::new(),
        );

        // Regular model keeps compact /api/attachments/<id>
        let regular_out = build_assistant_turn_llm_messages(
            message.clone(),
            &image_data_urls,
            &HashMap::new(),
            is_image_generation_model("gemini-4-hydrogen-xhigh"),
        );
        assert_eq!(regular_out.len(), 1);
        assert_eq!(
            regular_out[0].text_content(),
            Some("Here is the render:\n![Generated image](/api/attachments/att-123)")
        );

        // Image generation model expands /api/attachments/<id> back to data:image/...
        let image_gen_out = build_assistant_turn_llm_messages(
            message,
            &image_data_urls,
            &HashMap::new(),
            is_image_generation_model("gemini-3.1-flash-image"),
        );
        assert_eq!(image_gen_out.len(), 1);
        assert_eq!(
            image_gen_out[0].text_content(),
            Some("Here is the render:\n![Generated image](data:image/png;base64,QUJD)")
        );
    }

    #[test]
    fn build_llm_messages_caps_inline_media_to_last_ten_and_keeps_paths_for_older_ones() {
        let cwd = Path::new("C:\\work\\proj");
        let mut history = Vec::new();
        let mut attachment_meta = HashMap::new();
        let mut all_data_urls = HashMap::new();

        // 2 old user uploads (seq 1, 2)
        for i in 1..=2 {
            let id = format!("user-att-{i}");
            let disk_path = format!("C:\\data\\attachments\\chat\\{id}.png");
            let url = format!("data:image/png;base64,USER{i}");
            attachment_meta.insert(
                id.clone(),
                AttachmentMediaMeta {
                    disk_path,
                    estimated_data_url_bytes: url.len(),
                },
            );
            all_data_urls.insert(id.clone(), url);
            let mut u = msg("user", &format!("Upload {i}"), Vec::new());
            u.seq = i as i64;
            u.images = vec![MessageImageDto {
                id,
                filename: format!("upload_{i}.png"),
                mime_type: "image/png".to_string(),
                url: format!("/api/attachments/user-att-{i}"),
            }];
            history.push(u);
        }

        // 12 View_Media calls across assistant turn (seq 3): first 2 should become path refs, last 10 stay inline
        let mut blocks = Vec::new();
        for i in 1..=12 {
            let id = format!("tool-att-{i}");
            let orig_path = format!("C:\\work\\proj\\renders\\shot_{i}.png");
            let url = format!("data:image/png;base64,TOOL{i}");
            attachment_meta.insert(
                id.clone(),
                AttachmentMediaMeta {
                    disk_path: format!("C:\\data\\attachments\\chat\\{id}.png"),
                    estimated_data_url_bytes: url.len(),
                },
            );
            all_data_urls.insert(id.clone(), url);
            blocks.push(TurnBlock::ToolCall {
                id: format!("call_{i}"),
                name: "View_Media".to_string(),
                summary: format!("shot_{i}.png"),
                arguments: format!(r#"{{"path":"{}"}}"#, orig_path.replace('\\', "\\\\")),
                extra_content: None,
                result: Some(format!(
                    "Loaded image: {orig_path} (image/png, 1920x1080, 500000 bytes). Visual content is attached below."
                )),
                is_error: false,
                duration_ms: Some(4),
                image: Some(Box::new(MessageImageDto {
                    id,
                    filename: format!("shot_{i}.png"),
                    mime_type: "image/png".to_string(),
                    url: format!("/api/attachments/tool-att-{i}"),
                })),
                images: Vec::new(),
                truncated: None,
            });
        }
        blocks.push(TurnBlock::Content {
            content: "Reviewed all 12 shots.".to_string(),
        });
        let mut assistant = msg("assistant", "Reviewed all 12 shots.", blocks);
        assistant.seq = 3;
        history.push(assistant);

        let active_ids = collect_recent_active_attachment_ids(
            &history,
            None,
            false,
            &attachment_meta,
            client::MAX_ACTIVE_MEDIA_ATTACHMENTS,
            client::MAX_ACTIVE_MEDIA_BYTES,
        );
        assert_eq!(active_ids.len(), 10);
        assert!(!active_ids.contains("user-att-1"));
        assert!(!active_ids.contains("user-att-2"));
        assert!(!active_ids.contains("tool-att-1"));
        assert!(!active_ids.contains("tool-att-2"));
        for i in 3..=12 {
            assert!(active_ids.contains(&format!("tool-att-{i}")));
        }

        let lazy_data_urls: HashMap<String, String> = all_data_urls
            .into_iter()
            .filter(|(k, _)| active_ids.contains(k))
            .collect();

        let (out, _) = build_llm_messages_with_context(
            history,
            None,
            None,
            Some(cwd),
            cwd,
            &lazy_data_urls,
            &attachment_meta,
            &AgentPromptContext::default(),
            None,
            false,
            false,
        );

        let serialized = serde_json::to_string(&out).expect("serialize messages");
        let inline_count = serialized.matches(r#""type":"image_url""#).count();
        assert_eq!(inline_count, 10);

        // Old user uploads replaced with disk paths
        assert!(serialized.contains("user-att-1.png"));
        assert!(serialized.contains("user-att-2.png"));
        assert!(!serialized.contains("data:image/png;base64,USER1"));
        assert!(!serialized.contains("data:image/png;base64,USER2"));

        // Old View_Media calls replaced with their original project file paths
        assert!(serialized.contains("shot_1.png"));
        assert!(serialized.contains("shot_2.png"));
        assert!(!serialized.contains("data:image/png;base64,TOOL1\""));
        assert!(!serialized.contains("data:image/png;base64,TOOL2\""));

        // Latest 10 View_Media calls kept inline
        for i in 3..=12 {
            assert!(serialized.contains(&format!("data:image/png;base64,TOOL{i}\"")));
        }
    }

    #[test]
    fn collect_recent_active_attachment_ids_and_builder_enforce_24mib_base64_budget() {
        let cwd = Path::new("C:\\proj");
        let mut history = Vec::new();
        let mut attachment_meta = HashMap::new();
        let mut all_data_urls = HashMap::new();

        let items = [
            (
                "att-mp4",
                "forest_showcase_voiced.mp4",
                "video/mp4",
                "C:\\proj\\forest_showcase_voiced.mp4",
                17_033_086_usize,
                "data:video/mp4;base64,MP4DATA",
            ),
            (
                "att-wav1",
                "audio_svg_master.wav",
                "audio/wav",
                "C:\\proj\\audio_svg_master.wav",
                10_692_394_usize,
                "data:audio/wav;base64,WAV1DATA",
            ),
            (
                "att-wav2",
                "audio_3d_master.wav",
                "audio/wav",
                "C:\\proj\\audio_3d_master.wav",
                7_787_646_usize,
                "data:audio/wav;base64,WAV2DATA",
            ),
            (
                "att-huge",
                "tiktok_3d_mariana.mp4",
                "video/mp4",
                "C:\\proj\\tiktok_3d_mariana.mp4",
                48_512_598_usize,
                "data:video/mp4;base64,HUGEMP4",
            ),
        ];

        for (idx, (id, fname, mime, orig_path, est_size, sample_url)) in items.iter().enumerate() {
            attachment_meta.insert(
                (*id).to_string(),
                AttachmentMediaMeta {
                    disk_path: format!("C:\\data\\attachments\\{id}.bin"),
                    estimated_data_url_bytes: *est_size,
                },
            );
            all_data_urls.insert((*id).to_string(), (*sample_url).to_string());

            let block = TurnBlock::ToolCall {
                id: format!("call_{idx}"),
                name: "View_Media".to_string(),
                summary: (*fname).to_string(),
                arguments: format!(r#"{{"path":"{}"}}"#, orig_path.replace('\\', "\\\\")),
                extra_content: None,
                result: Some(format!(
                    "Loaded media: {orig_path} ({mime}, 1000 bytes). Media content is attached below."
                )),
                is_error: false,
                duration_ms: Some(5),
                image: Some(Box::new(MessageImageDto {
                    id: (*id).to_string(),
                    filename: (*fname).to_string(),
                    mime_type: (*mime).to_string(),
                    url: format!("/api/attachments/{id}"),
                })),
                images: Vec::new(),
                truncated: None,
            };
            let mut assistant = msg("assistant", "Checked media.", vec![block]);
            assistant.seq = (idx as i64) + 1;
            history.push(assistant);
        }

        // Lazy SQL-metadata filter omits both the 46.3 MiB legacy MP4 (individually > 24 MiB)
        // AND the oldest 16.2 MiB MP4 (budget exceeded), keeping only the 2 WAVs (~17.6 MiB).
        let active_ids = collect_recent_active_attachment_ids(
            &history,
            None,
            false,
            &attachment_meta,
            client::MAX_ACTIVE_MEDIA_ATTACHMENTS,
            client::MAX_ACTIVE_MEDIA_BYTES,
        );
        assert_eq!(active_ids.len(), 2);
        assert!(!active_ids.contains("att-mp4"));
        assert!(!active_ids.contains("att-huge"));
        assert!(active_ids.contains("att-wav1"));
        assert!(active_ids.contains("att-wav2"));

        let lazy_data_urls: HashMap<String, String> = all_data_urls
            .into_iter()
            .filter(|(k, _)| active_ids.contains(k))
            .collect();

        let (out, _) = build_llm_messages_with_context(
            history,
            None,
            None,
            Some(cwd),
            cwd,
            &lazy_data_urls,
            &attachment_meta,
            &AgentPromptContext::default(),
            None,
            false,
            false,
        );

        let serialized = serde_json::to_string(&out).expect("serialize messages");
        assert_eq!(serialized.matches(r#""type":"image_url""#).count(), 2);
        assert!(!serialized.contains("data:video/mp4;base64,MP4DATA"));
        assert!(!serialized.contains("data:video/mp4;base64,HUGEMP4"));
        assert!(serialized.contains("forest_showcase_voiced.mp4"));
        assert!(serialized.contains("tiktok_3d_mariana.mp4"));
        assert!(serialized.contains("exceeds the 24 MiB base64 / 18 MiB raw inline limit"));
        assert!(serialized.contains("data:audio/wav;base64,WAV1DATA"));
        assert!(serialized.contains("data:audio/wav;base64,WAV2DATA"));
    }

    fn make_raw_tool_call(name: &str, arguments: &str) -> RawToolCall {
        RawToolCall {
            id: "call_1".to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
            extra_content: None,
        }
    }

    #[test]
    fn loop_guard_detects_single_file_repeat_and_ping_pong_and_resets_and_ignores_polling() {
        // 1) Single-file consecutive loop: Allow 1..=4, Warn 5..=7, Stop >= 8.
        let mut single = ToolLoopGuard::default();
        let read_a = make_raw_tool_call("Read_File", r#"{"path":"foo.rs"}"#);
        for iter in 1..=9 {
            let dec = single.evaluate_batch(std::slice::from_ref(&read_a));
            assert_eq!(dec.len(), 1);
            match iter {
                1..=4 => assert_eq!(dec[0], LoopGuardDecision::Allow),
                5..=7 => assert_eq!(dec[0], LoopGuardDecision::Warn { count: iter }),
                _ => assert_eq!(dec[0], LoopGuardDecision::Stop { count: iter }),
            }
        }

        // 2) Two-file A <-> B ping-pong loop: caught via 2-iteration window.
        let mut ping_pong = ToolLoopGuard::default();
        let read_b = make_raw_tool_call("Read_File", r#"{"path":"bar.rs"}"#);
        for round in 1..=8 {
            let dec_a = ping_pong.evaluate_batch(std::slice::from_ref(&read_a));
            let dec_b = ping_pong.evaluate_batch(std::slice::from_ref(&read_b));
            match round {
                1..=4 => {
                    assert_eq!(dec_a[0], LoopGuardDecision::Allow);
                    assert_eq!(dec_b[0], LoopGuardDecision::Allow);
                }
                5..=7 => {
                    assert_eq!(dec_a[0], LoopGuardDecision::Warn { count: round });
                    assert_eq!(dec_b[0], LoopGuardDecision::Warn { count: round });
                }
                _ => {
                    assert_eq!(dec_a[0], LoopGuardDecision::Stop { count: round });
                    assert_eq!(dec_b[0], LoopGuardDecision::Stop { count: round });
                }
            }
        }

        // 3) Changing arguments for 2 iterations resets prior signature count to 0.
        let mut reset_guard = ToolLoopGuard::default();
        let read_c = make_raw_tool_call("Read_File", r#"{"path":"baz.rs"}"#);
        for _ in 0..4 {
            assert_eq!(
                reset_guard.evaluate_batch(std::slice::from_ref(&read_a))[0],
                LoopGuardDecision::Allow
            );
        }
        assert_eq!(
            reset_guard.evaluate_batch(std::slice::from_ref(&read_b))[0],
            LoopGuardDecision::Allow
        );
        assert_eq!(
            reset_guard.evaluate_batch(std::slice::from_ref(&read_c))[0],
            LoopGuardDecision::Allow
        );
        // After 2 iterations without read_a, calling read_a starts cleanly at 1 (Allow, not Warn).
        assert_eq!(
            reset_guard.evaluate_batch(std::slice::from_ref(&read_a))[0],
            LoopGuardDecision::Allow
        );

        // 4) Polling tools are exempt, including Manage_Terminal(read/list), while stdin is tracked.
        let mut poll_guard = ToolLoopGuard::default();
        let term_read = make_raw_tool_call(
            "Manage_Terminal",
            r#"{"action":"read","terminal_id":"term-1"}"#,
        );
        let term_list = make_raw_tool_call("Manage_Terminal", r#"{"action":"list"}"#);
        let term_stdin = make_raw_tool_call(
            "Manage_Terminal",
            r#"{"action":"stdin","terminal_id":"term-1","input":"y\n"}"#,
        );
        let wakeup = make_raw_tool_call("Schedule_Wakeup", r#"{"delay_secs":30}"#);
        let tasks = make_raw_tool_call("Manage_Tasks", r#"{"action":"list"}"#);
        let agents = make_raw_tool_call("List_Agents", r#"{}"#);
        let read_chat = make_raw_tool_call("Read_Agent_Chat", r#"{"target":"@sub"}"#);
        for _ in 0..10 {
            let dec = poll_guard.evaluate_batch(&[
                term_read.clone(),
                term_list.clone(),
                wakeup.clone(),
                tasks.clone(),
                agents.clone(),
                read_chat.clone(),
            ]);
            assert!(dec.iter().all(|d| *d == LoopGuardDecision::Allow));
        }
        let mut stdin_guard = ToolLoopGuard::default();
        for iter in 1..=8 {
            let dec = stdin_guard.evaluate_batch(std::slice::from_ref(&term_stdin))[0];
            match iter {
                1..=4 => assert_eq!(dec, LoopGuardDecision::Allow),
                5..=7 => assert_eq!(dec, LoopGuardDecision::Warn { count: iter }),
                _ => assert_eq!(dec, LoopGuardDecision::Stop { count: iter }),
            }
        }
    }

    #[test]
    fn chat_tasks_tail_injects_into_last_user_without_mutating_system_prompt() {
        let cwd = Path::new("C:\\proj");
        let now = "2026-01-01T00:00:00Z".to_string();
        let history = vec![MessageDto {
            id: "m1".to_string(),
            chat_id: "c1".to_string(),
            seq: 1,
            role: "user".to_string(),
            thinking: String::new(),
            content: "Implement feature".to_string(),
            segments: Vec::new(),
            images: Vec::new(),
            blocks: Vec::new(),
            file_changes: Vec::new(),
            wakeup_source: None,
            origin_root_seq: Some(1),
            timings: None,
            stopped: false,
            created_at: now,
        }];
        let empty_urls = HashMap::new();
        let empty_meta = HashMap::new();
        let agent_ctx = AgentPromptContext::default();
        let tasks_tail = "<chat_tasks>\nPhase: working | Progress: 1/2 | Final verification: pending\nChecklist:\n- [x] [11111111] First\n- [ ] [22222222] Second\n</chat_tasks>";

        let (without_tasks, _) = build_llm_messages_with_tasks(
            history.clone(),
            None,
            None,
            Some(cwd),
            cwd,
            &empty_urls,
            &empty_meta,
            &agent_ctx,
            None,
            None,
            true,
            false,
        );
        let (with_tasks, _) = build_llm_messages_with_tasks(
            history,
            None,
            None,
            Some(cwd),
            cwd,
            &empty_urls,
            &empty_meta,
            &agent_ctx,
            Some(tasks_tail),
            None,
            true,
            false,
        );

        // Prompt-cache invariant: system prompt out[0] is byte-for-byte identical.
        assert_eq!(without_tasks[0].text_content(), with_tasks[0].text_content());
        let last_user_text = with_tasks.last().and_then(|m| m.text_content()).unwrap_or("");
        assert!(last_user_text.contains("Implement feature"));
        assert!(last_user_text.contains("<chat_tasks>"));
        assert!(last_user_text.contains("<context_window>"));
        let tasks_pos = last_user_text.find("<chat_tasks>").unwrap();
        let ctx_pos = last_user_text.find("<context_window>").unwrap();
        assert!(tasks_pos < ctx_pos);
    }

    #[test]
    fn retry_turn_blocks_coalesce_proxy_polls_and_are_excluded_from_llm_context() {
        let mut blocks = Vec::new();
        crate::models::push_turn_retry_block(
            &mut blocks,
            1,
            None,
            500,
            "Proxy restarting (HTTP 503)".to_string(),
            Some("waited 500ms".to_string()),
            true,
        );
        crate::models::push_turn_retry_block(
            &mut blocks,
            2,
            None,
            500,
            "Proxy restarting (connection refused)".to_string(),
            Some("waited 1.0s".to_string()),
            true,
        );
        assert_eq!(blocks.len(), 1, "consecutive proxy restart polls must coalesce");
        match &blocks[0] {
            TurnBlock::Retry { attempt, reason, .. } => {
                assert_eq!(*attempt, 2);
                assert!(reason.contains("connection refused"));
            }
            other => panic!("expected Retry block, got {other:?}"),
        }

        crate::models::push_turn_retry_block(
            &mut blocks,
            1,
            Some(2),
            250,
            "Upstream content filter blocked response: Gemini content filter".to_string(),
            Some("Upstream stub:\nThis request was blocked by Gemini's filters.".to_string()),
            false,
        );
        assert_eq!(blocks.len(), 2, "non-coalesced retry must append separately");

        let retry_only_msg = MessageDto {
            id: "m-retry-only".to_string(),
            chat_id: "c1".to_string(),
            seq: 2,
            role: "assistant".to_string(),
            content: String::new(),
            thinking: String::new(),
            blocks: blocks.clone(),
            timings: None,
            stopped: true,
            wakeup_source: None,
            images: Vec::new(),
            file_changes: Vec::new(),
            origin_root_seq: None,
            segments: Vec::new(),
            created_at: "2026-11-25T18:00:00Z".to_string(),
        };
        let empty_urls = HashMap::new();
        let empty_paths = HashMap::new();
        let retry_only_llm =
            build_assistant_turn_llm_messages(retry_only_msg, &empty_urls, &empty_paths, false);
        assert!(
            retry_only_llm.is_empty(),
            "assistant message containing only Retry blocks must not enter LLM context"
        );

        let mut mixed_blocks = blocks;
        mixed_blocks.push(TurnBlock::ToolCall {
            id: "call_1".to_string(),
            name: "Read_File".to_string(),
            summary: "Read_File".to_string(),
            arguments: r#"{"path":"a.txt"}"#.to_string(),
            extra_content: None,
            result: Some("file body".to_string()),
            is_error: false,
            duration_ms: Some(10),
            image: None,
            images: Vec::new(),
            truncated: None,
        });
        mixed_blocks.push(TurnBlock::Content {
            content: "Final visible answer".to_string(),
        });
        let mixed_msg = MessageDto {
            id: "m-mixed".to_string(),
            chat_id: "c1".to_string(),
            seq: 3,
            role: "assistant".to_string(),
            content: "Final visible answer".to_string(),
            thinking: String::new(),
            blocks: mixed_blocks,
            timings: None,
            stopped: false,
            wakeup_source: None,
            images: Vec::new(),
            file_changes: Vec::new(),
            origin_root_seq: None,
            segments: Vec::new(),
            created_at: "2026-11-25T18:00:05Z".to_string(),
        };
        let mixed_llm =
            build_assistant_turn_llm_messages(mixed_msg, &empty_urls, &empty_paths, false);
        let serialized = serde_json::to_string(&mixed_llm).unwrap();
        assert!(!serialized.contains("Gemini content filter"));
        assert!(!serialized.contains("Proxy restarting"));
        assert!(serialized.contains("Final visible answer"));
    }
}
