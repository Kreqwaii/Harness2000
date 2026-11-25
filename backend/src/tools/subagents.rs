use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use chrono::{Duration, Utc};
use serde_json::Value;
use tokio::sync::{oneshot, watch};

use crate::{
    db::{
        self,
        chats::create_chat_with_options,
        subagents::{
            agent_handle_of, create_subagent, insert_agent_message, is_strict_spawned_descendant,
            list_agent_messages, list_all_chats_global, list_recent_or_generating_chats,
            list_root_session_peers, list_subtree_chat_ids, resolve_agent_global,
            resolve_current_origin_root_seq, root_id_of, CreateSubagentParams,
        },
    },
    models::{
        ChatSummary, GlobalEvent, ProjectDto, ProviderDto, ReasoningLevel, RuleOverrides, TurnBlock,
    },
    state::{AgentInboxNotice, AgentWaitOutcome, AppState},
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

fn parse_reasoning_str(raw: &str, field_name: &str) -> Result<ReasoningLevel, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "none" => Ok(ReasoningLevel::Off),
        "low" => Ok(ReasoningLevel::Low),
        "medium" | "med" => Ok(ReasoningLevel::Medium),
        "high" => Ok(ReasoningLevel::High),
        other => Err(format!(
            "Invalid '{field_name}' value '{other}'. Expected one of: off, low, medium, high"
        )),
    }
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
    parse_reasoning_str(trimmed, "reasoning")
}

fn parse_optional_tool_list(args: &Value, field: &str) -> Result<Option<Vec<String>>, String> {
    let Some(val) = args.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let arr = val
        .as_array()
        .ok_or_else(|| format!("'{field}' must be an array of tool name or pattern strings"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| format!("'{field}' entries must be strings"))?
            .trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    Ok(Some(out))
}

fn parse_optional_mcp_servers(args: &Value) -> Result<Vec<String>, String> {
    let Some(val) = args.get("mcp_servers") else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val
        .as_array()
        .ok_or_else(|| "'mcp_servers' must be an array of MCP server name or ID strings".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| "'mcp_servers' entries must be strings".to_string())?
            .trim();
        if !s.is_empty() {
            out.push(s.to_string());
        }
    }
    Ok(out)
}

fn parse_optional_rule_profile(args: &Value) -> Result<Option<String>, String> {
    let Some(val) = args.get("rule_profile") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let raw = val
        .as_str()
        .ok_or_else(|| "'rule_profile' must be a string".to_string())?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    Ok(Some(trimmed.to_string()))
}

fn parse_optional_rule_overrides(args: &Value) -> Result<Option<RuleOverrides>, String> {
    let Some(val) = args.get("rule_overrides") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    if !val.is_object() {
        return Err("'rule_overrides' must be an object with optional 'add' and 'exclude' string arrays".to_string());
    }
    let parsed: RuleOverrides = serde_json::from_value(val.clone())
        .map_err(|e| format!("Invalid 'rule_overrides' argument: {e}"))?;
    let normalized = RuleOverrides {
        add: parsed
            .add
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        exclude: parsed
            .exclude
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    };
    if normalized.is_empty() {
        Ok(None)
    } else {
        Ok(Some(normalized))
    }
}

/// Spawns a new subagent inside the caller's root session and sends its initial task (`wait = true` by default).
#[allow(dead_code)]
pub async fn exec_spawn_subagent(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
    cancel_rx: watch::Receiver<bool>,
    steer_rx: watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    exec_spawn_subagent_with_tool_call(
        state,
        caller_chat_id,
        None,
        None,
        args,
        cancel_rx,
        steer_rx,
    )
    .await
}

/// Spawns a new subagent inside the caller's root session, optionally tagging it with the originating `tool_call_id`.
pub async fn exec_spawn_subagent_with_tool_call(
    state: &AppState,
    caller_chat_id: &str,
    spawned_on_tool_call_id: Option<&str>,
    default_cwd: Option<&Path>,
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

    let caller_project_path: Option<PathBuf> = match caller.project_id.as_deref() {
        Some(pid) => db::projects::get_project(&state.db, pid)
            .await
            .ok()
            .map(|proj| PathBuf::from(proj.path)),
        None => None,
    };

    let template_name = args
        .get("template")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let template = match template_name {
        Some(tpl_name) => {
            match crate::customizations::find_subagent_template(
                Some(state.config_dir.as_path()),
                caller_project_path.as_deref(),
                tpl_name,
            ) {
                Some(found) => Some(found),
                None => {
                    let available = crate::customizations::load_subagent_templates(
                        Some(state.config_dir.as_path()),
                        caller_project_path.as_deref(),
                    );
                    if available.is_empty() {
                        return Err(format!(
                            "Unknown subagent template '{tpl_name}'. No templates are configured in config/subagents/ or project .agents/subagents/."
                        ));
                    }
                    let names: Vec<String> = available.into_iter().map(|t| t.name).collect();
                    return Err(format!(
                        "Unknown subagent template '{tpl_name}'. Available templates: {}",
                        names.join(", ")
                    ));
                }
            }
        }
        None => None,
    };

    let requested_name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| template.as_ref().map(|t| t.name.clone()));

    let role = if let Some(explicit_role) = args
        .get("role")
        .or_else(|| args.get("instructions"))
        .and_then(Value::as_str)
    {
        explicit_role.trim().to_string()
    } else {
        template
            .as_ref()
            .and_then(|t| t.role.clone())
            .unwrap_or_default()
    };

    let explicit_provider = args
        .get("provider_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let explicit_model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    // When the caller explicitly overrides `model` without `provider_id`, do not carry over
    // the template's `provider_id`, so provider auto-resolution matches the overridden model.
    let requested_provider = explicit_provider.or_else(|| {
        if explicit_model.is_some() {
            None
        } else {
            template.as_ref().and_then(|t| t.provider_id.as_deref())
        }
    });
    let requested_model =
        explicit_model.or_else(|| template.as_ref().and_then(|t| t.model.as_deref()));
    let (provider_id, model) =
        resolve_spawn_provider_and_model(state, &caller, requested_provider, requested_model)
            .await?;

    let reasoning_fallback = match template.as_ref().and_then(|t| t.reasoning.as_deref()) {
        Some(tpl_reasoning) => parse_reasoning_str(tpl_reasoning, "template.reasoning")?,
        None => caller.reasoning,
    };
    let reasoning = parse_optional_reasoning(args, reasoning_fallback)?;
    let no_tools = args
        .get("no_tools")
        .and_then(Value::as_bool)
        .or_else(|| template.as_ref().and_then(|t| t.no_tools))
        .unwrap_or(false);
    let read_only = if no_tools {
        true
    } else {
        args.get("read_only")
            .and_then(Value::as_bool)
            .or_else(|| template.as_ref().and_then(|t| t.read_only))
            .unwrap_or(false)
    };
    let can_spawn = if no_tools {
        false
    } else {
        args.get("can_spawn")
            .and_then(Value::as_bool)
            .or_else(|| template.as_ref().and_then(|t| t.can_spawn))
            .unwrap_or(true)
    };
    let can_create_chat = if no_tools {
        false
    } else {
        args.get("can_create_chat")
            .and_then(Value::as_bool)
            .or_else(|| template.as_ref().and_then(|t| t.can_create_chat))
            .unwrap_or(false)
    };
    if can_create_chat && !caller.can_create_chat {
        return Err(
            "Cannot grant 'can_create_chat: true' to a subagent because you do not have Create_Chat permission"
                .to_string(),
        );
    }
    if can_create_chat && read_only {
        return Err(
            "Cannot combine 'read_only: true' with 'can_create_chat: true'".to_string(),
        );
    }
    let rule_profile = parse_optional_rule_profile(args)?;
    let rule_overrides = parse_optional_rule_overrides(args)?;
    let has_custom_rules = rule_profile.is_some()
        || rule_overrides
            .as_ref()
            .is_some_and(|overrides| !overrides.add.is_empty());
    let include_rules = args
        .get("include_rules")
        .and_then(Value::as_bool)
        .or_else(|| {
            if has_custom_rules {
                Some(true)
            } else {
                template.as_ref().and_then(|t| t.include_rules)
            }
        })
        .unwrap_or(false);

    let allowed_tools = if args.get("allowed_tools").is_some() {
        parse_optional_tool_list(args, "allowed_tools")?
    } else {
        template.as_ref().and_then(|t| t.allowed_tools.clone())
    };
    let denied_tools = if args.get("denied_tools").is_some() {
        parse_optional_tool_list(args, "denied_tools")?.filter(|list| !list.is_empty())
    } else {
        template
            .as_ref()
            .and_then(|t| t.denied_tools.clone())
            .filter(|list| !list.is_empty())
    };
    let requested_mcp_servers = if no_tools {
        Vec::new()
    } else if args.get("mcp_servers").is_some() {
        parse_optional_mcp_servers(args)?
    } else {
        template
            .as_ref()
            .and_then(|t| t.mcp_servers.clone())
            .unwrap_or_default()
    };
    let mut enabled_mcp_servers: Vec<String> = Vec::new();
    if !requested_mcp_servers.is_empty() {
        let resolved_servers = state
            .mcp
            .resolve_server_selectors(&requested_mcp_servers)
            .await?;
        for srv in resolved_servers {
            let dto = state.mcp.ensure_server_connected(&srv.id).await?;
            if dto.status != "connected" {
                let err_detail = dto
                    .error
                    .unwrap_or_else(|| format!("status={}", dto.status));
                return Err(format!(
                    "Failed to connect MCP server '{}' for subagent: {err_detail}",
                    srv.name
                ));
            }
            enabled_mcp_servers.push(srv.id);
        }
    }
    let wait = args
        .get("wait")
        .and_then(Value::as_bool)
        .or_else(|| template.as_ref().and_then(|t| t.wait))
        .unwrap_or(true);
    let auto_delete_on_finish = args
        .get("delete")
        .or_else(|| args.get("auto_delete"))
        .and_then(Value::as_bool)
        .or_else(|| template.as_ref().and_then(|t| t.delete))
        .unwrap_or(false);

    let attach_files = crate::tools::attachments::parse_attach_files(args)?;
    let attach_commands = crate::tools::attachments::parse_attach_commands(args)?;
    if !attach_commands.is_empty() && (caller.read_only || caller.access_mode.is_read_only()) {
        return Err(
            "Cannot use 'attach_commands' in Spawn_Subagent while in read-only mode".to_string(),
        );
    }

    let effective_cwd = caller_project_path
        .clone()
        .or_else(|| default_cwd.map(Path::to_path_buf))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let collected_attachments = crate::tools::attachments::collect_attachments(
        attach_files,
        attach_commands,
        &effective_cwd,
        Some(&state.ps_pool),
        cancel_rx.clone(),
    )
    .await?;
    let initial_message = match collected_attachments {
        Some(ref att) => format!("{task}\n\n{}", att.xml_block),
        None => task.to_string(),
    };
    let attachments_note = collected_attachments
        .as_ref()
        .map(|att| format!(", attachments: {}", att.summary))
        .unwrap_or_default();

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
            can_create_chat,
            include_rules,
            rule_profile,
            rule_overrides,
            allowed_tools,
            denied_tools,
            enabled_mcp_servers,
            spawned_on_root_seq: origin_root_seq,
            spawned_on_tool_call_id: spawned_on_tool_call_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            auto_delete_on_finish,
            no_tools,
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
        &initial_message,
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
            content: initial_message,
            origin_root_seq,
            is_auto_finish: false,
            notify_sender_on_finish: true,
            reply_tx: None,
        };
        crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);
        let delete_note = if auto_delete_on_finish {
            " (auto-deletes after reporting)"
        } else {
            ""
        };
        return Ok((
            format!(
                "Spawned subagent '@{sub_handle}' (id: {}, model: {}, reasoning: {}{attachments_note}){delete_note} in background.\nIt is running asynchronously and will message or wake you when ready.",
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
        content: initial_message,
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
            "Subagent '@{}' (id: {}, model: {}{attachments_note}) was stopped:\n\n{}",
            outcome.agent_name, outcome.agent_id, subagent.model, body
        )
    } else if outcome.is_error {
        format!(
            "Subagent '@{}' (id: {}, model: {}{attachments_note}) encountered an error:\n\n{}",
            outcome.agent_name, outcome.agent_id, subagent.model, body
        )
    } else {
        format!(
            "Subagent '@{}' (id: {}, model: {}{attachments_note}) completed task:\n\n{}",
            outcome.agent_name, outcome.agent_id, subagent.model, body
        )
    };

    Ok((header, outcome.is_error || outcome.stopped))
}

fn looks_like_filesystem_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if Path::new(trimmed).is_absolute()
        || trimmed.contains('\\')
        || trimmed.contains('/')
        || trimmed == "~"
        || trimmed == "."
        || trimmed == ".."
    {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn expand_project_path(raw: &str, default_cwd: &Path) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .ok_or_else(|| "Cannot expand '~' because USERPROFILE/HOME is not set".to_string())?;
        let mut path = PathBuf::from(home);
        if trimmed.len() > 2 {
            path.push(&trimmed[2..]);
        }
        return Ok(path);
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(default_cwd.join(p))
    }
}

async fn resolve_or_create_project_for_chat(
    state: &AppState,
    default_cwd: &Path,
    raw_project: &str,
) -> Result<(ProjectDto, bool), String> {
    let query = raw_project.trim();
    if query.is_empty() {
        return Err("Missing required 'project' argument for Create_Chat".to_string());
    }

    let existing = db::projects::list_projects(&state.db)
        .await
        .map_err(|e| format!("Failed to list projects: {e}"))?;

    // 1. Exact ID match.
    if let Some(proj) = existing.iter().find(|p| p.id == query) {
        return Ok((proj.clone(), false));
    }

    let is_path = looks_like_filesystem_path(query);

    // 2. Unique 8+ char ID prefix match (non-path strings only).
    if !is_path && query.len() >= 8 {
        let lower = query.to_ascii_lowercase();
        let prefix_matches: Vec<&ProjectDto> = existing
            .iter()
            .filter(|p| p.id.to_ascii_lowercase().starts_with(&lower))
            .collect();
        if prefix_matches.len() == 1 {
            return Ok((prefix_matches[0].clone(), false));
        }
    }

    // 3. Exact case-insensitive project name match.
    let name_matches: Vec<&ProjectDto> = existing
        .iter()
        .filter(|p| p.name.eq_ignore_ascii_case(query))
        .collect();
    if name_matches.len() == 1 {
        return Ok((name_matches[0].clone(), false));
    }
    if name_matches.len() > 1 {
        let details = name_matches
            .iter()
            .map(|p| format!("'{}' (id: {}, path: {})", p.name, p.id, p.path))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Multiple projects match name '{query}': [{details}]. Pass the project ID or full directory path."
        ));
    }

    if !is_path {
        let available = existing
            .iter()
            .map(|p| format!("'{}' (id: {}, path: {})", p.name, p.id, p.path))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "Project '{query}' not found. Pass an existing project ID/name, or an absolute/relative directory path (e.g. 'C:\\path\\to\\project') to auto-create and register it. Existing projects: [{available}]"
        ));
    }

    // 4. Filesystem path: reuse existing dir/project or create dir on disk and register in DB.
    let target_path = expand_project_path(query, default_cwd)?;
    match std::fs::metadata(&target_path) {
        Ok(meta) => {
            if !meta.is_dir() {
                return Err(format!(
                    "Project path '{}' exists and is not a directory",
                    target_path.display()
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(&target_path).map_err(|e| {
                format!(
                    "Failed to create project directory '{}': {e}",
                    target_path.display()
                )
            })?;
        }
        Err(err) => {
            return Err(format!(
                "Failed to inspect project path '{}': {err}",
                target_path.display()
            ));
        }
    }

    let raw_str = target_path.to_string_lossy().into_owned();
    let norm = db::projects::normalize_fs_path(&raw_str)
        .map_err(|e| format!("Invalid project path '{}': {e}", target_path.display()))?;

    if let Some(proj) = existing
        .iter()
        .find(|p| p.path.eq_ignore_ascii_case(&norm))
    {
        return Ok((proj.clone(), false));
    }

    let project = db::projects::create_or_get_project(&state.db, &norm, None)
        .await
        .map_err(|e| format!("Failed to register project '{}': {e}", norm))?;

    let was_created = !existing.iter().any(|p| p.id == project.id);
    if was_created {
        state.broadcast_event(GlobalEvent::ProjectsChanged);
    }

    Ok((project, was_created))
}

/// Creates a standalone main chat in the sidebar bound to a project and sends its initial prompt.
pub async fn exec_create_chat(
    state: &AppState,
    caller_chat_id: &str,
    default_cwd: &Path,
    args: &Value,
    mut cancel_rx: watch::Receiver<bool>,
    mut steer_rx: watch::Receiver<bool>,
) -> Result<(String, bool), String> {
    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    let caller = db::chats::get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;

    if !caller.can_create_chat || caller.read_only {
        return Err(
            "This agent does not have permission to call Create_Chat (can_create_chat is disabled or read_only is enabled)"
                .to_string(),
        );
    }

    let project_raw = args
        .get("project")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'project' argument for Create_Chat".to_string())?;

    let title_raw = args
        .get("title")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'title' argument for Create_Chat".to_string())?;

    let requested_model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'model' argument for Create_Chat".to_string())?;

    let prompt = args
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required 'prompt' argument for Create_Chat".to_string())?;

    let requested_provider = args.get("provider_id").and_then(Value::as_str);
    let (provider_id, model) =
        resolve_spawn_provider_and_model(state, &caller, requested_provider, Some(requested_model))
            .await?;

    let reasoning = parse_optional_reasoning(args, caller.reasoning)?;
    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
    let notify_on_complete = args
        .get("notify_on_complete")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let rule_profile = parse_optional_rule_profile(args)?;
    let rule_overrides = parse_optional_rule_overrides(args)?;

    let (project, project_created) =
        resolve_or_create_project_for_chat(state, default_cwd, project_raw).await?;

    let new_chat = create_chat_with_options(
        &state.db,
        &title_raw,
        provider_id,
        model.clone(),
        reasoning,
        Some(project.id.clone()),
        rule_profile,
        rule_overrides,
    )
    .await
    .map_err(|e| format!("Failed to create chat: {e}"))?;

    state.broadcast_event(GlobalEvent::ChatCreated(new_chat.clone()));

    let root_chat_id = root_id_of(&caller).to_string();
    let caller_handle = agent_handle_of(&caller);
    let origin_root_seq = resolve_current_origin_root_seq(&state.db, &caller)
        .await
        .map_err(|e| format!("Failed resolving root turn sequence: {e}"))?;
    let recipient_short = new_chat.short_id().to_string();

    let edge = insert_agent_message(
        &state.db,
        &root_chat_id,
        &caller.id,
        &caller_handle,
        &new_chat.id,
        &recipient_short,
        prompt,
        origin_root_seq,
    )
    .await
    .map_err(|e| format!("Failed to record initial chat prompt edge: {e}"))?;
    state.broadcast_event(GlobalEvent::AgentMessageSent(edge));

    let sender_label_for_inbox = format!("{} [chat {}]", caller_handle, caller.short_id());
    let project_tag = if project_created { " (created)" } else { "" };

    if !wait {
        let notice = AgentInboxNotice {
            sender_chat_id: caller.id.clone(),
            sender_name: sender_label_for_inbox,
            recipient_chat_id: new_chat.id.clone(),
            content: prompt.to_string(),
            origin_root_seq: None,
            is_auto_finish: false,
            notify_sender_on_finish: notify_on_complete,
            reply_tx: None,
        };
        crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);

        let notify_note = if notify_on_complete {
            "You will be woken with a report when its first turn finishes."
        } else {
            "Auto-wakeup on completion is disabled; use Read_Agent_Chat or Send_Agent_Message to follow up."
        };
        return Ok((
            format!(
                "Created standalone chat \"{}\" (id: {}, short_id: {})\nProject: {} ({}){project_tag}\nModel: {}, reasoning: {}\nInitial prompt dispatched asynchronously. {notify_note}",
                new_chat.title,
                new_chat.id,
                recipient_short,
                project.name,
                project.path,
                new_chat.model,
                new_chat.reasoning.as_str(),
            ),
            false,
        ));
    }

    let wait_guard = state
        .try_begin_agent_wait(&caller.id, &new_chat.id)
        .ok_or_else(|| "Unexpected wait cycle on newly created chat".to_string())?;

    let (tx, mut rx) = oneshot::channel::<AgentWaitOutcome>();
    let shared_tx = Arc::new(Mutex::new(Some(tx)));
    let notice = AgentInboxNotice {
        sender_chat_id: caller.id.clone(),
        sender_name: sender_label_for_inbox,
        recipient_chat_id: new_chat.id.clone(),
        content: prompt.to_string(),
        origin_root_seq: None,
        is_auto_finish: false,
        notify_sender_on_finish: false,
        reply_tx: Some(Arc::clone(&shared_tx)),
    };
    crate::api::chat_stream::deliver_agent_wakeup(state.clone(), notice);

    let outcome = tokio::select! {
        biased;
        _ = wait_cancelled(&mut cancel_rx) => {
            drop(wait_guard);
            let _ = state.detach_sync_waiter(
                &caller.id,
                &caller_handle,
                &new_chat.id,
                None,
                &shared_tx,
                false,
            );
            return Err("[Stopped by user]".to_string());
        }
        _ = wait_cancelled(&mut steer_rx) => {
            drop(wait_guard);
            if *cancel_rx.borrow() {
                let _ = state.detach_sync_waiter(
                    &caller.id,
                    &caller_handle,
                    &new_chat.id,
                    None,
                    &shared_tx,
                    false,
                );
                return Err("[Stopped by user]".to_string());
            }
            if let Ok(out) = rx.try_recv() {
                out
            } else {
                if let Some(buffered_reply) = state.detach_sync_waiter(
                    &caller.id,
                    &caller_handle,
                    &new_chat.id,
                    None,
                    &shared_tx,
                    true,
                ) {
                    return Ok((
                        format!(
                            "Created standalone chat \"{}\" (id: {}, short_id: {}, project: {}){project_tag} replied:\n\n{}",
                            new_chat.title, new_chat.id, recipient_short, project.name, buffered_reply
                        ),
                        false,
                    ));
                }
                return Ok((
                    format!(
                        "Wait interrupted by incoming user message. Standalone chat \"{}\" (id: {}, short_id: {}, project: {}){project_tag} continues running in the background and will notify you when its first turn finishes.",
                        new_chat.title, new_chat.id, recipient_short, project.name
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
                            "Created standalone chat \"{}\" (id: {}, short_id: {}), but it stopped before producing a reply.",
                            new_chat.title, new_chat.id, recipient_short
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
            "Created standalone chat \"{}\" (id: {}, short_id: {}, project: {} ({}){project_tag}, model: {}) — stopped:\n\n{}",
            new_chat.title, new_chat.id, recipient_short, project.name, project.path, new_chat.model, body
        )
    } else if outcome.is_error {
        format!(
            "Created standalone chat \"{}\" (id: {}, short_id: {}, project: {} ({}){project_tag}, model: {}) — encountered an error:\n\n{}",
            new_chat.title, new_chat.id, recipient_short, project.name, project.path, new_chat.model, body
        )
    } else {
        format!(
            "Created standalone chat \"{}\" (id: {}, short_id: {}, project: {} ({}){project_tag}, model: {}) — completed first turn:\n\n{}",
            new_chat.title, new_chat.id, recipient_short, project.name, project.path, new_chat.model, body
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

    let target = if target_raw.eq_ignore_ascii_case("self") {
        caller.clone()
    } else {
        resolve_agent_global(&state.db, &root_chat_id, target_raw)
            .await
            .map_err(|e| e.to_string())?
    };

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
    let include_thinking = args
        .get("include_thinking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_rewound = args
        .get("include_rewound")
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

    let live_status = format_agent_status_with_telemetry(state, &target.id);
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

    if slice.is_empty() && !include_rewound {
        out.push_str("(no messages in requested range)");
        return Ok(out);
    }

    for msg in slice {
        out.push_str(&format!("\n--- [seq {} | {}] ---\n", msg.seq, msg.role));
        if include_thinking && !msg.thinking.trim().is_empty() {
            out.push_str("<thinking>\n");
            out.push_str(msg.thinking.trim());
            out.push_str("\n</thinking>\n");
        }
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

    if include_rewound {
        let branches = db::chats::list_rewound_branches(&state.db, &target.id, 50)
            .await
            .map_err(|e| format!("Failed to load rewound branches for '{}': {e}", target.id))?;
        if branches.is_empty() {
            out.push_str("\n=== Rewound Branches (0) ===\n(no rewound branches archived)\n");
        } else {
            out.push_str(&format!(
                "\n=== Rewound Branches ({} most recent, newest first) ===\n",
                branches.len()
            ));
            for (idx, br) in branches.iter().enumerate() {
                out.push_str(&format!(
                    "\n--- [Rewound Branch #{} | from seq {} | {} msg(s) | {}] ---\n",
                    idx + 1,
                    br.rewind_from_seq,
                    br.message_count,
                    br.created_at
                ));
                for m in &br.messages {
                    out.push_str(&format!("[seq {} | {}]\n", m.seq, m.role));
                    if !m.thinking.is_empty() {
                        out.push_str("<thinking>\n");
                        out.push_str(&m.thinking);
                        out.push_str("\n</thinking>\n");
                    }
                    if !m.tools.is_empty() {
                        out.push_str(&m.tools.join("\n"));
                        out.push('\n');
                    }
                    if !m.content.is_empty() {
                        out.push_str(&m.content);
                        out.push('\n');
                    } else if m.stopped {
                        out.push_str("[Stopped]\n");
                    }
                }
            }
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
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
                no_tools: false,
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
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
                no_tools: false,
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

    #[tokio::test]
    async fn create_chat_validates_required_fields_permissions_and_auto_creates_project() {
        let state = setup_app_state().await;
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let prov = db::providers::create_provider(
            &state.db,
            "TestProv",
            "http://127.0.0.1:9",
            "k",
        )
        .await
        .unwrap();
        db::providers::replace_selected_models(
            &state.db,
            &prov.id,
            &["gpt-5".to_string(), "fast-model".to_string()],
        )
        .await
        .unwrap();

        let root_chat = create_chat(
            &state.db,
            Some(prov.id.clone()),
            "gpt-5".to_string(),
            ReasoningLevel::High,
            None,
        )
        .await
        .unwrap();
        assert!(root_chat.can_create_chat);

        let temp_root =
            std::env::temp_dir().join(format!("h2k_create_chat_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_root).unwrap();

        // 1. Missing required arguments must fail cleanly.
        for bad_args in [
            json!({ "title": "T", "model": "gpt-5", "prompt": "Hi" }),
            json!({ "project": temp_root.to_string_lossy(), "model": "gpt-5", "prompt": "Hi" }),
            json!({ "project": temp_root.to_string_lossy(), "title": "T", "prompt": "Hi" }),
            json!({ "project": temp_root.to_string_lossy(), "title": "T", "model": "gpt-5" }),
            json!({ "project": "NonExistentProjectName", "title": "T", "model": "gpt-5", "prompt": "Hi" }),
        ] {
            let res = exec_create_chat(
                &state,
                &root_chat.id,
                &temp_root,
                &bad_args,
                cancel_rx.clone(),
                steer_rx.clone(),
            )
            .await;
            assert!(res.is_err(), "Expected error for args {bad_args}");
        }

        // 2. Existing file path (not a directory) must fail.
        let file_path = temp_root.join("not_a_dir.txt");
        std::fs::write(&file_path, "x").unwrap();
        let file_err = exec_create_chat(
            &state,
            &root_chat.id,
            &temp_root,
            &json!({
                "project": file_path.to_string_lossy(),
                "title": "Bad",
                "model": "gpt-5",
                "prompt": "Hi"
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await;
        assert!(file_err.is_err());

        // 3. New directory path auto-creates folder + registers project + broadcasts events + creates standard chat.
        let (mut events_rx, _) = state.subscribe_with_active_turns();
        let new_proj_dir = temp_root.join("BrandNewApp");
        assert!(!new_proj_dir.exists());

        let (out, is_err) = exec_create_chat(
            &state,
            &root_chat.id,
            &temp_root,
            &json!({
                "project": new_proj_dir.to_string_lossy(),
                "title": "Build  API\nService",
                "model": "fast-model",
                "prompt": "Bootstrap the API service."
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .expect("Create_Chat should succeed on new directory path");
        assert!(!is_err);
        assert!(new_proj_dir.is_dir(), "Missing directory must be created on disk");
        assert!(out.contains("Build API Service"));
        assert!(out.contains("(created)"));

        let projects = db::projects::list_projects(&state.db).await.unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].name, "BrandNewApp");

        let root_chats = db::chats::list_chats(&state.db).await.unwrap();
        let created = root_chats
            .iter()
            .find(|c| c.title == "Build API Service")
            .expect("New standalone chat must appear in root chat list");
        assert_eq!(created.project_id.as_deref(), Some(projects[0].id.as_str()));
        assert_eq!(created.model, "fast-model");
        assert_eq!(created.reasoning, ReasoningLevel::High);
        assert!(created.is_root_chat());
        assert!(created.can_spawn);
        assert!(created.can_create_chat);
        assert!(!created.read_only);
        assert!(created.include_rules);
        assert!(created.allowed_tools.is_none());

        let mut saw_projects_changed = false;
        let mut saw_chat_created = false;
        while let Ok(ev) = events_rx.try_recv() {
            match ev {
                GlobalEvent::ProjectsChanged => saw_projects_changed = true,
                GlobalEvent::ChatCreated(c) if c.id == created.id => saw_chat_created = true,
                _ => {}
            }
        }
        assert!(saw_projects_changed, "ProjectsChanged must be broadcast");
        assert!(saw_chat_created, "ChatCreated must be broadcast");

        // 4. Reusing existing project by case-insensitive name does not duplicate project.
        let (out2, is_err2) = exec_create_chat(
            &state,
            &root_chat.id,
            &temp_root,
            &json!({
                "project": "brandnewapp",
                "title": "Second Chat",
                "model": "gpt-5",
                "prompt": "Check status."
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .expect("Create_Chat by existing project name should succeed");
        assert!(!is_err2);
        assert!(!out2.contains("(created)"));
        assert_eq!(db::projects::list_projects(&state.db).await.unwrap().len(), 1);

        // 5. Subagent permission enforcement: default subagent blocked, cannot escalate, explicit grant succeeds.
        let sub_no_perm = create_subagent(
            &state.db,
            CreateSubagentParams {
                root_chat_id: root_chat.id.clone(),
                parent_chat_id: root_chat.id.clone(),
                requested_name: Some("worker-no-create".to_string()),
                agent_role: String::new(),
                provider_id: Some(prov.id.clone()),
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: Some(projects[0].id.clone()),
                read_only: false,
                can_spawn: true,
                can_create_chat: false,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
                no_tools: false,
            },
        )
        .await
        .unwrap();
        assert!(!sub_no_perm.can_create_chat);

        assert!(exec_create_chat(
            &state,
            &sub_no_perm.id,
            &temp_root,
            &json!({
                "project": projects[0].id,
                "title": "Blocked",
                "model": "gpt-5",
                "prompt": "Should fail"
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .is_err());

        // Escalation attempt by sub_no_perm via Spawn_Subagent(can_create_chat: true) must fail.
        assert!(exec_spawn_subagent(
            &state,
            &sub_no_perm.id,
            &json!({
                "task": "Try escalate",
                "can_create_chat": true,
                "wait": false
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .is_err());

        // Combining read_only: true + can_create_chat: true must fail.
        assert!(exec_spawn_subagent(
            &state,
            &root_chat.id,
            &json!({
                "task": "Invalid combo",
                "read_only": true,
                "can_create_chat": true,
                "wait": false
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .is_err());

        // Subagent explicitly granted can_create_chat: true can create a full standard chat.
        let sub_with_perm = create_subagent(
            &state.db,
            CreateSubagentParams {
                root_chat_id: root_chat.id.clone(),
                parent_chat_id: root_chat.id.clone(),
                requested_name: Some("worker-creator".to_string()),
                agent_role: String::new(),
                provider_id: Some(prov.id.clone()),
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: Some(projects[0].id.clone()),
                read_only: false,
                can_spawn: false,
                can_create_chat: true,
                include_rules: false,
                rule_profile: None,
                rule_overrides: None,
                allowed_tools: None,
                denied_tools: None,
                enabled_mcp_servers: Vec::new(),
                spawned_on_root_seq: Some(1),
                spawned_on_tool_call_id: None,
                auto_delete_on_finish: false,
                no_tools: false,
            },
        )
        .await
        .unwrap();
        assert!(sub_with_perm.can_create_chat);

        let (_sub_out, sub_is_err) = exec_create_chat(
            &state,
            &sub_with_perm.id,
            &temp_root,
            &json!({
                "project": projects[0].id,
                "title": "From Subagent",
                "model": "gpt-5",
                "prompt": "Run full workflow"
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .expect("Subagent with can_create_chat=true should create chat");
        assert!(!sub_is_err);

        let from_sub = db::chats::list_chats(&state.db)
            .await
            .unwrap()
            .into_iter()
            .find(|c| c.title == "From Subagent")
            .expect("Chat created by subagent must be a root chat");
        assert!(from_sub.is_root_chat());
        assert!(from_sub.can_spawn);
        assert!(from_sub.can_create_chat);
        assert!(!from_sub.read_only);
        assert!(from_sub.include_rules);

        // 6. Side chat /btw has can_create_chat=true by default and can create a chat.
        let side = create_side_chat(&state.db, &root_chat.id, &CreateSideChatRequest::default())
            .await
            .unwrap();
        assert!(side.can_create_chat);
        let (_side_out, side_is_err) = exec_create_chat(
            &state,
            &side.id,
            &temp_root,
            &json!({
                "project": projects[0].id,
                "title": "From Side Chat",
                "model": "gpt-5",
                "prompt": "Hello from side chat"
            }),
            cancel_rx,
            steer_rx,
        )
        .await
        .expect("Side chat should be allowed to call Create_Chat");
        assert!(!side_is_err);

        let _ = std::fs::remove_dir_all(&temp_root);
    }

    #[tokio::test]
    async fn spawn_subagent_template_inherits_overrides_without_mutating_file_and_persists_denied_tools()
    {
        let state = setup_app_state().await;
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let prov_a = db::providers::create_provider(
            &state.db,
            "ProvA",
            "http://127.0.0.1:9",
            "ka",
        )
        .await
        .unwrap();
        db::providers::replace_selected_models(
            &state.db,
            &prov_a.id,
            &["model-a".to_string()],
        )
        .await
        .unwrap();

        let prov_b = db::providers::create_provider(
            &state.db,
            "ProvB",
            "http://127.0.0.1:9",
            "kb",
        )
        .await
        .unwrap();
        db::providers::replace_selected_models(
            &state.db,
            &prov_b.id,
            &["model-b".to_string()],
        )
        .await
        .unwrap();

        let tpl_dir = state.config_dir.join("subagents");
        std::fs::create_dir_all(&tpl_dir).unwrap();
        let tpl_path = tpl_dir.join("scout.md");
        let tpl_content = "---\n\
            name: scout\n\
            description: Fast read-only scout\n\
            provider_id: ProvA\n\
            model: model-a\n\
            reasoning: low\n\
            read_only: true\n\
            can_spawn: false\n\
            include_rules: false\n\
            delete: true\n\
            wait: false\n\
            allowed_tools:\n\
              - Read_File\n\
              - Grep\n\
              - mcp__roblox_studio__*\n\
            denied_tools:\n\
              - mcp__roblox_studio__execute_luau\n\
              - Powershell\n\
            ---\n\
            Inspect files concisely and return exact line numbers.\n";
        std::fs::write(&tpl_path, tpl_content).unwrap();

        let root_chat = create_chat(
            &state.db,
            Some(prov_b.id.clone()),
            "model-b".to_string(),
            ReasoningLevel::High,
            None,
        )
        .await
        .unwrap();

        // 1. Unknown template fails cleanly with list of available templates.
        let unknown_err = exec_spawn_subagent(
            &state,
            &root_chat.id,
            &json!({
                "template": "does_not_exist",
                "task": "Hello"
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .expect_err("unknown template must fail");
        assert!(unknown_err.contains("Unknown subagent template"));
        assert!(unknown_err.contains("scout"));

        // 2. Spawn directly from template (wait=false inherited from template -> returns immediately).
        let (out1, is_err1) = exec_spawn_subagent(
            &state,
            &root_chat.id,
            &json!({
                "template": "scout",
                "task": "Scan backend"
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .expect("spawn from template");
        assert!(!is_err1);
        assert!(out1.contains("@scout"));

        let subs = db::subagents::list_swarm_subagents(&state.db, &root_chat.id)
            .await
            .unwrap();
        let first = subs
            .iter()
            .find(|s| s.agent_name.as_deref() == Some("scout"))
            .expect("scout subagent");
        assert_eq!(first.provider_id.as_deref(), Some(prov_a.id.as_str()));
        assert_eq!(first.model, "model-a");
        assert_eq!(first.reasoning, ReasoningLevel::Low);
        assert!(first.read_only);
        assert!(!first.can_spawn);
        assert!(!first.include_rules);
        assert!(first.auto_delete_on_finish);
        assert_eq!(
            first.agent_role,
            "Inspect files concisely and return exact line numbers."
        );
        assert_eq!(
            first.allowed_tools,
            Some(vec![
                "Read_File".to_string(),
                "Grep".to_string(),
                "mcp__roblox_studio__*".to_string(),
            ])
        );
        assert_eq!(
            first.denied_tools,
            Some(vec![
                "mcp__roblox_studio__execute_luau".to_string(),
                "Powershell".to_string(),
            ])
        );

        // 3. One-off override: override model (auto-switches provider from ProvA to ProvB),
        //    reasoning, read_only, denied_tools, name, and role without touching scout.md.
        let (_out2, is_err2) = exec_spawn_subagent(
            &state,
            &root_chat.id,
            &json!({
                "template": "scout",
                "task": "Override test",
                "name": "scout-override",
                "model": "model-b",
                "reasoning": "high",
                "read_only": false,
                "role": "Temporary custom role",
                "allowed_tools": null,
                "denied_tools": ["Delete_File"]
            }),
            cancel_rx,
            steer_rx,
        )
        .await
        .expect("spawn with template overrides");
        assert!(!is_err2);

        let subs_after = db::subagents::list_swarm_subagents(&state.db, &root_chat.id)
            .await
            .unwrap();
        let second = subs_after
            .iter()
            .find(|s| s.agent_name.as_deref() == Some("scout-override"))
            .expect("overridden subagent");
        assert_eq!(second.provider_id.as_deref(), Some(prov_b.id.as_str()));
        assert_eq!(second.model, "model-b");
        assert_eq!(second.reasoning, ReasoningLevel::High);
        assert!(!second.read_only);
        assert!(!second.can_spawn); // still inherited from template
        assert!(second.auto_delete_on_finish); // still inherited from template
        assert_eq!(second.agent_role, "Temporary custom role");
        assert!(second.allowed_tools.is_none());
        assert_eq!(second.denied_tools, Some(vec!["Delete_File".to_string()]));

        // Template file on disk must remain byte-for-byte untouched.
        assert_eq!(std::fs::read_to_string(&tpl_path).unwrap(), tpl_content);

        // Clean up temp config dir.
        if let Some(parent) = state.config_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[tokio::test]
    async fn matryoshka_nested_subagents_never_deadlock_when_saturating_all_slots() {
        use axum::{
            extract::Json as AxumJson,
            http::header::CONTENT_TYPE,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };

        async fn mock_models() -> AxumJson<serde_json::Value> {
            AxumJson(json!({ "data": [{ "id": "mock-matryoshka" }] }))
        }

        async fn mock_completions(AxumJson(body): AxumJson<serde_json::Value>) -> impl IntoResponse {
            let messages = body
                .get("messages")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let has_tool_result = messages
                .iter()
                .any(|m| m.get("role").and_then(|r| r.as_str()) == Some("tool"));
            let all_text = messages
                .iter()
                .filter_map(|m| m.get("content").and_then(|c| c.as_str()))
                .collect::<Vec<_>>()
                .join("\n");

            tokio::time::sleep(std::time::Duration::from_millis(25)).await;

            let sse = if has_tool_result {
                let chunk = json!({
                    "choices": [{
                        "delta": { "content": "PARENT_DONE" },
                        "finish_reason": null
                    }]
                });
                let done = json!({
                    "choices": [{
                        "delta": {},
                        "finish_reason": "stop"
                    }]
                });
                format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
            } else if all_text.contains("MATRYOSHKA_CHILD") {
                let chunk = json!({
                    "choices": [{
                        "delta": { "content": "CHILD_OK" },
                        "finish_reason": null
                    }]
                });
                let done = json!({
                    "choices": [{
                        "delta": {},
                        "finish_reason": "stop"
                    }]
                });
                format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n")
            } else {
                let args_str = serde_json::to_string(&json!({
                    "name": "leaf",
                    "task": "MATRYOSHKA_CHILD",
                    "wait": true,
                    "can_spawn": false,
                    "delete": true
                }))
                .unwrap();
                let tc = json!({
                    "choices": [{
                        "delta": {
                            "tool_calls": [{
                                "index": 0,
                                "id": "call_child_1",
                                "type": "function",
                                "function": {
                                    "name": "Spawn_Subagent",
                                    "arguments": args_str
                                }
                            }]
                        },
                        "finish_reason": null
                    }]
                });
                let done = json!({
                    "choices": [{
                        "delta": {},
                        "finish_reason": "tool_calls"
                    }]
                });
                format!("data: {tc}\n\ndata: {done}\n\ndata: [DONE]\n\n")
            };

            ([(CONTENT_TYPE, "text/event-stream")], sse)
        }

        let app = Router::new()
            .route("/v1/models", get(mock_models))
            .route("/v1/chat/completions", post(mock_completions));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let state = setup_app_state().await;
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let prov = db::providers::create_provider(
            &state.db,
            "MockMatryoshka",
            &format!("http://{addr}/v1"),
            "test-key",
        )
        .await
        .unwrap();
        db::providers::replace_selected_models(
            &state.db,
            &prov.id,
            &["mock-matryoshka".to_string()],
        )
        .await
        .unwrap();

        let root_chat = create_chat(
            &state.db,
            Some(prov.id.clone()),
            "mock-matryoshka".to_string(),
            ReasoningLevel::Off,
            None,
        )
        .await
        .unwrap();

        let parent_count = crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS;
        let mut join_set = tokio::task::JoinSet::new();
        for i in 0..parent_count {
            let st = state.clone();
            let root_id = root_chat.id.clone();
            let c_rx = cancel_rx.clone();
            let s_rx = steer_rx.clone();
            join_set.spawn(async move {
                (
                    i,
                    exec_spawn_subagent(
                        &st,
                        &root_id,
                        &json!({
                            "name": format!("parent-{i}"),
                            "task": "MATRYOSHKA_PARENT",
                            "wait": true,
                            "can_spawn": true,
                            "include_rules": false,
                            "delete": false
                        }),
                        c_rx,
                        s_rx,
                    )
                    .await,
                )
            });
        }

        let results = tokio::time::timeout(std::time::Duration::from_secs(6), async move {
            let mut out = Vec::with_capacity(parent_count);
            while let Some(joined) = join_set.join_next().await {
                out.push(joined.expect("parent task panicked"));
            }
            out
        })
        .await
        .expect("Nested Matryoshka subagents deadlocked waiting for semaphore slots");

        assert_eq!(results.len(), parent_count);
        for (idx, res) in results {
            let (output, is_err) = res.unwrap_or_else(|e| panic!("parent-{idx} failed: {e}"));
            assert!(!is_err, "parent-{idx} returned error: {output}");
            assert!(
                output.contains("PARENT_DONE"),
                "parent-{idx} missing PARENT_DONE: {output}"
            );
        }

        // All auto-delete leaf children must have been cleaned up.
        let remaining = db::subagents::list_swarm_subagents(&state.db, &root_chat.id)
            .await
            .unwrap();
        assert_eq!(
            remaining.len(),
            parent_count,
            "expected only the {parent_count} parent subagents to remain, found {}",
            remaining.len()
        );

        server.abort();
        if let Some(parent) = state.config_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[tokio::test]
    async fn subagent_llm_slot_caps_parallel_requests_and_cleans_up_stopped_queued_auto_delete() {
        use axum::{
            extract::{Json as AxumJson, State as AxumState},
            http::header::CONTENT_TYPE,
            response::IntoResponse,
            routing::{get, post},
            Router,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct ConcurrencyMockState {
            in_flight: Arc<AtomicUsize>,
            peak_in_flight: Arc<AtomicUsize>,
        }

        async fn mock_models() -> AxumJson<serde_json::Value> {
            AxumJson(json!({ "data": [{ "id": "mock-cap" }] }))
        }

        async fn mock_completions(
            AxumState(mock): AxumState<ConcurrencyMockState>,
            AxumJson(_body): AxumJson<serde_json::Value>,
        ) -> impl IntoResponse {
            let current = mock.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            let mut prev = mock.peak_in_flight.load(Ordering::SeqCst);
            while current > prev {
                match mock.peak_in_flight.compare_exchange(
                    prev,
                    current,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(_) => break,
                    Err(actual) => prev = actual,
                }
            }

            tokio::time::sleep(std::time::Duration::from_millis(60)).await;
            mock.in_flight.fetch_sub(1, Ordering::SeqCst);

            let chunk = json!({
                "choices": [{
                    "delta": { "content": "CAP_OK" },
                    "finish_reason": null
                }]
            });
            let done = json!({
                "choices": [{
                    "delta": {},
                    "finish_reason": "stop"
                }]
            });
            let sse = format!("data: {chunk}\n\ndata: {done}\n\ndata: [DONE]\n\n");
            ([(CONTENT_TYPE, "text/event-stream")], sse)
        }

        let mock_state = ConcurrencyMockState {
            in_flight: Arc::new(AtomicUsize::new(0)),
            peak_in_flight: Arc::new(AtomicUsize::new(0)),
        };

        let app = Router::new()
            .route("/v1/models", get(mock_models))
            .route("/v1/chat/completions", post(mock_completions))
            .with_state(mock_state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let state = setup_app_state().await;
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let prov = db::providers::create_provider(
            &state.db,
            "MockCap",
            &format!("http://{addr}/v1"),
            "test-key",
        )
        .await
        .unwrap();
        db::providers::replace_selected_models(&state.db, &prov.id, &["mock-cap".to_string()])
            .await
            .unwrap();

        let root_chat = create_chat(
            &state.db,
            Some(prov.id.clone()),
            "mock-cap".to_string(),
            ReasoningLevel::Off,
            None,
        )
        .await
        .unwrap();

        // Phase 1: 14 concurrent subagents must stay capped at DEFAULT_MAX_CONCURRENT_SUBAGENTS (8)
        // active upstream LLM requests while still executing in parallel.
        let total_workers = crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS + 6;
        let mut join_set = tokio::task::JoinSet::new();
        for i in 0..total_workers {
            let st = state.clone();
            let root_id = root_chat.id.clone();
            let c_rx = cancel_rx.clone();
            let s_rx = steer_rx.clone();
            join_set.spawn(async move {
                exec_spawn_subagent(
                    &st,
                    &root_id,
                    &json!({
                        "name": format!("cap-worker-{i}"),
                        "task": "Return CAP_OK",
                        "wait": true,
                        "can_spawn": false,
                        "include_rules": false,
                        "delete": true
                    }),
                    c_rx,
                    s_rx,
                )
                .await
            });
        }

        let results = tokio::time::timeout(std::time::Duration::from_secs(6), async move {
            let mut out = Vec::with_capacity(total_workers);
            while let Some(joined) = join_set.join_next().await {
                out.push(joined.expect("cap worker panicked"));
            }
            out
        })
        .await
        .expect("14 parallel subagents timed out");

        for (idx, res) in results.into_iter().enumerate() {
            let (output, is_err) = res.unwrap_or_else(|e| panic!("worker-{idx} failed: {e}"));
            assert!(!is_err, "worker-{idx} returned error: {output}");
            assert!(
                output.contains("CAP_OK"),
                "worker-{idx} missing CAP_OK: {output}"
            );
        }

        let peak = mock_state.peak_in_flight.load(Ordering::SeqCst);
        assert!(
            (2..=crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS).contains(&peak),
            "expected peak concurrent subagent LLM requests in 2..={}, got {peak}",
            crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS
        );

        // Phase 2: Hold all slots, spawn an async delete=true subagent, verify queued telemetry,
        // stop it while queued, and confirm it auto-deletes from DB with zero slot leaks.
        let mut held_permits = Vec::with_capacity(crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS);
        for _ in 0..crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS {
            held_permits.push(
                state
                    .try_acquire_subagent_slot()
                    .expect("all slots should be free after Phase 1"),
            );
        }

        let (spawn_out, spawn_err) = exec_spawn_subagent(
            &state,
            &root_chat.id,
            &json!({
                "name": "queued-zombie-check",
                "task": "Wait in queue",
                "wait": false,
                "can_spawn": false,
                "include_rules": false,
                "delete": true
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .unwrap();
        assert!(!spawn_err, "async spawn failed: {spawn_out}");

        let subs = db::subagents::list_swarm_subagents(&state.db, &root_chat.id)
            .await
            .unwrap();
        let queued_sub = subs
            .iter()
            .find(|s| s.agent_name.as_deref() == Some("queued-zombie-check"))
            .expect("queued-zombie-check subagent should exist before stop");
        let queued_sub_id = queued_sub.id.clone();

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !state.is_subagent_queued(&queued_sub_id) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("subagent never entered queued state while all slots were held");

        assert_eq!(
            format_agent_status_with_telemetry(&state, &queued_sub_id),
            "queued"
        );
        let activity = state.list_generating_activity();
        let activity_entry = activity
            .iter()
            .find(|entry| entry.chat_id == queued_sub_id)
            .expect("queued subagent should appear in generating activity");
        assert!(
            activity_entry.queued,
            "activity entry must report queued=true while waiting for LLM slot"
        );

        assert!(state.stop_turn(&queued_sub_id));

        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while db::chats::get_chat(&state.db, &queued_sub_id)
                .await
                .is_ok()
            {
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await
        .expect("stopped queued delete=true subagent left a zombie row in DB");

        drop(held_permits);
        let mut reacquired = Vec::with_capacity(crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS);
        for _ in 0..crate::state::DEFAULT_MAX_CONCURRENT_SUBAGENTS {
            reacquired.push(
                state
                    .try_acquire_subagent_slot()
                    .expect("no subagent slots should leak after stopping a queued worker"),
            );
        }
        drop(reacquired);

        server.abort();
        if let Some(parent) = state.config_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }

    #[tokio::test]
    async fn spawn_subagent_rule_profile_and_overrides_auto_enable_include_rules_and_persist() {
        use axum::{routing::post, Router};

        let app = Router::new().route(
            "/v1/chat/completions",
            post(|| async {
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"RULES_OK\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                axum::response::Response::builder()
                    .status(200)
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let state = setup_app_state().await;
        let (_cancel_tx, cancel_rx) = watch::channel(false);
        let (_steer_tx, steer_rx) = watch::channel(false);

        let prov = db::providers::create_provider(
            &state.db,
            "mock-rules",
            &format!("http://{addr}/v1"),
            "test-key",
        )
        .await
        .unwrap();
        db::providers::replace_selected_models(
            &state.db,
            &prov.id,
            &["mock-rules-model".to_string()],
        )
        .await
        .unwrap();

        let root_chat = create_chat(
            &state.db,
            Some(prov.id.clone()),
            "mock-rules-model".to_string(),
            ReasoningLevel::Off,
            None,
        )
        .await
        .unwrap();

        // 1. Omitting include_rules with a non-default rule_profile + rule_overrides auto-enables include_rules.
        let (out1, err1) = exec_spawn_subagent(
            &state,
            &root_chat.id,
            &json!({
                "name": "rules-auto-on",
                "task": "Return RULES_OK",
                "wait": true,
                "can_spawn": false,
                "rule_profile": "audit",
                "rule_overrides": {
                    "add": ["C:/tmp/extra_prompt.txt"],
                    "exclude": ["00_base.md"]
                }
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .unwrap();
        assert!(!err1, "spawn failed: {out1}");

        // 2. Explicit include_rules: false is respected even when rule_profile is supplied.
        let (out2, err2) = exec_spawn_subagent(
            &state,
            &root_chat.id,
            &json!({
                "name": "rules-explicit-off",
                "task": "Return RULES_OK",
                "wait": true,
                "can_spawn": false,
                "include_rules": false,
                "rule_profile": "audit"
            }),
            cancel_rx.clone(),
            steer_rx.clone(),
        )
        .await
        .unwrap();
        assert!(!err2, "spawn failed: {out2}");

        let subs = db::subagents::list_swarm_subagents(&state.db, &root_chat.id)
            .await
            .unwrap();

        let sub_auto = subs
            .iter()
            .find(|s| s.agent_name.as_deref() == Some("rules-auto-on"))
            .expect("rules-auto-on subagent should exist");
        assert!(sub_auto.include_rules);
        assert_eq!(sub_auto.rule_profile.as_deref(), Some("audit"));
        assert_eq!(
            sub_auto.rule_overrides,
            Some(RuleOverrides {
                add: vec!["C:/tmp/extra_prompt.txt".to_string()],
                exclude: vec!["00_base.md".to_string()],
            })
        );

        let sub_off = subs
            .iter()
            .find(|s| s.agent_name.as_deref() == Some("rules-explicit-off"))
            .expect("rules-explicit-off subagent should exist");
        assert!(!sub_off.include_rules);
        assert_eq!(sub_off.rule_profile.as_deref(), Some("audit"));

        server.abort();
        if let Some(parent) = state.config_dir.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
