use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::sync::{oneshot, watch};

use crate::{
    db::{
        self,
        subagents::{
            agent_handle_of, create_subagent, insert_agent_message, list_agent_messages,
            list_subtree_chat_ids, list_swarm_subagents, resolve_agent_in_swarm,
            resolve_current_origin_root_seq, root_id_of, CreateSubagentParams,
        },
    },
    models::{ChatSummary, GlobalEvent, ProviderDto, ReasoningLevel},
    state::{AgentInboxNotice, AgentWaitOutcome, AppState},
};

const RECENT_MESSAGES_LIMIT: usize = 15;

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
        crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);
        return Ok((
            format!(
                "Spawned subagent '@{sub_handle}' (id: {}, model: {}, reasoning: {}) in background.\nIt is running asynchronously and will message or wake you when ready.",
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
    crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);

    let outcome = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => {
            drop(wait_guard);
            state.clear_pending_wakeups(&subagent.id);
            state.stop_turn(&subagent.id);
            return Err("[Stopped by user]".to_string());
        }
        _ = wait_cancelled(&mut steer_rx) => {
            drop(wait_guard);
            if *cancel_rx.borrow() {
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

    let recipient = resolve_agent_in_swarm(&state.db, &root_chat_id, to_raw)
        .await
        .map_err(|e| e.to_string())?;
    let recipient_handle = agent_handle_of(&recipient);

    if recipient.id == caller.id {
        return Err(format!(
            "Cannot send an agent message to yourself ('@{caller_handle}')"
        ));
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
            sender_name: caller_handle,
            recipient_chat_id: recipient.id.clone(),
            content: message.to_string(),
            origin_root_seq,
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
            sender_name: caller_handle.clone(),
            recipient_chat_id: recipient.id.clone(),
            content: message.to_string(),
            origin_root_seq,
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
        sender_name: caller_handle.clone(),
        recipient_chat_id: recipient.id.clone(),
        content: message.to_string(),
        origin_root_seq,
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

/// Lists all agents in the caller's root session along with live status, lineage, models, and recent messages.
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
    let subagents = list_swarm_subagents(&state.db, &root_chat_id)
        .await
        .map_err(|e| format!("Failed to list subagents: {e}"))?;

    let mut handles_by_id = std::collections::HashMap::new();
    handles_by_id.insert(root_chat.id.clone(), "main".to_string());
    for sub in &subagents {
        handles_by_id.insert(sub.id.clone(), agent_handle_of(sub));
    }

    let root_status = if state.is_generating(&root_chat.id) {
        "generating"
    } else {
        "idle"
    };

    let mut out = format!(
        "Current agent identity: @{caller_handle} (id: {})\nActive session agents ({} total):\n",
        caller.id,
        1 + subagents.len()
    );
    out.push_str(&format!(
        "- @main (id: {}, role: root orchestrator, model: {}, reasoning: {}, status: {}){}\n",
        root_chat.id,
        root_chat.model,
        root_chat.reasoning.as_str(),
        root_status,
        if caller.id == root_chat.id { " [YOU]" } else { "" }
    ));

    for sub in &subagents {
        let handle = agent_handle_of(sub);
        let parent_handle = sub
            .parent_chat_id
            .as_deref()
            .and_then(|pid| handles_by_id.get(pid))
            .map(String::as_str)
            .unwrap_or("main");
        let status = if state.is_generating(&sub.id) {
            "generating"
        } else {
            "idle"
        };
        let role_note = if sub.agent_role.is_empty() {
            String::new()
        } else {
            let preview: String = sub.agent_role.chars().take(80).collect();
            format!(", role: \"{preview}\"")
        };
        let flags = match (sub.read_only, sub.can_spawn) {
            (true, false) => ", mode: read-only, leaf",
            (true, true) => ", mode: read-only",
            (false, false) => ", mode: leaf",
            (false, true) => "",
        };
        out.push_str(&format!(
            "- @{handle} (id: {}, spawned_by: @{parent_handle}, model: {}, reasoning: {}, status: {}{role_note}{flags}){}\n",
            sub.id,
            sub.model,
            sub.reasoning.as_str(),
            status,
            if caller.id == sub.id { " [YOU]" } else { "" }
        ));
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

/// Stops an active subagent (and optionally its descendants) within the caller's root session.
pub async fn exec_stop_subagent(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
) -> Result<String, String> {
    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;
    if !caller.can_spawn {
        return Err("This subagent cannot stop other subagents ('can_spawn: false')".to_string());
    }

    let target_raw = args
        .get("target")
        .or_else(|| args.get("name"))
        .or_else(|| args.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'target' argument (subagent name or id)".to_string())?;

    let cascade = args.get("cascade").and_then(Value::as_bool).unwrap_or(true);
    let root_chat_id = root_id_of(&caller).to_string();

    let target = resolve_agent_in_swarm(&state.db, &root_chat_id, target_raw)
        .await
        .map_err(|e| e.to_string())?;

    if target.parent_chat_id.is_none() {
        return Err("Cannot stop root agent '@main' via Stop_Subagent".to_string());
    }
    if target.id == caller.id {
        return Err("Cannot call Stop_Subagent on yourself".to_string());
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
        state.clear_pending_wakeups(cid);
        if state.stop_turn(cid) {
            stopped_count += 1;
            state.cancel_title_generation(cid);
        }
        if let Ok(mut sub) = db::chats::get_chat(&state.db, cid).await {
            sub.status = if state.is_generating(cid) {
                "generating".to_string()
            } else {
                "idle".to_string()
            };
            state.broadcast_event(GlobalEvent::SubagentUpdated(sub));
        }
    }

    let handle = agent_handle_of(&target);
    Ok(format!(
        "Requested stop for '@{handle}' (checked {} agent(s), stopped {} active turn(s)).",
        ids_to_stop.len(),
        stopped_count
    ))
}
