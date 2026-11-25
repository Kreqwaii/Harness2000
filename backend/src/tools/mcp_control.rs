use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::{
    db::{
        chats::{get_chat, update_chat_enabled_mcp_servers},
        subagents::{
            agent_handle_of, is_strict_spawned_descendant, list_swarm_subagents,
            resolve_agent_in_swarm, root_id_of,
        },
    },
    mcp::McpServerDto,
    models::{ChatSummary, GlobalEvent},
    state::AppState,
};

pub fn manage_mcp_tool_schema() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "Manage_Mcp",
            "description": "Inspect or toggle configured MCP servers for your own chat, a specific subagent you spawned, or all of your spawned subagents. MCP servers are disabled per chat by default to save context; enabling or disabling takes effect immediately on the next step within the same turn.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "enable", "disable", "set"],
                        "description": "'list' shows configured MCP servers and what is enabled; 'enable' adds servers (auto-connecting them if needed); 'disable' removes servers (or all if 'servers' is omitted); 'set' replaces the exact enabled list."
                    },
                    "servers": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of MCP server names, IDs, or '*' / 'all'. Required for 'enable' and 'set'; optional for 'disable' (omitting disables all)."
                    },
                    "server": {
                        "type": "string",
                        "description": "Optional single MCP server name/ID shorthand (equivalent to passing a 1-element 'servers' array)."
                    },
                    "target": {
                        "type": "string",
                        "description": "Who to configure: 'self' (default, this chat), a spawned subagent handle/ID (e.g. '@roblox-worker' or short ID), or 'all_subagents' (all subagents spawned beneath you in this session)."
                    }
                },
                "required": ["action"]
            }
        }
    })
}

fn parse_server_selectors(args: &Value) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if let Some(arr) = args.get("servers") {
        if let Some(items) = arr.as_array() {
            for item in items {
                let s = item
                    .as_str()
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| "Each entry in 'servers' must be a non-empty string".to_string())?;
                out.push(s.to_string());
            }
        } else if let Some(single) = arr.as_str() {
            let trimmed = single.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        } else if !arr.is_null() {
            return Err("'servers' must be an array of MCP server names or IDs".to_string());
        }
    }
    if let Some(single) = args.get("server").and_then(Value::as_str) {
        let trimmed = single.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

async fn resolve_targets(
    state: &AppState,
    caller: &ChatSummary,
    raw_target: Option<&str>,
) -> Result<Vec<ChatSummary>, String> {
    let target_str = raw_target.map(str::trim).unwrap_or("");
    if target_str.is_empty() || target_str.eq_ignore_ascii_case("self") {
        return Ok(vec![caller.clone()]);
    }

    let root_id = root_id_of(caller).to_string();

    if target_str.eq_ignore_ascii_case("all_subagents")
        || target_str.eq_ignore_ascii_case("subagents")
    {
        let all_subs = list_swarm_subagents(&state.db, &root_id)
            .await
            .map_err(|e| format!("Failed to list subagents: {e}"))?;
        let mut owned = Vec::new();
        for sub in all_subs {
            if sub.is_side_chat {
                continue;
            }
            if is_strict_spawned_descendant(&state.db, &caller.id, &sub.id)
                .await
                .unwrap_or(false)
            {
                owned.push(sub);
            }
        }
        return Ok(owned);
    }

    let resolved = resolve_agent_in_swarm(&state.db, &root_id, target_str)
        .await
        .map_err(|e| format!("Failed to resolve target '{target_str}': {e}"))?;

    if resolved.id == caller.id {
        return Ok(vec![caller.clone()]);
    }

    if resolved.is_side_chat {
        return Err("Cannot modify MCP servers of a /btw side chat from another agent".to_string());
    }

    let owns_target = is_strict_spawned_descendant(&state.db, &caller.id, &resolved.id)
        .await
        .map_err(|e| format!("Failed checking subagent ownership: {e}"))?;
    if !owns_target {
        return Err(format!(
            "Target '{}' is not a subagent spawned by you; you can only configure MCP for 'self' or your own spawned subagents",
            target_str
        ));
    }

    Ok(vec![resolved])
}

fn format_enabled_names(enabled_ids: &[String], by_id: &HashMap<&str, &McpServerDto>) -> String {
    if enabled_ids.is_empty() {
        return "(none)".to_string();
    }
    let names: Vec<String> = enabled_ids
        .iter()
        .map(|id| {
            by_id
                .get(id.as_str())
                .map(|dto| format!("{} ({} tools)", dto.name, dto.tools.len()))
                .unwrap_or_else(|| id.clone())
        })
        .collect();
    names.join(", ")
}

fn broadcast_chat_mcp_update(state: &AppState, updated: ChatSummary) {
    if updated.is_root_chat() {
        state.broadcast_event(GlobalEvent::ChatUpdated(updated));
    } else {
        state.broadcast_event(GlobalEvent::SubagentUpdated(updated));
    }
}

pub async fn exec_manage_mcp(
    state: &AppState,
    caller_chat_id: &str,
    args: &Value,
) -> Result<(String, bool), String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_ascii_lowercase();

    let caller = get_chat(&state.db, caller_chat_id)
        .await
        .map_err(|e| format!("Failed to load caller chat: {e}"))?;

    let target_raw = args.get("target").and_then(Value::as_str);

    match action.as_str() {
        "list" => {
            let dtos = state
                .mcp
                .list_server_dtos()
                .await
                .map_err(|e| format!("Failed to list MCP servers: {e}"))?;
            let by_id: HashMap<&str, &McpServerDto> =
                dtos.iter().map(|d| (d.id.as_str(), d)).collect();

            let mut lines = Vec::new();
            lines.push(format!("Configured MCP servers ({}):", dtos.len()));
            if dtos.is_empty() {
                lines.push("  (no MCP servers configured in Settings)".to_string());
            } else {
                for dto in &dtos {
                    let err_note = dto
                        .error
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|e| format!(" | error: {e}"))
                        .unwrap_or_default();
                    lines.push(format!(
                        "  - {} (id: {}, transport: {}, status: {}, tools: {}){}",
                        dto.name,
                        &dto.id[..dto.id.len().min(8)],
                        dto.transport,
                        dto.status,
                        dto.tools.len(),
                        err_note
                    ));
                }
            }

            let targets = resolve_targets(state, &caller, target_raw).await?;
            if targets.is_empty() {
                lines.push("\nActive MCP for target: (no spawned subagents)".to_string());
            } else {
                lines.push("\nActive MCP per target:".to_string());
                for t in &targets {
                    let handle = if t.id == caller.id {
                        format!("@{} (self)", agent_handle_of(t))
                    } else {
                        format!("@{}", agent_handle_of(t))
                    };
                    lines.push(format!(
                        "  - {handle}: {}",
                        format_enabled_names(&t.enabled_mcp_servers, &by_id)
                    ));
                }
            }

            if target_raw.is_none() {
                let root_id = root_id_of(&caller);
                if let Ok(subs) = list_swarm_subagents(&state.db, root_id).await {
                    let mut sub_lines = Vec::new();
                    for sub in subs {
                        if sub.is_side_chat {
                            continue;
                        }
                        if is_strict_spawned_descendant(&state.db, &caller.id, &sub.id)
                            .await
                            .unwrap_or(false)
                        {
                            sub_lines.push(format!(
                                "  - @{} (id: {}): {}",
                                agent_handle_of(&sub),
                                &sub.id[..sub.id.len().min(8)],
                                format_enabled_names(&sub.enabled_mcp_servers, &by_id)
                            ));
                        }
                    }
                    if !sub_lines.is_empty() {
                        lines.push("\nYour spawned subagents:".to_string());
                        lines.extend(sub_lines);
                    }
                }
            }

            Ok((lines.join("\n"), false))
        }
        "enable" => {
            let selectors = parse_server_selectors(args)?;
            if selectors.is_empty() {
                return Err(
                    "Missing 'servers' (or 'server') argument for Manage_Mcp(action: 'enable')"
                        .to_string(),
                );
            }
            let targets = resolve_targets(state, &caller, target_raw).await?;
            if targets.is_empty() {
                return Ok((
                    "No spawned subagents found to enable MCP servers on.".to_string(),
                    false,
                ));
            }

            let resolved_servers = state.mcp.resolve_server_selectors(&selectors).await?;
            let mut connected_dtos = Vec::with_capacity(resolved_servers.len());
            let mut connect_errors = Vec::new();
            for srv in &resolved_servers {
                match state.mcp.ensure_server_connected(&srv.id).await {
                    Ok(dto) => connected_dtos.push(dto),
                    Err(err) => connect_errors.push(format!("{}: {err}", srv.name)),
                }
            }
            if !connect_errors.is_empty() {
                return Err(format!(
                    "Failed to connect MCP server(s): {}",
                    connect_errors.join("; ")
                ));
            }

            let add_ids: Vec<String> = connected_dtos.iter().map(|d| d.id.clone()).collect();
            let mut updated_labels = Vec::new();
            for t in targets {
                let mut merged = t.enabled_mcp_servers.clone();
                let mut seen: HashSet<String> = merged.iter().cloned().collect();
                for id in &add_ids {
                    if seen.insert(id.clone()) {
                        merged.push(id.clone());
                    }
                }
                let updated = update_chat_enabled_mcp_servers(&state.db, &t.id, &merged)
                    .await
                    .map_err(|e| format!("Failed saving enabled MCP servers: {e}"))?;
                let label = if updated.id == caller.id {
                    format!("@{} (self)", agent_handle_of(&updated))
                } else {
                    format!("@{}", agent_handle_of(&updated))
                };
                updated_labels.push(label);
                broadcast_chat_mcp_update(state, updated);
            }

            let server_summary: Vec<String> = connected_dtos
                .iter()
                .map(|d| format!("{} ({} tools)", d.name, d.tools.len()))
                .collect();
            Ok((
                format!(
                    "Enabled MCP server(s) [{}] for {}. Their mcp__* tools are now active on the next step.",
                    server_summary.join(", "),
                    updated_labels.join(", ")
                ),
                false,
            ))
        }
        "disable" => {
            let selectors = parse_server_selectors(args)?;
            let targets = resolve_targets(state, &caller, target_raw).await?;
            if targets.is_empty() {
                return Ok((
                    "No spawned subagents found to disable MCP servers on.".to_string(),
                    false,
                ));
            }

            let disable_all = selectors.is_empty()
                || selectors
                    .iter()
                    .any(|s| s == "*" || s.eq_ignore_ascii_case("all"));
            let remove_ids: HashSet<String> = if disable_all {
                HashSet::new()
            } else {
                state
                    .mcp
                    .resolve_server_selectors(&selectors)
                    .await?
                    .into_iter()
                    .map(|r| r.id)
                    .collect()
            };

            let mut updated_labels = Vec::new();
            for t in targets {
                let next: Vec<String> = if disable_all {
                    Vec::new()
                } else {
                    t.enabled_mcp_servers
                        .into_iter()
                        .filter(|id| !remove_ids.contains(id))
                        .collect()
                };
                let updated = update_chat_enabled_mcp_servers(&state.db, &t.id, &next)
                    .await
                    .map_err(|e| format!("Failed saving enabled MCP servers: {e}"))?;
                let label = if updated.id == caller.id {
                    format!("@{} (self)", agent_handle_of(&updated))
                } else {
                    format!("@{}", agent_handle_of(&updated))
                };
                updated_labels.push(format!("{label} (remaining: {})", updated.enabled_mcp_servers.len()));
                broadcast_chat_mcp_update(state, updated);
            }

            let scope = if disable_all {
                "all MCP servers".to_string()
            } else {
                format!("MCP server(s) [{}]", selectors.join(", "))
            };
            Ok((
                format!(
                    "Disabled {scope} for {}. Changes take effect on the next step.",
                    updated_labels.join(", ")
                ),
                false,
            ))
        }
        "set" => {
            let selectors = parse_server_selectors(args)?;
            let targets = resolve_targets(state, &caller, target_raw).await?;
            if targets.is_empty() {
                return Ok((
                    "No spawned subagents found to configure MCP servers on.".to_string(),
                    false,
                ));
            }

            let (next_ids, server_summary) = if selectors.is_empty() {
                (Vec::new(), "(none)".to_string())
            } else {
                let resolved_servers = state.mcp.resolve_server_selectors(&selectors).await?;
                let mut connected_dtos = Vec::with_capacity(resolved_servers.len());
                let mut connect_errors = Vec::new();
                for srv in &resolved_servers {
                    match state.mcp.ensure_server_connected(&srv.id).await {
                        Ok(dto) => connected_dtos.push(dto),
                        Err(err) => connect_errors.push(format!("{}: {err}", srv.name)),
                    }
                }
                if !connect_errors.is_empty() {
                    return Err(format!(
                        "Failed to connect MCP server(s): {}",
                        connect_errors.join("; ")
                    ));
                }
                let ids: Vec<String> = connected_dtos.iter().map(|d| d.id.clone()).collect();
                let summary = connected_dtos
                    .iter()
                    .map(|d| format!("{} ({} tools)", d.name, d.tools.len()))
                    .collect::<Vec<_>>()
                    .join(", ");
                (ids, summary)
            };

            let mut updated_labels = Vec::new();
            for t in targets {
                let updated = update_chat_enabled_mcp_servers(&state.db, &t.id, &next_ids)
                    .await
                    .map_err(|e| format!("Failed saving enabled MCP servers: {e}"))?;
                let label = if updated.id == caller.id {
                    format!("@{} (self)", agent_handle_of(&updated))
                } else {
                    format!("@{}", agent_handle_of(&updated))
                };
                updated_labels.push(label);
                broadcast_chat_mcp_update(state, updated);
            }

            Ok((
                format!(
                    "Set enabled MCP servers to [{server_summary}] for {}. Changes take effect on the next step.",
                    updated_labels.join(", ")
                ),
                false,
            ))
        }
        other => Err(format!(
            "Unsupported Manage_Mcp action '{other}'; expected 'list', 'enable', 'disable', or 'set'"
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::str::FromStr;

    use axum::{
        http::StatusCode,
        response::{IntoResponse, Response},
        routing::post,
        Json, Router,
    };
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    use super::*;
    use crate::db::{
        chats::{create_chat, get_chat_enabled_mcp_servers},
        mcp::{create_mcp_server, CreateMcpServerInput},
        subagents::{create_side_chat, create_subagent, CreateSubagentParams},
    };
    use crate::models::{CreateSideChatRequest, ReasoningLevel};

    async fn mock_mcp_handler(Json(body): Json<Value>) -> Response {
        let method = body.get("method").and_then(Value::as_str).unwrap_or("");
        let id = body.get("id").cloned();
        match method {
            "initialize" => Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "demo-mcp", "version": "1.0" }
                }
            }))
            .into_response(),
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/list" => Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [{
                        "name": "ping",
                        "description": "Ping test tool",
                        "inputSchema": { "type": "object", "properties": {} }
                    }]
                }
            }))
            .into_response(),
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    async fn setup_state() -> (AppState, std::path::PathBuf) {
        let opts = SqliteConnectOptions::from_str("sqlite::memory:")
            .unwrap()
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(opts)
            .await
            .unwrap();
        sqlx::migrate!("./migrations").run(&pool).await.unwrap();
        let base = std::env::temp_dir().join(format!("h2k_mcp_ctrl_{}", uuid::Uuid::new_v4()));
        let state = AppState::new(
            pool,
            base.join("snaps"),
            base.join("atts"),
            base.join("cfg"),
        );
        (state, base)
    }

    #[tokio::test]
    async fn manage_mcp_controls_self_subagents_and_enforces_ownership() {
        let app = Router::new().route("/mcp", post(mock_mcp_handler));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (state, base_dir) = setup_state().await;
        let srv = create_mcp_server(
            &state.db,
            CreateMcpServerInput {
                name: "demo_mcp".to_string(),
                transport: "http".to_string(),
                enabled: true,
                command: String::new(),
                args: Vec::new(),
                env: HashMap::new(),
                cwd: String::new(),
                url: format!("http://{addr}/mcp"),
                headers: HashMap::new(),
            },
        )
        .await
        .unwrap();

        let root = create_chat(&state.db, None, "gpt-5".to_string(), ReasoningLevel::Off, None)
            .await
            .unwrap();
        assert!(root.enabled_mcp_servers.is_empty());

        let w1 = create_subagent(
            &state.db,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("worker-1".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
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
                auto_delete_on_finish: false,
                no_tools: false,
            },
        )
        .await
        .unwrap();

        let w2 = create_subagent(
            &state.db,
            CreateSubagentParams {
                root_chat_id: root.id.clone(),
                parent_chat_id: root.id.clone(),
                requested_name: Some("worker-2".to_string()),
                agent_role: String::new(),
                provider_id: None,
                model: "gpt-5".to_string(),
                reasoning: ReasoningLevel::Off,
                project_id: None,
                read_only: false,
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
                auto_delete_on_finish: false,
                no_tools: false,
            },
        )
        .await
        .unwrap();

        let btw = create_side_chat(&state.db, &root.id, &CreateSideChatRequest::default())
            .await
            .unwrap();

        // 1. List shows server OFF by default.
        let (list_out, is_err) = exec_manage_mcp(&state, &root.id, &json!({ "action": "list" }))
            .await
            .unwrap();
        assert!(!is_err);
        assert!(list_out.contains("demo_mcp"));
        assert!(list_out.contains("@main (self): (none)"));
        assert!(list_out.contains("@worker-1"));

        // 2. Root enables demo_mcp ONLY on @worker-1 -> root stays OFF!
        let (en_out, is_err) = exec_manage_mcp(
            &state,
            &root.id,
            &json!({ "action": "enable", "servers": ["demo_mcp"], "target": "@worker-1" }),
        )
        .await
        .unwrap();
        assert!(!is_err);
        assert!(en_out.contains("demo_mcp"));
        assert!(get_chat_enabled_mcp_servers(&state.db, &root.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            get_chat_enabled_mcp_servers(&state.db, &w1.id)
                .await
                .unwrap(),
            vec![srv.id.clone()]
        );
        assert!(get_chat_enabled_mcp_servers(&state.db, &w2.id)
            .await
            .unwrap()
            .is_empty());

        // 3. Root enables on all_subagents -> both workers have it, root still OFF.
        exec_manage_mcp(
            &state,
            &root.id,
            &json!({ "action": "enable", "servers": ["demo_mcp"], "target": "all_subagents" }),
        )
        .await
        .unwrap();
        assert_eq!(
            get_chat_enabled_mcp_servers(&state.db, &w2.id)
                .await
                .unwrap(),
            vec![srv.id.clone()]
        );
        assert!(get_chat_enabled_mcp_servers(&state.db, &root.id)
            .await
            .unwrap()
            .is_empty());

        // 4. Set empty on @worker-1 clears only @worker-1.
        exec_manage_mcp(
            &state,
            &root.id,
            &json!({ "action": "set", "servers": [], "target": "@worker-1" }),
        )
        .await
        .unwrap();
        assert!(get_chat_enabled_mcp_servers(&state.db, &w1.id)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            get_chat_enabled_mcp_servers(&state.db, &w2.id)
                .await
                .unwrap(),
            vec![srv.id.clone()]
        );

        // 5. Security boundaries: worker cannot touch parent/sibling; root cannot touch /btw.
        assert!(exec_manage_mcp(
            &state,
            &w1.id,
            &json!({ "action": "enable", "servers": ["demo_mcp"], "target": "main" }),
        )
        .await
        .is_err());
        assert!(exec_manage_mcp(
            &state,
            &w1.id,
            &json!({ "action": "disable", "servers": ["demo_mcp"], "target": "@worker-2" }),
        )
        .await
        .is_err());
        assert!(exec_manage_mcp(
            &state,
            &root.id,
            &json!({ "action": "enable", "servers": ["demo_mcp"], "target": format!("@{}", btw.agent_name.as_deref().unwrap_or("btw-1")) }),
        )
        .await
        .is_err());

        // 6. Worker CAN enable and disable on self.
        exec_manage_mcp(
            &state,
            &w1.id,
            &json!({ "action": "enable", "servers": ["demo_mcp"] }),
        )
        .await
        .unwrap();
        assert_eq!(
            get_chat_enabled_mcp_servers(&state.db, &w1.id)
                .await
                .unwrap(),
            vec![srv.id.clone()]
        );
        exec_manage_mcp(
            &state,
            &w1.id,
            &json!({ "action": "disable", "servers": ["demo_mcp"] }),
        )
        .await
        .unwrap();
        assert!(get_chat_enabled_mcp_servers(&state.db, &w1.id)
            .await
            .unwrap()
            .is_empty());

        server_task.abort();
        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
