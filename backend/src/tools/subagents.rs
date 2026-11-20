use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

use chrono::{Duration, Utc};
use serde_json::Value;
use tokio::sync::{oneshot, watch};

use crate::{
    db::{
        self,
        subagents::{
            agent_handle_of, create_subagent, insert_agent_message, is_strict_spawned_descendant,
            list_agent_messages, list_all_chats_global, list_recent_or_generating_chats,
            list_root_session_peers, list_subtree_chat_ids, resolve_agent_global,
            resolve_current_origin_root_seq, root_id_of, CreateSubagentParams,
        },
    },
    models::{ChatSummary, GlobalEvent, ProviderDto, ReasoningLevel, TurnBlock},
    state::{AgentInboxNotice, AgentWaitOutcome, AppState, WakeupNotice},
};

const RECENT_MESSAGES_LIMIT: usize = 15;
const MAX_CONSECUTIVE_TARGET_FAILURES_FOR_PING: u32 = 3;

fn format_agent_status_with_telemetry(state: &AppState, chat_id: &str) -> String {
    if state.is_subagent_queued(chat_id) {
        return "queued".to_string();
    }
    if state.is_generating(chat_id) {
        let mut status = "generating".to_string();
        if let Some(silent_secs) = state.turn_silent_secs(chat_id) {
            if silent_secs >= 120 {
                let mins = silent_secs / 60;
                let secs = silent_secs % 60;
                status.push_str(&format!(", silent: {mins}m {secs}s [STALE?]"));
            } else if silent_secs >= 15 {
                status.push_str(&format!(", silent: {silent_secs}s"));
            }
        }
        return status;
    }
    "idle".to_string()
}

fn spawn_queued_subagent_turn(
    state: AppState,
    sub_chat_id: String,
    notice: AgentInboxNotice,
    cancelled_while_queued: Option<Arc<AtomicBool>>,
) {
    tokio::spawn(async move {
        let Some(_slot_permit) = state.acquire_subagent_slot(&sub_chat_id).await else {
            if let Some(flag) = cancelled_while_queued {
                flag.store(true, Ordering::Release);
            }
            if let Some(reply_tx) = notice.reply_tx {
                if let Ok(mut guard) = reply_tx.lock() {
                    let _ = guard.take();
                }
            }
            return;
        };
        crate::api::chat_stream::handle_wakeup_batch(
            state,
            sub_chat_id,
            vec![WakeupNotice::Agent(notice)],
        )
        .await;
        drop(_slot_permit);
    });
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

fn find_matching_model<'a>(models: &'a [String], requested: &str) -> Option<&'a str> {
    if let Some(exact) = models.iter().find(|m| m.as_str() == requested) {
        return Some(exact.as_str());
    }
    models
        .iter()
        .find(|m| m.eq_ignore_ascii_case(requested))
        .map(String::as_str)
}

async fn resolve_spawn_provider_and_model(
    state: &AppState,
    caller: &ChatSummary,
    requested_provider: Option<&str>,
    requested_model: Option<&str>,
) -> Result<(Option<String>, String), String> {
    let providers: Vec<ProviderDto> = db::providers::list_providers(&state.db)
        .await
        .map_err(|e| format!("Failed to list providers: {e}"))?;

    let req_prov = requested_provider.map(str::trim).filter(|s| !s.is_empty());
    let req_model = requested_model.map(str::trim).filter(|s| !s.is_empty());

    if let Some(prov_query) = req_prov {
        let matched = providers
            .iter()
            .find(|p| p.id == prov_query || p.name.eq_ignore_ascii_case(prov_query))
            .ok_or_else(|| {
                let available = providers
                    .iter()
                    .map(|p| format!("'{}' (id: {})", p.name, p.id))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("Provider '{prov_query}' not found. Available providers: [{available}]")
            })?;

        let resolved_model = if let Some(m) = req_model {
            find_matching_model(&matched.selected_models, m)
                .unwrap_or(m)
                .to_string()
        } else {
            matched
                .selected_models
                .first()
                .cloned()
                .unwrap_or_else(|| caller.model.clone())
        };

        if resolved_model.trim().is_empty() {
            return Err(format!(
                "Provider '{}' has no selected model; pass an explicit 'model' argument",
                matched.name
            ));
        }
        return Ok((Some(matched.id.clone()), resolved_model));
    }

    if let Some(model_query) = req_model {
        // 1. Check caller's current provider first.
        if let Some(ref caller_pid) = caller.provider_id {
            if let Some(caller_prov) = providers.iter().find(|p| &p.id == caller_pid) {
                if let Some(canonical) = find_matching_model(&caller_prov.selected_models, model_query)
                {
                    return Ok((Some(caller_prov.id.clone()), canonical.to_string()));
                }
            }
        }

        // 2. Check all configured providers for a matching selected model.
        for prov in &providers {
            if let Some(canonical) = find_matching_model(&prov.selected_models, model_query) {
                return Ok((Some(prov.id.clone()), canonical.to_string()));
            }
        }

        // 3. Fall back to caller's provider (supports OpenAI-compatible proxies with unlisted model IDs).
        let fallback_pid = caller
            .provider_id
            .clone()
            .or_else(|| providers.first().map(|p| p.id.clone()));
        if fallback_pid.is_none() {
            return Err("No LLM provider is configured in Settings".to_string());
        }
        return Ok((fallback_pid, model_query.to_string()));
    }

    let inherited_pid = caller
        .provider_id
        .clone()
        .or_else(|| providers.first().map(|p| p.id.clone()));
    let inherited_model = if !caller.model.trim().is_empty() {
        caller.model.clone()
    } else {
        providers
            .first()
            .and_then(|p| p.selected_models.first().cloned())
            .unwrap_or_default()
    };

    if inherited_pid.is_none() || inherited_model.trim().is_empty() {
        return Err("No provider/model available to spawn subagent".to_string());
    }

    Ok((inherited_pid, inherited_model))
}

fn parse_optional_reasoning(
    args: &Value,
    fallback: ReasoningLevel,
) -> Result<ReasoningLevel, String> {
    let Some(raw) = args.get("reasoning").and_then(Value::as_str) else {
        return Ok(fallback);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(fallback);
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "off" | "none" => Ok(ReasoningLevel::Off),
        "low" => Ok(ReasoningLevel::Low),
        "medium" | "med" => Ok(ReasoningLevel::Medium),
        "high" => Ok(ReasoningLevel::High),
        other => Err(format!(
            "Invalid 'reasoning' value '{other}'. Expected one of: off, low, medium, high"
        )),
    }
}

fn parse_optional_allowed_tools(args: &Value) -> Result<Option<Vec<String>>, String> {
    let Some(val) = args.get("allowed_tools") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let arr = val
        .as_array()
        .ok_or_else(|| "'allowed_tools' must be an array of tool name strings".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| "'allowed_tools' entries must be strings".to_string())?
            .trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    Ok(Some(out))
}

/// Spawns a new subagent inside the caller's root session and sends its initial task (`wait = true` by default).
pub async fn exec_spawn_subagent(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
    mut cancel_rx: watch::Receiver<bool>,
    mut steer_rx: watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    let task = args
        .get("task")
        .or_else(|| args.get("prompt"))
        .or_else(|| args.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'task' argument for Spawn_Subagent".to_string())?;

    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;

    if !caller.can_spawn {
        return Err(
            "This subagent was spawned with 'can_spawn: false' and cannot spawn child subagents"
                .to_string(),
        );
    }

    let root_chat_id = root_id_of(&caller).to_string();
    let caller_handle = agent_handle_of(&caller);
    let requested_name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let role = args
        .get("role")
        .or_else(|| args.get("instructions"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let requested_provider = args.get("provider_id").and_then(Value::as_str);
    let requested_model = args.get("model").and_then(Value::as_str);
    let (provider_id, model) =
        resolve_spawn_provider_and_model(state, &caller, requested_provider, requested_model)
            .await?;

    let reasoning = parse_optional_reasoning(args, caller.reasoning)?;
    let read_only = args
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let can_spawn = args
        .get("can_spawn")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let include_rules = args
        .get("include_rules")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let allowed_tools = parse_optional_allowed_tools(args)?;
    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(true);
    let auto_delete_on_finish = args
        .get("delete")
        .or_else(|| args.get("auto_delete"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let origin_root_seq = resolve_current_origin_root_seq(&state.db, &caller)
        .await
        .map_err(|e| format!("Failed resolving root turn sequence: {e}"))?;

    let subagent = create_subagent(
        &state.db,
        CreateSubagentParams {
            root_chat_id: root_chat_id.clone(),
            parent_chat_id: caller.id.clone(),
            requested_name,
            agent_role: role,
            provider_id,
            model: model.clone(),
            reasoning,
            project_id: caller.project_id.clone(),
            read_only,
            can_spawn,
            include_rules,
            allowed_tools,
            spawned_on_root_seq: origin_root_seq,
            auto_delete_on_finish,
        },
    )
    .await
    .map_err(|e| format!("Failed to create subagent: {e}"))?;

    let sub_handle = agent_handle_of(&subagent);
    state.broadcast_event(GlobalEvent::SubagentUpdated(subagent.clone()));

    let edge = insert_agent_message(
        &state.db,
        &root_chat_id,
        &caller.id,
        &caller_handle,
        &subagent.id,
        &sub_handle,
        task,
        origin_root_seq,
    )
    .await
    .map_err(|e| format!("Failed to record initial agent message: {e}"))?;
    state.broadcast_event(GlobalEvent::AgentMessageSent(edge));

    if !wait {
        let notice = AgentInboxNotice {
            sender_chat_id: caller.id.clone(),
            sender_name: caller_handle,
            recipient_chat_id: subagent.id.clone(),
            content: task.to_string(),
            origin_root_seq,
            is_auto_finish: false,
            notify_sender_on_finish: true,
            reply_tx: None,
        };
        spawn_queued_subagent_turn(state.clone(), subagent.id.clone(), notice, None);
        let delete_note = if auto_delete_on_finish {
            " (auto-deletes after reporting)"
        } else {
            ""
        };
        return Ok((
            format!(
                "Spawned subagent '@{sub_handle}' (id: {}, model: {}, reasoning: {}){delete_note} in background.\nIt is running asynchronously and will message or wake you when ready.",
                subagent.id,
                subagent.model,
                subagent.reasoning.as_str()
            ),
            false,
        ));
    }

    let wait_guard = state
        .try_begin_agent_wait(&caller.id, &subagent.id)
        .ok_or_else(|| "Unexpected wait cycle on newly spawned subagent".to_string())?;

    let (tx, mut rx) = oneshot::channel::<AgentWaitOutcome>();
    let shared_tx = Arc::new(Mutex::new(Some(tx)));
    let cancelled_while_queued = Arc::new(AtomicBool::new(false));
    let notice = AgentInboxNotice {
        sender_chat_id: caller.id.clone(),
        sender_name: caller_handle.clone(),
        recipient_chat_id: subagent.id.clone(),
        content: task.to_string(),
        origin_root_seq,
        is_auto_finish: false,
        notify_sender_on_finish: false,
        reply_tx: Some(Arc::clone(&shared_tx)),
    };
    spawn_queued_subagent_turn(
        state.clone(),
        subagent.id.clone(),
        notice,
        Some(Arc::clone(&cancelled_while_queued)),
    );

    let outcome = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => {
            drop(wait_guard);
            state.cancel_queued_subagent(&subagent.id);
            state.clear_pending_wakeups(&subagent.id);
            state.stop_turn(&subagent.id);
            return Err("[Stopped by user]".to_string());
        }
        _ = wait_cancelled(&mut steer_rx) => {
            drop(wait_guard);
            if *cancel_rx.borrow() {
                state.cancel_queued_subagent(&subagent.id);
                state.clear_pending_wakeups(&subagent.id);
                state.stop_turn(&subagent.id);
                return Err("[Stopped by user]".to_string());
            }
            if let Ok(out) = rx.try_recv() {
                out
            } else {
                if let Some(buffered_reply) = state.detach_sync_waiter(
                    &caller.id,
                    &caller_handle,
                    &subagent.id,
                    origin_root_seq,
                    &shared_tx,
                    true,
                ) {
                    return Ok((
                        format!(
                            "Subagent '@{sub_handle}' (id: {}, model: {}) replied:\n\n{}",
                            subagent.id, subagent.model, buffered_reply
                        ),
                        false,
                    ));
                }
                return Ok((
                    format!(
                        "Wait interrupted by incoming user message. Subagent '@{sub_handle}' (id: {}, model: {}) continues running in the background and will notify you when finished.",
                        subagent.id, subagent.model
                    ),
                    false,
                ));
            }
        }
        res = &mut rx => {
            drop(wait_guard);
            match res {
                Ok(out) => out,
                Err(_) => {
                    if cancelled_while_queued.load(Ordering::Acquire) {
                        return Ok(("Subagent was cancelled while queued.".to_string(), true));
                    }
                    return Ok((
                        format!(
                            "Subagent '@{sub_handle}' (id: {}) stopped before producing a reply.",
                            subagent.id
                        ),
                        true,
                    ));
                }
            }
        }
    };

    let body = if outcome.output.trim().is_empty() {
        "(completed with no text output)".to_string()
    } else {
        outcome.output
    };

    let header = if outcome.stopped {
        format!(
            "Subagent '@{}' (id: {}, model: {}) was stopped:\n\n{}",
            outcome.agent_name, outcome.agent_id, subagent.model, body
        )
    } else if outcome.is_error {
        format!(
            "Subagent '@{}' (id: {}, model: {}) encountered an error:\n\n{}",
            outcome.agent_name, outcome.agent_id, subagent.model, body
        )
    } else {
        format!(
            "Subagent '@{}' (id: {}, model: {}) completed task:\n\n{}",
            outcome.agent_name, outcome.agent_id, subagent.model, body
        )
    };

    Ok((header, outcome.is_error || outcome.stopped))
}

/// Sends a message to any agent in the current swarm (`main`, parent, peer, or child), waking it if idle.
pub async fn exec_send_agent_message(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
    mut cancel_rx: watch::Receiver<bool>,
    mut steer_rx: watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    let to_raw = args
        .get("to")
        .or_else(|| args.get("target"))
        .or_else(|| args.get("recipient"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'to' argument (target agent name or id)".to_string())?;

    let message = args
        .get("message")
        .or_else(|| args.get("content"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'message' argument".to_string())?;

    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);

    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;
    let root_chat_id = root_id_of(&caller).to_string();
    let caller_handle = agent_handle_of(&caller);

    let recipient = resolve_agent_global(&state.db, &root_chat_id, to_raw)
        .await
        .map_err(|e| e.to_string())?;
    let recipient_root_id = root_id_of(&recipient).to_string();
    let is_cross_session = recipient_root_id != root_chat_id;
    let recipient_handle = if is_cross_session {
        recipient.short_id().to_string()
    } else {
        agent_handle_of(&recipient)
    };
    let sender_label_for_inbox = if is_cross_session {
        format!("{} [chat {}]", caller_handle, caller.short_id())
    } else {
        caller_handle.clone()
    };

    if recipient.id == caller.id {
        return Err(format!(
            "Cannot send an agent message to yourself ('@{caller_handle}')"
        ));
    }

    if let Some((fail_count, last_err)) = state.chat_consecutive_failures(&recipient.id) {
        if fail_count >= MAX_CONSECUTIVE_TARGET_FAILURES_FOR_PING {
            return Err(format!(
                "[ANTI-SPAM GUARD] Target chat '{}' failed on its last {} consecutive turns (last error: {}). Repeated wakeup pings are blocked to prevent spam. Inspect the target via Read_Agent_Chat or wait for user intervention.",
                recipient.short_id(),
                fail_count,
                last_err
            ));
        }
    }

    let origin_root_seq = resolve_current_origin_root_seq(&state.db, &caller)
        .await
        .map_err(|e| format!("Failed resolving root turn sequence: {e}"))?;

    let edge = insert_agent_message(
        &state.db,
        &root_chat_id,
        &caller.id,
        &caller_handle,
        &recipient.id,
        &recipient_handle,
        message,
        origin_root_seq,
    )
    .await
    .map_err(|e| format!("Failed recording agent message: {e}"))?;
    state.broadcast_event(GlobalEvent::AgentMessageSent(edge));

    let absorbed_by_sync_waiter = state.record_outgoing_agent_message(
        &caller.id,
        &recipient.id,
        message,
        wait,
    );

    if absorbed_by_sync_waiter {
        return Ok((
            format!(
                "Delivered reply to '@{recipient_handle}' (id: {}), who is awaiting your current turn.",
                recipient.id
            ),
            false,
        ));
    }

    if !wait {
        let notice = AgentInboxNotice {
            sender_chat_id: caller.id.clone(),
            sender_name: sender_label_for_inbox,
            recipient_chat_id: recipient.id.clone(),
            content: message.to_string(),
            origin_root_seq: if is_cross_session {
                None
            } else {
                origin_root_seq
            },
            is_auto_finish: false,
            notify_sender_on_finish: false,
            reply_tx: None,
        };
        crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);
        return Ok((
            format!(
                "Sent message to '@{recipient_handle}' (id: {}). Target agent has been notified.",
                recipient.id
            ),
            false,
        ));
    }

    let Some(wait_guard) = state.try_begin_agent_wait(&caller.id, &recipient.id) else {
        // Recipient is already synchronously awaiting caller: deliver asynchronously to prevent deadlock.
        let notice = AgentInboxNotice {
            sender_chat_id: caller.id.clone(),
            sender_name: sender_label_for_inbox,
            recipient_chat_id: recipient.id.clone(),
            content: message.to_string(),
            origin_root_seq: if is_cross_session {
                None
            } else {
                origin_root_seq
            },
            is_auto_finish: false,
            notify_sender_on_finish: false,
            reply_tx: None,
        };
        crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);
        return Ok((
            format!(
                "Delivered message to '@{recipient_handle}' asynchronously because '@{recipient_handle}' is currently waiting on '@{caller_handle}'. It will process your message once your turn completes.",
            ),
            false,
        ));
    };

    let (tx, mut rx) = oneshot::channel::<AgentWaitOutcome>();
    let shared_tx = Arc::new(Mutex::new(Some(tx)));
    let notice = AgentInboxNotice {
        sender_chat_id: caller.id.clone(),
        sender_name: sender_label_for_inbox.clone(),
        recipient_chat_id: recipient.id.clone(),
        content: message.to_string(),
        origin_root_seq: if is_cross_session {
            None
        } else {
            origin_root_seq
        },
        is_auto_finish: false,
        notify_sender_on_finish: false,
        reply_tx: Some(Arc::clone(&shared_tx)),
    };
    crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);

    let outcome = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => {
            drop(wait_guard);
            return Err("[Stopped by user]".to_string());
        }
        _ = wait_cancelled(&mut steer_rx) => {
            drop(wait_guard);
            if *cancel_rx.borrow() {
                return Err("[Stopped by user]".to_string());
            }
            if let Ok(out) = rx.try_recv() {
                out
            } else {
                if let Some(buffered_reply) = state.detach_sync_waiter(
                    &caller.id,
                    &caller_handle,
                    &recipient.id,
                    origin_root_seq,
                    &shared_tx,
                    true,
                ) {
                    return Ok((
                        format!(
                            "Reply from '@{recipient_handle}' (id: {}):\n\n{}",
                            recipient.id, buffered_reply
                        ),
                        false,
                    ));
                }
                return Ok((
                    format!(
                        "Wait interrupted by incoming user message. '@{recipient_handle}' (id: {}) continues processing in the background and will notify you when finished.",
                        recipient.id
                    ),
                    false,
                ));
            }
        }
        res = &mut rx => {
            drop(wait_guard);
            match res {
                Ok(out) => out,
                Err(_) => {
                    return Ok((
                        format!(
                            "Agent '@{recipient_handle}' (id: {}) stopped before replying.",
                            recipient.id
                        ),
                        true,
                    ));
                }
            }
        }
    };

    let body = if outcome.output.trim().is_empty() {
        "(completed with no text output)".to_string()
    } else {
        outcome.output
    };

    Ok((
        format!(
            "Reply from '@{}' (id: {}):\n\n{}",
            outcome.agent_name, outcome.agent_id, body
        ),
        outcome.is_error || outcome.stopped,
    ))
}

/// Lists agents in the caller's session plus active/recent chats (last 1h), or all chats when `all: true`.
pub async fn exec_list_agents(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
) -> Result<String, String> {
    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;
    let root_chat_id = root_id_of(&caller).to_string();
    let caller_handle = agent_handle_of(&caller);

    let root_chat = db::chats::get_chat(&state.db, &root_chat_id)
        .await
        .map_err(|e| format!("Failed to load root chat: {e}"))?;
    let peers = list_root_session_peers(&state.db, &root_chat_id)
        .await
        .map_err(|e| format!("Failed to list session peers: {e}"))?;

    let mut handles_by_id = std::collections::HashMap::new();
    handles_by_id.insert(root_chat.id.clone(), "main".to_string());
    for peer in &peers {
        handles_by_id.insert(peer.id.clone(), agent_handle_of(peer));
    }

    let root_status = format_agent_status_with_telemetry(state, &root_chat.id);

    let mut out = format!(
        "Current agent identity: @{caller_handle} (id: {}, short_id: {})\nActive session agents ({} total):\n",
        caller.id,
        caller.short_id(),
        1 + peers.len()
    );
    let root_title = if root_chat.title.trim().is_empty() {
        String::new()
    } else {
        format!(", title: \"{}\"", root_chat.title.trim())
    };
    out.push_str(&format!(
        "- @main (id: {}, short_id: {}, role: root orchestrator{root_title}, model: {}, reasoning: {}, status: {}){}\n",
        root_chat.id,
        root_chat.short_id(),
        root_chat.model,
        root_chat.reasoning.as_str(),
        root_status,
        if caller.id == root_chat.id { " [YOU]" } else { "" }
    ));

    for peer in &peers {
        let handle = agent_handle_of(peer);
        let status = format_agent_status_with_telemetry(state, &peer.id);
        if peer.is_side_chat {
            let side_title = if peer.title.trim().is_empty() {
                "(untitled)".to_string()
            } else {
                peer.title.trim().to_string()
            };
            out.push_str(&format!(
                "- @{handle} (id: {}, short_id: {}, kind: side chat, title: \"{side_title}\", model: {}, reasoning: {}, status: {}){}\n",
                peer.id,
                peer.short_id(),
                peer.model,
                peer.reasoning.as_str(),
                status,
                if caller.id == peer.id { " [YOU]" } else { "" }
            ));
            continue;
        }

        let parent_handle = peer
            .parent_chat_id
            .as_deref()
            .and_then(|pid| handles_by_id.get(pid))
            .map(String::as_str)
            .unwrap_or("main");
        let role_note = if peer.agent_role.is_empty() {
            String::new()
        } else {
            let preview: String = peer.agent_role.chars().take(80).collect();
            format!(", role: \"{preview}\"")
        };
        let flags = match (peer.read_only, peer.can_spawn) {
            (true, false) => ", mode: read-only, leaf",
            (true, true) => ", mode: read-only",
            (false, false) => ", mode: leaf",
            (false, true) => "",
        };
        out.push_str(&format!(
            "- @{handle} (id: {}, short_id: {}, spawned_by: @{parent_handle}, model: {}, reasoning: {}, status: {}{role_note}{flags}){}\n",
            peer.id,
            peer.short_id(),
            peer.model,
            peer.reasoning.as_str(),
            status,
            if caller.id == peer.id { " [YOU]" } else { "" }
        ));
    }

    let show_all = args
        .get("all")
        .or_else(|| args.get("include_all_chats"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let query_filter = args.get("query").and_then(Value::as_str);

    let global_candidates = if show_all {
        list_all_chats_global(&state.db, query_filter, 200)
            .await
            .unwrap_or_default()
    } else {
        let since = (Utc::now() - Duration::hours(1)).to_rfc3339();
        list_recent_or_generating_chats(&state.db, &since)
            .await
            .unwrap_or_default()
    };

    let external: Vec<ChatSummary> = global_candidates
        .into_iter()
        .filter(|c| c.id != root_chat_id && c.root_chat_id.as_deref() != Some(root_chat_id.as_str()))
        .collect();

    if !external.is_empty() || show_all {
        let heading = if show_all {
            format!("\nAll other chats in database ({} found — address by ID):\n", external.len())
        } else {
            format!(
                "\nOther active/recent chats (last 1h, {} found — address by ID):\n",
                external.len()
            )
        };
        out.push_str(&heading);
        for ext in &external {
            let live_status = format_agent_status_with_telemetry(state, &ext.id);
            let kind = if ext.is_root_chat() {
                "main chat".to_string()
            } else if ext.is_side_chat {
                format!("side chat @{}", agent_handle_of(ext))
            } else {
                format!("subagent @{}", agent_handle_of(ext))
            };
            let title_str = if ext.title.trim().is_empty() {
                "(untitled)".to_string()
            } else {
                ext.title.trim().chars().take(80).collect()
            };
            out.push_str(&format!(
                "- id: {} (full_id: {}, kind: {}, title: \"{}\", model: {}, status: {}, updated_at: {})\n",
                ext.short_id(),
                ext.id,
                kind,
                title_str,
                ext.model,
                live_status,
                ext.updated_at
            ));
        }
    }

    let include_messages = args
        .get("include_recent_messages")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if include_messages {
        if let Ok(edges) = list_agent_messages(&state.db, &root_chat_id).await {
            if !edges.is_empty() {
                out.push_str("\nRecent inter-agent messages:\n");
                let start = edges.len().saturating_sub(RECENT_MESSAGES_LIMIT);
                for edge in &edges[start..] {
                    let preview: String = edge
                        .content
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(120)
                        .collect();
                    out.push_str(&format!(
                        "  @{} -> @{}: {}\n",
                        edge.sender_name, edge.recipient_name, preview
                    ));
                }
            }
        }
    }

    Ok(out.trim_end().to_string())
}

/// Reads the message transcript of another chat, side chat, or subagent by ID or local handle.
pub async fn exec_read_agent_chat(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
) -> Result<String, String> {
    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;
    let root_chat_id = root_id_of(&caller).to_string();

    let target_raw = args
        .get("target")
        .or_else(|| args.get("chat_id"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'target' argument (chat/agent ID or @handle)".to_string())?;

    let target = resolve_agent_global(&state.db, &root_chat_id, target_raw)
        .await
        .map_err(|e| e.to_string())?;

    let all_messages = db::chats::list_messages(&state.db, &target.id)
        .await
        .map_err(|e| format!("Failed to load messages for '{}': {e}", target.id))?;

    let start_seq = args.get("start_seq").and_then(Value::as_i64);
    let end_seq = args.get("end_seq").and_then(Value::as_i64);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| (n as usize).clamp(1, 100))
        .unwrap_or(20);
    let include_tool_results = args
        .get("include_tool_results")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let slice: Vec<_> = if start_seq.is_some() || end_seq.is_some() {
        let min_s = start_seq.unwrap_or(1);
        let max_s = end_seq.unwrap_or(i64::MAX);
        all_messages
            .iter()
            .filter(|m| m.seq >= min_s && m.seq <= max_s)
            .take(100)
            .collect()
    } else {
        let skip = all_messages.len().saturating_sub(limit);
        all_messages.iter().skip(skip).collect()
    };

    let live_status = if state.is_generating(&target.id) {
        "generating"
    } else {
        "idle"
    };
    let kind = if target.is_root_chat() {
        "main chat".to_string()
    } else if target.is_side_chat {
        format!(
            "side chat @{} (branched from {})",
            agent_handle_of(&target),
            target.root_chat_id.as_deref().unwrap_or("root")
        )
    } else {
        format!("subagent @{}", agent_handle_of(&target))
    };
    let title_str = if target.title.trim().is_empty() {
        "(untitled)"
    } else {
        target.title.trim()
    };

    let mut out = format!(
        "Chat transcript for id `{}` (full_id: `{}`, kind: {}, title: \"{}\", model: `{}`, status: `{}`, total_messages: {}):\n",
        target.short_id(),
        target.id,
        kind,
        title_str,
        target.model,
        live_status,
        all_messages.len()
    );

    if slice.is_empty() {
        out.push_str("(no messages in requested range)");
        return Ok(out);
    }

    for msg in slice {
        out.push_str(&format!("\n--- [seq {} | {}] ---\n", msg.seq, msg.role));
        let tool_calls: Vec<String> = msg
            .blocks
            .iter()
            .filter_map(|b| match b {
                TurnBlock::ToolCall {
                    name,
                    summary,
                    result,
                    is_error,
                    ..
                } => {
                    let head = if summary.trim().is_empty() {
                        format!("[tool: {name}{}]", if *is_error { " ERROR" } else { "" })
                    } else {
                        format!(
                            "[tool: {name} ({summary}){}]",
                            if *is_error { " ERROR" } else { "" }
                        )
                    };
                    if include_tool_results {
                        if let Some(res_text) = result {
                            let preview: String = res_text.chars().take(600).collect();
                            return Some(format!("{head}\n{preview}"));
                        }
                    }
                    Some(head)
                }
                _ => None,
            })
            .collect();

        if !tool_calls.is_empty() {
            out.push_str(&tool_calls.join("\n"));
            out.push('\n');
        }
        if !msg.content.trim().is_empty() {
            out.push_str(msg.content.trim());
            out.push('\n');
        } else if msg.stopped {
            out.push_str("[Stopped]\n");
        }
    }

    Ok(out.trim_end().to_string())
}

/// Stops an active subagent or another chat (children/descendants cannot stop their parent/ancestors, and an agent cannot stop itself).
pub async fn exec_stop_subagent(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
) -> Result<String, String> {
    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;
    if !caller.can_spawn {
        return Err("This subagent cannot stop other agents ('can_spawn: false')".to_string());
    }

    let target_raw = args
        .get("target")
        .or_else(|| args.get("name"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'target' argument (agent @name or chat ID)".to_string())?;

    let cascade = args.get("cascade").and_then(Value::as_bool).unwrap_or(true);
    let root_chat_id = root_id_of(&caller).to_string();

    let target = resolve_agent_global(&state.db, &root_chat_id, target_raw)
        .await
        .map_err(|e| e.to_string())?;

    if target.id == caller.id {
        return Err("Cannot call Stop_Subagent on yourself".to_string());
    }
    if caller.parent_chat_id.is_some() && target.id == root_chat_id {
        return Err("A child subagent cannot stop its own root chat '@main'".to_string());
    }
    if is_strict_spawned_descendant(&state.db, &target.id, &caller.id)
        .await
        .map_err(|e| e.to_string())?
    {
        return Err(
            "A child/descendant subagent cannot stop its parent or ancestor agent".to_string(),
        );
    }

    let ids_to_stop = if cascade {
        list_subtree_chat_ids(&state.db, &target.id)
            .await
            .map_err(|e| e.to_string())?
    } else {
        vec![target.id.clone()]
    };

    let mut stopped_count = 0_usize;
    for cid in &ids_to_stop {
        let was_queued = state.cancel_queued_subagent(cid);
        state.clear_pending_wakeups(cid);
        let was_running = state.stop_turn(cid);
        if was_queued || was_running {
            stopped_count += 1;
            state.cancel_title_generation(cid);
        }
        if let Ok(mut sub) = db::chats::get_chat(&state.db, cid).await {
            if !sub.is_root_chat() {
                sub.status = if state.is_generating(cid) {
                    "generating".to_string()
                } else {
                    "idle".to_string()
                };
                state.broadcast_event(GlobalEvent::SubagentUpdated(sub));
            }
        }
    }

    let label = if root_id_of(&target) == root_chat_id {
        format!("@{}", agent_handle_of(&target))
    } else {
        format!("chat {}", target.short_id())
    };
    Ok(format!(
        "Requested stop for '{label}' (checked {} agent(s), stopped {} active turn(s)).",
        ids_to_stop.len(),
        stopped_count
    ))
}

/// Permanently deletes a subagent spawned by `caller_chat_id` (cannot delete main chats, side chats, or foreign subagents).
pub async fn exec_delete_subagent(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
) -> Result<String, String> {
    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;
    if !caller.can_spawn {
        return Err("This subagent cannot delete subagents ('can_spawn: false')".to_string());
    }

    let target_raw = args
        .get("target")
        .or_else(|| args.get("name"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'target' argument (subagent @name or ID)".to_string())?;

    let cascade = args.get("cascade").and_then(Value::as_bool).unwrap_or(true);
    let root_chat_id = root_id_of(&caller).to_string();

    let target = resolve_agent_global(&state.db, &root_chat_id, target_raw)
        .await
        .map_err(|e| e.to_string())?;

    if target.id == caller.id {
        return Err("Cannot delete yourself".to_string());
    }
    if target.is_root_chat() {
        return Err(
            "Cannot delete a main chat — only the user can delete chats".to_string(),
        );
    }
    if target.is_side_chat {
        return Err(
            "Cannot delete a '/btw' side chat — only the user can delete side chats".to_string(),
        );
    }
    let owns_target = is_strict_spawned_descendant(&state.db, &caller.id, &target.id)
        .await
        .map_err(|e| e.to_string())?;
    if !owns_target {
        return Err(
            "Permission denied: Delete_Subagent can only delete subagents that you spawned"
                .to_string(),
        );
    }

    let subtree = list_subtree_chat_ids(&state.db, &target.id)
        .await
        .map_err(|e| e.to_string())?;
    if !cascade && subtree.len() > 1 {
        return Err(format!(
            "Subagent '@{}' has {} child subagent(s); pass cascade=true to delete its subtree",
            agent_handle_of(&target),
            subtree.len() - 1
        ));
    }

    for cid in &subtree {
        state.cancel_queued_subagent(cid);
        state.clear_pending_wakeups(cid);
        state.stop_turn(cid);
    }

    let handle = agent_handle_of(&target);
    let target_id = target.id.clone();
    let removed = crate::api::chats::purge_chat_and_descendants(state, &target_id, true)
        .await
        .map_err(|e| format!("Failed deleting subagent '@{handle}': {e}"))?;

    Ok(format!(
        "Deleted subagent '@{handle}' (id: {target_id}, removed {} record(s)).",
        removed.len()
    ))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use serde_json::json;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;
    use crate::db::{
        chats::{create_chat, insert_message_with_origin},
        subagents::create_side_chat,
    };
    use crate::models::CreateSideChatRequest;

    async fn setup_app_state() -> AppState {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();

        let base = std::env::temp_dir().join(format!("h2k_subtools_{}", uuid::Uuid::new_v4()));
        AppState::new(
            pool,
            base.join("snaps"),
            base.join("atts"),
            base.join("cfg"),
        )
    }

    #[tokio::test]
    async fn delete_stop_read_and_list_enforce_cross_chat_and_ownership_rules() {
        let state = setup_app_state().await;

        let chat_a = create_chat(&state.db, None, "gpt-5".to_string(), ReasoningLevel::High, None)
            .await
            .unwrap();
        let chat_b = create_chat(&state.db, None, "gpt-5".to_string(), ReasoningLevel::Low, None)
            .await
            .unwrap();
        let old_chat = create_chat(&state.db, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .unwrap();

        // Age old_chat to 3 hours ago so default 1h window excludes it while all=true includes it.
        let three_hours_ago = (Utc::now() - Duration::hours(3)).to_rfc3339();
        sqlx::query("UPDATE chats SET updated_at = ? WHERE id = ?")
            .bind(&three_hours_ago)
            .bind(&old_chat.id)
            .execute(&state.db)
            .await
            .unwrap();

        insert_message_with_origin(
            &state.db,
            &chat_b.id,
            "user",
            "",
            "Working on UI module",
            None,
            None,
            None,
            None,
            false,
        )
        .await
        .unwrap();

        let btw_a = create_side_chat(&state.db, &chat_a.id, &CreateSideChatRequest::default())
            .await
            .unwrap();

        let sub_a = create_subagent(
            &state.db,
            CreateSubagentParams {
                root_chat_id: chat_a.id.clone(),
                parent_chat_id: chat_a.id.clone(),
                requested_name: Some("worker-a".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
                can_spawn: true,
                include_rules: false,
                allowed_tools: None,
                spawned_on_root_seq: Some(1),
                auto_delete_on_finish: false,
            },
        )
        .await
        .unwrap();

        let sub_b = create_subagent(
            &state.db,
            CreateSubagentParams {
                root_chat_id: chat_b.id.clone(),
                parent_chat_id: chat_b.id.clone(),
                requested_name: Some("worker-b".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
                can_spawn: true,
                include_rules: false,
                allowed_tools: None,
                spawned_on_root_seq: Some(1),
                auto_delete_on_finish: false,
            },
        )
        .await
        .unwrap();

        // 1. List_Agents default sees recent chat_b, hides 3h-old old_chat; all=true sees old_chat.
        let list_default = exec_list_agents(&state, &chat_a.id, &json!({}))
            .await
            .unwrap();
        assert!(list_default.contains(chat_b.short_id()));
        assert!(!list_default.contains(old_chat.short_id()));

        let list_all = exec_list_agents(&state, &chat_a.id, &json!({ "all": true }))
            .await
            .unwrap();
        assert!(list_all.contains(old_chat.short_id()));

        // 2. Read_Agent_Chat reads chat_b by 8-char short ID.
        let transcript = exec_read_agent_chat(
            &state,
            &chat_a.id,
            &json!({ "target": chat_b.short_id() }),
        )
        .await
        .unwrap();
        assert!(transcript.contains("Working on UI module"));

        // 3. Stop_Subagent: child sub_a cannot stop parent chat_a, but chat_a CAN stop peer chat_b.
        let stop_parent_err =
            exec_stop_subagent(&state, &sub_a.id, &json!({ "target": "main" })).await;
        assert!(stop_parent_err.is_err());

        let stop_peer_ok =
            exec_stop_subagent(&state, &chat_a.id, &json!({ "target": chat_b.short_id() })).await;
        assert!(stop_peer_ok.is_ok());

        // 4. Delete_Subagent: cannot delete main chats, side chats, or foreign subagents; CAN delete own subagent.
        assert!(
            exec_delete_subagent(&state, &chat_a.id, &json!({ "target": chat_b.short_id() }))
                .await
                .is_err()
        );
        assert!(
            exec_delete_subagent(&state, &chat_a.id, &json!({ "target": "@btw-1" }))
                .await
                .is_err()
        );
        assert!(
            exec_delete_subagent(&state, &chat_a.id, &json!({ "target": sub_b.short_id() }))
                .await
                .is_err()
        );
        assert!(
            exec_delete_subagent(&state, &btw_a.id, &json!({ "target": "@worker-a" }))
                .await
                .is_err()
        );

        let del_own = exec_delete_subagent(&state, &chat_a.id, &json!({ "target": "@worker-a" }))
            .await
            .expect("chat_a deletes its own worker-a");
        assert!(del_own.contains("Deleted subagent '@worker-a'"));
        assert!(db::chats::get_chat(&state.db, &sub_a.id).await.is_err());
    }
}
