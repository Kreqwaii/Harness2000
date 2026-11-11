use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::db::{CreateAgent, Repository, UpdateAgentConfig};
use crate::events::{EventHub, HarnessEvent};
use crate::llm::{AssistantBlock, ChatMessage, LlmClient, ProviderConfig};
use crate::plugins::{HookContext, HookEvent, PluginRegistry};

/// Stop signal for a running agent generation: polled flag + instant wakeup.
#[derive(Default)]
pub struct StopSignal {
    pub flag: std::sync::atomic::AtomicBool,
    pub notify: tokio::sync::Notify,
}

/// A running agent: DB identity + resolved provider config.
#[derive(Debug, Clone)]
pub struct ActiveAgent {
    pub id: String,
    pub provider_id: String,
    pub provider: ProviderConfig,
    pub model: String,
    pub reasoning: String,
    pub tools_mode: String,
}

/// Shared agent registry. Tracks which agents exist and their resolved configs.
#[derive(Clone)]
pub struct Orchestrator {
    repo: Repository,
    llm: Arc<LlmClient>,
    events: EventHub,
    plugins: PluginRegistry,
    agents: Arc<RwLock<HashMap<String, ActiveAgent>>>,
    /// Per-agent stop signals; a slot exists while a generation is in flight.
    /// A plain mutex, so the slot can be released in `Drop` without awaiting.
    stop_signals: Arc<std::sync::Mutex<HashMap<String, Arc<StopSignal>>>>,
}

impl Orchestrator {
    pub fn new(repo: Repository, llm: Arc<LlmClient>, events: EventHub) -> Self {
        Self {
            repo,
            llm,
            events,
            plugins: PluginRegistry::new(),
            agents: Arc::new(RwLock::new(HashMap::new())),
            stop_signals: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// Claims the agent's single generation slot. `None` means a reply is already
    /// streaming: two turns in flight used to overwrite each other's stop signal.
    pub async fn try_begin_generation(&self, agent_id: &str) -> Option<Arc<StopSignal>> {
        let mut signals = self
            .stop_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if signals.contains_key(agent_id) {
            return None;
        }
        let signal = Arc::new(StopSignal::default());
        signals.insert(agent_id.to_string(), signal.clone());
        Some(signal)
    }

    /// End a generation: drop the stop signal slot.
    pub fn end_generation(&self, agent_id: &str) {
        self.stop_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(agent_id);
    }

    /// Request an immediate stop of the agent's running generation.
    pub fn request_stop(&self, agent_id: &str) {
        let signals = self.stop_signals.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(signal) = signals.get(agent_id) {
            signal.flag.store(true, std::sync::atomic::Ordering::Relaxed);
            signal.notify.notify_waiters();
        }
    }

    /// True if a stop was requested for the agent's current generation.
    pub fn is_stop_requested(&self, agent_id: &str) -> bool {
        self.stop_signals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(agent_id)
            .is_some_and(|s| s.flag.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Expose the plugin registry so main can register plugins at startup.
    pub fn plugins(&self) -> &PluginRegistry {
        &self.plugins
    }

    /// Fire-and-forget plugin event dispatch.
    pub async fn dispatch_plugin_event(&self, event: HookEvent) {
        self.plugins.dispatch(HookContext { event }).await;
    }

    pub fn llm(&self) -> &LlmClient {
        &self.llm
    }

    /// Subscribe to the shared event hub (used by the WS endpoint).
    pub fn subscribe_events(&self) -> tokio::sync::broadcast::Receiver<HarnessEvent> {
        self.events.subscribe()
    }

    /// Publish an event to all WS clients.
    pub fn publish_event(&self, event: HarnessEvent) {
        self.events.publish(event);
    }

    /// Create an agent in DB and register it with its resolved provider config.
    pub async fn create_agent(&self, data: CreateAgent) -> Result<crate::db::Agent> {
        let provider = self
            .repo
            .get_provider(&data.provider_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Provider not found: {}", data.provider_id))?;

        let agent = self.repo.create_agent(data).await?;

        let active = ActiveAgent {
            id: agent.id.clone(),
            provider_id: agent.provider_id.clone(),
            provider: ProviderConfig {
                base_url: provider.base_url,
                api_key: provider.api_key,
            },
            model: agent.model.clone(),
            reasoning: agent.reasoning.clone(),
            tools_mode: agent.tools_mode.clone(),
        };

        self.agents.write().await.insert(agent.id.clone(), active);

        self.events.publish(HarnessEvent::AgentCreated {
            agent_id: agent.id.clone(),
            name: agent.name.clone(),
        });

        Ok(agent)
    }

    /// Register an already-persisted agent (e.g. on startup restore).
    pub async fn register_agent(&self, agent_id: &str) -> Result<()> {
        let agent = self
            .repo
            .get_agent(agent_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Agent not found: {}", agent_id))?;

        let provider = self
            .repo
            .get_provider(&agent.provider_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Provider not found: {}", agent.provider_id))?;

        self.agents.write().await.insert(
            agent.id.clone(),
            ActiveAgent {
                id: agent.id,
                provider_id: agent.provider_id.clone(),
                provider: ProviderConfig {
                    base_url: provider.base_url,
                    api_key: provider.api_key,
                },
                model: agent.model,
                reasoning: agent.reasoning,
                tools_mode: agent.tools_mode,
            },
        );
        Ok(())
    }

    /// Resolve an agent's active config (from registry, DB fallback).
    pub async fn resolve(&self, agent_id: &str) -> Result<ActiveAgent> {
        if let Some(active) = self.agents.read().await.get(agent_id) {
            return Ok(active.clone());
        }
        self.register_agent(agent_id).await?;
        self.agents
            .read()
            .await
            .get(agent_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Failed to resolve agent: {}", agent_id))
    }

    pub async fn delete_agent(&self, agent_id: &str) -> Result<()> {
        // A deleted agent may still have a turn streaming: stop it before the row goes.
        self.request_stop(agent_id);
        self.agents.write().await.remove(agent_id);
        let result = self.repo.delete_agent(agent_id).await;

        if result.is_ok() {
            self.events.publish(HarnessEvent::AgentDeleted {
                agent_id: agent_id.to_string(),
            });
        }

        result
    }

    /// A provider edit must not leave cached agents talking to the old URL or key.
    pub async fn invalidate_provider(&self, provider_id: &str) {
        self.agents
            .write()
            .await
            .retain(|_, agent| agent.provider_id != provider_id);
    }

    pub async fn set_status(&self, agent_id: &str, status: &str) -> Result<()> {
        let result = self.repo.update_agent_status(agent_id, status).await;

        if result.is_ok() {
            self.events.publish(HarnessEvent::AgentStatus {
                agent_id: agent_id.to_string(),
                status: status.to_string(),
            });
        }

        result
    }

    /// Update agent model/reasoning in DB and refresh the registry cache.
    pub async fn update_agent_config(&self, agent_id: &str, data: &UpdateAgentConfig) -> Result<crate::db::Agent> {
        self.repo.update_agent_config(agent_id, data).await?;
        let agent = self
            .repo
            .get_agent(agent_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("Agent not found: {}", agent_id))?;

        if let Some(active) = self.agents.write().await.get_mut(agent_id) {
            active.model = agent.model.clone();
            active.reasoning = agent.reasoning.clone();
            active.tools_mode = agent.tools_mode.clone();
        }
        Ok(agent)
    }

    /// Rename an agent in DB and broadcast the change.
    pub async fn rename_agent(&self, agent_id: &str, name: &str) -> Result<()> {
        self.repo.update_agent_name(agent_id, name).await?;
        self.events.publish(HarnessEvent::AgentRenamed {
            agent_id: agent_id.to_string(),
            name: name.to_string(),
        });
        Ok(())
    }

    /// Ask the LLM for a short chat title from the first user/assistant exchange.
    /// Returns a fallback derived from the user message on any failure.
    pub async fn generate_chat_title(&self, agent_id: &str, user_message: &str) -> Result<String> {
        const TITLE_MAX_CHARS: usize = 60;

        let fallback = || {
            let mut t: String = user_message.chars().take(TITLE_MAX_CHARS).collect();
            if user_message.chars().count() > TITLE_MAX_CHARS {
                t.push('…');
            }
            t
        };

        let active = match self.resolve(agent_id).await {
            Ok(a) => a,
            Err(_) => return Ok(fallback()),
        };

        let prompt = format!(
            "Generate a short title (3-6 words, no quotes, no trailing period) \
             for a chat that starts with this message:\n\n{}",
            user_message
        );
        let messages = vec![ChatMessage::text("user", prompt)];

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.llm.complete(&active.provider, &active.model, messages),
        )
        .await;

        let title = match result {
            Ok(Ok((content, _))) => {
                let mut t = content.trim().trim_matches('"').to_string();
                if t.chars().count() > TITLE_MAX_CHARS {
                    t = t.chars().take(TITLE_MAX_CHARS).collect();
                }
                if t.is_empty() {
                    fallback()
                } else {
                    t
                }
            }
            _ => fallback(),
        };

        Ok(title)
    }

    /// Build the full message history for an agent, appending a new user message.
    /// Assistant turns are replayed from their stored blocks (tool calls + results
    /// included), so the model never re-runs a call it already made.
    pub async fn build_context(
        &self,
        agent_id: &str,
        user_message: &str,
    ) -> Result<Vec<ChatMessage>> {
        let history = self.repo.get_conversation(agent_id).await?;

        let mut messages: Vec<ChatMessage> = vec![ChatMessage::text("system", SYSTEM_PROMPT)];
        for message in history {
            if message.role != "assistant" {
                messages.push(ChatMessage::text(&message.role, message.content));
                continue;
            }
            let blocks = stored_blocks(message.tool_calls.as_deref());
            let replay = ChatMessage::from_stored(&blocks, "assistant");
            if replay.is_empty() {
                messages.push(ChatMessage::text("assistant", message.content));
            } else {
                messages.extend(replay);
            }        }

        messages.push(ChatMessage::text("user", user_message));

        Ok(messages)
    }
}

/// Parses the stored chronological blocks; unparsable JSON means "no blocks".
fn stored_blocks(raw: Option<&str>) -> Vec<AssistantBlock> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    serde_json::from_str(raw).unwrap_or_default()
}

/// Base instructions for every agent: the history already contains each tool
/// result, so a repeated call is never needed.
pub fn system_prompt() -> &'static str {
    SYSTEM_PROMPT
}

const SYSTEM_PROMPT: &str = "\
You are a coding agent working on the user's project through tools: powershell, \
background_terminal, read_file and write_file.

Rules:
- Tool results are already in the conversation. Read them before acting; never repeat a \
call that already has a result in the history.
- Answer in the language the user writes in.
- Prefer one precise call over several exploratory ones.
- Paths are relative to the project folder.";
