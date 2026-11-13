use std::{
    convert::Infallible,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

use axum::{
    extract::{Path, State},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse,
    },
    Json,
};
use serde::Serialize;
use serde_json::json;
use tokio::sync::{mpsc, watch};
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    db,
    error::AppError,
    llm::client::{self, LlmMessage, LlmStreamEvent},
    models::{SendMessageRequest, StageName, StageTiming, TurnTimings, UpdateChatRequest},
    state::AppState,
};

const SSE_CHANNEL_CAPACITY: usize = 256;
const LLM_CHANNEL_CAPACITY: usize = 256;

#[derive(Serialize)]
struct StageEventPayload<'a> {
    stage: StageName,
    completed: &'a [StageTiming],
    elapsed_total_ms: u64,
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

    fn advance(&mut self, next_stage: StageName) {
        if self.current_stage == Some(next_stage) {
            return;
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
    }

    fn elapsed_total_ms(&self) -> u64 {
        let completed_sum: u64 = self.completed.iter().map(|s| s.duration_ms).sum();
        let wall_ms = self.turn_started.elapsed().as_millis() as u64;
        wall_ms.max(completed_sum)
    }

    fn finish(mut self) -> TurnTimings {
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

        let completed_sum: u64 = self.completed.iter().map(|s| s.duration_ms).sum();
        let wall_ms = now.duration_since(self.turn_started).as_millis() as u64;
        TurnTimings {
            stages: self.completed,
            total_ms: wall_ms.max(completed_sum),
        }
    }
}

/// Validates a user prompt, persists it, and streams the assistant turn over SSE.
pub async fn send_message(
    State(state): State<AppState>,
    Path(chat_id): Path<String>,
    Json(req): Json<SendMessageRequest>,
) -> Result<impl IntoResponse, AppError> {
    let trimmed_content = req.content.trim().to_string();
    if trimmed_content.is_empty() {
        return Err(AppError::BadRequest(
            "Message content cannot be empty".to_string(),
        ));
    }

    let mut chat = db::chats::get_chat(&state.db, &chat_id).await?;
    let permit = state.try_begin_turn(&chat_id)?;

    if req.provider_id.is_some() || req.model.is_some() || req.reasoning.is_some() {
        let update = UpdateChatRequest {
            title: None,
            provider_id: req.provider_id,
            model: req.model,
            reasoning: req.reasoning,
        };
        chat = db::chats::update_chat(&state.db, &chat_id, &update).await?;
    }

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

    let provider = db::providers::get_provider_record(&state.db, &provider_id).await?;

    db::chats::set_chat_status(&state.db, &chat_id, "generating").await?;

    let user_msg = match db::chats::insert_message(
        &state.db,
        &chat_id,
        "user",
        "",
        &trimmed_content,
        None,
        false,
    )
    .await
    {
        Ok(msg) => msg,
        Err(err) => {
            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
            return Err(err);
        }
    };

    let (sse_tx, sse_rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
    if let Some(event) = build_sse_event("user_saved", &json!({ "message": user_msg })) {
        let _ = sse_tx.try_send(Ok(event));
    }

    tokio::spawn(run_turn_stream(
        state,
        permit,
        chat_id,
        chat.title,
        chat.reasoning,
        provider,
        model,
        trimmed_content,
        sse_tx,
    ));

    Ok(Sse::new(ReceiverStream::new(sse_rx)).keep_alive(KeepAlive::default()))
}

#[allow(clippy::too_many_arguments)]
async fn run_turn_stream(
    state: AppState,
    permit: crate::state::TurnPermit,
    chat_id: String,
    initial_title: String,
    reasoning: crate::models::ReasoningLevel,
    provider: crate::models::ProviderRecord,
    model: String,
    user_prompt: String,
    sse_tx: mpsc::Sender<Result<Event, Infallible>>,
) {
    let _permit = permit;
    let mut tracker = StageTracker::new(StageName::BuildingPrompt);
    send_stage_event(&sse_tx, &tracker).await;

    let history = match db::chats::list_messages(&state.db, &chat_id).await {
        Ok(msgs) => msgs,
        Err(err) => {
            let timings = tracker.finish();
            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
            tracing::error!(chat_id = %chat_id, error = %err, "Failed to load chat history");
            send_sse_json(
                &sse_tx,
                "error",
                &json!({ "message": err.to_string(), "timings": timings }),
            )
            .await;
            return;
        }
    };

    let llm_messages: Vec<LlmMessage> = history
        .into_iter()
        .filter(|msg| match msg.role.as_str() {
            "user" => !msg.content.trim().is_empty(),
            "assistant" => !msg.content.is_empty(),
            _ => false,
        })
        .map(|msg| LlmMessage {
            role: msg.role,
            content: msg.content,
        })
        .collect();

    let mut needs_title =
        initial_title.trim().is_empty() && !state.is_generating_title(&chat_id);
    let mut title_rx: Option<watch::Receiver<Option<String>>> = None;
    let mut title_emitted = false;
    let turn_succeeded = Arc::new(AtomicBool::new(false));

    let (llm_tx, mut llm_rx) = mpsc::channel::<LlmStreamEvent>(LLM_CHANNEL_CAPACITY);
    let cancel_rx = _permit.subscribe();
    tokio::spawn(client::stream_chat(
        state.http.clone(),
        provider.base_url.clone(),
        provider.api_key.clone(),
        model.clone(),
        reasoning,
        llm_messages,
        cancel_rx,
        llm_tx,
    ));

    let mut thinking_buf = String::new();
    let mut content_buf = String::new();

    loop {
        let event = tokio::select! {
            biased;
            maybe_event = llm_rx.recv() => maybe_event,
            maybe_title = wait_for_title(&mut title_rx), if title_rx.is_some() => {
                title_rx = None;
                if let Some(generated_title) = maybe_title.filter(|t| !t.is_empty()) {
                    title_emitted = true;
                    send_sse_json(
                        &sse_tx,
                        "title_updated",
                        &json!({ "chat_id": chat_id, "title": generated_title }),
                    )
                    .await;
                }
                continue;
            }
        };

        let Some(stream_event) = event else {
            state.cancel_title_generation(&chat_id);
            let timings = tracker.finish();
            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
            tracing::error!(chat_id = %chat_id, "LLM stream channel closed unexpectedly");
            send_sse_json(
                &sse_tx,
                "error",
                &json!({ "message": "Stream terminated unexpectedly", "timings": timings }),
            )
            .await;
            return;
        };

        match stream_event {
            LlmStreamEvent::StageEntered(stage) => {
                tracker.advance(stage);
                send_stage_event(&sse_tx, &tracker).await;
                if needs_title && stage == StageName::WaitingResponse {
                    needs_title = false;
                    title_rx = Some(state.spawn_title_generation(
                        &chat_id,
                        provider.base_url.clone(),
                        provider.api_key.clone(),
                        model.clone(),
                        user_prompt.clone(),
                        _permit.subscribe(),
                        Arc::clone(&turn_succeeded),
                    ));
                }
            }
            LlmStreamEvent::ThinkingDelta(delta) => {
                thinking_buf.push_str(&delta);
                send_sse_json(&sse_tx, "thinking", &json!({ "delta": delta })).await;
            }
            LlmStreamEvent::ContentDelta(delta) => {
                content_buf.push_str(&delta);
                send_sse_json(&sse_tx, "content", &json!({ "delta": delta })).await;
            }
            LlmStreamEvent::Finished { stopped } => {
                if stopped {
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
                            send_sse_json(
                                &sse_tx,
                                "title_updated",
                                &json!({ "chat_id": chat_id, "title": generated_title }),
                            )
                            .await;
                        }
                    }
                }

                let title_pending =
                    !stopped && !title_emitted && state.is_generating_title(&chat_id);

                let timings = tracker.finish();
                let saved_message = if !thinking_buf.is_empty() || !content_buf.is_empty() {
                    match db::chats::insert_message(
                        &state.db,
                        &chat_id,
                        "assistant",
                        &thinking_buf,
                        &content_buf,
                        Some(&timings),
                        stopped,
                    )
                    .await
                    {
                        Ok(msg) => Some(msg),
                        Err(err) => {
                            let _ = db::chats::set_chat_status(&state.db, &chat_id, "idle").await;
                            tracing::error!(
                                chat_id = %chat_id,
                                error = %err,
                                "Failed to persist assistant message"
                            );
                            send_sse_json(
                                &sse_tx,
                                "error",
                                &json!({ "message": err.to_string(), "timings": timings }),
                            )
                            .await;
                            return;
                        }
                    }
                } else {
                    None
                };

                if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "idle").await {
                    tracing::error!(chat_id = %chat_id, error = %err, "Failed to reset chat status");
                }

                tracing::info!(
                    chat_id = %chat_id,
                    model = %model,
                    stopped = stopped,
                    total_ms = timings.total_ms,
                    stages = ?timings.stages,
                    thinking_len = thinking_buf.len(),
                    content_len = content_buf.len(),
                    "Completed chat turn"
                );

                send_sse_json(
                    &sse_tx,
                    "done",
                    &json!({
                        "message": saved_message,
                        "timings": timings,
                        "stopped": stopped,
                        "title_pending": title_pending,
                    }),
                )
                .await;
                return;
            }
            LlmStreamEvent::Failed(err_msg) => {
                state.cancel_title_generation(&chat_id);
                let timings = tracker.finish();
                if let Err(err) = db::chats::set_chat_status(&state.db, &chat_id, "idle").await {
                    tracing::error!(chat_id = %chat_id, error = %err, "Failed to reset chat status");
                }
                tracing::error!(
                    chat_id = %chat_id,
                    model = %model,
                    total_ms = timings.total_ms,
                    error = %err_msg,
                    "Chat turn failed"
                );
                send_sse_json(
                    &sse_tx,
                    "error",
                    &json!({ "message": err_msg, "timings": timings }),
                )
                .await;
                return;
            }
        }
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

async fn send_stage_event(
    sse_tx: &mpsc::Sender<Result<Event, Infallible>>,
    tracker: &StageTracker,
) {
    let Some(stage) = tracker.current() else {
        return;
    };
    let payload = StageEventPayload {
        stage,
        completed: &tracker.completed,
        elapsed_total_ms: tracker.elapsed_total_ms(),
    };
    send_sse_json(sse_tx, "stage", &payload).await;
}

fn build_sse_event<T: Serialize>(event_name: &str, payload: &T) -> Option<Event> {
    match serde_json::to_string(payload) {
        Ok(data) => Some(Event::default().event(event_name).data(data)),
        Err(err) => {
            tracing::error!(event = event_name, error = %err, "Failed to serialize SSE payload");
            None
        }
    }
}

async fn send_sse_json<T: Serialize>(
    sse_tx: &mpsc::Sender<Result<Event, Infallible>>,
    event_name: &str,
    payload: &T,
) {
    if let Some(event) = build_sse_event(event_name, payload) {
        let _ = sse_tx.send(Ok(event)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
        tracker.advance(StageName::Streaming);

        let timings = tracker.finish();
        assert_eq!(timings.stages.len(), 5);
        assert_eq!(timings.stages[0].stage, StageName::BuildingPrompt);
        assert_eq!(timings.stages[1].stage, StageName::SendingRequest);
        assert_eq!(timings.stages[2].stage, StageName::WaitingResponse);
        assert_eq!(timings.stages[3].stage, StageName::Thinking);
        assert_eq!(timings.stages[4].stage, StageName::Streaming);

        let sum: u64 = timings.stages.iter().map(|s| s.duration_ms).sum();
        assert!(timings.total_ms >= sum);
        assert!(timings.stages.iter().all(|s| s.duration_ms >= 1));
    }
}
