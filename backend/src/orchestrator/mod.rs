use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::db::{CreateAgent, Repository};
use crate::events::{EventHub, HarnessEvent};
use crate::llm::{ChatMessage, LlmClient, ProviderConfig};
use crate::plugins::{HookContext, HookEvent, PluginRegistry};

/// A running agent: DB identity + resolved provider config.
#[derive(Debug, Clone)]
pub struct ActiveAgent {
    pub id: String,
    pub provider: ProviderConfig,
    pub model: String,
}

/// Shared agent registry. Tracks which agents exist and their resolved configs.
#[derive(Clone)]
pub struct Orchestrator {
    repo: Repository,
    llm: Arc<LlmClient>,
    events: EventHub,
    plugins: PluginRegistry,
    agents: Arc<RwLock<HashMap<String, ActiveAgent>>>,
}

impl Orchestrator {
    pub fn new(repo: Repository, llm: Arc<LlmClient>, events: EventHub) -> Self {
        Self {
            repo,
            llm,
            events,
            plugins: PluginRegistry::new(),
            agents: Arc::new(RwLock::new(HashMap::new())),
        }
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
            provider: ProviderConfig {
                base_url: provider.base_url,
                api_key: provider.api_key,
            },
            model: agent.model.clone(),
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
                provider: ProviderConfig {
                    base_url: provider.base_url,
                    api_key: provider.api_key,
                },
                model: agent.model,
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
        self.agents.write().await.remove(agent_id);
        let result = self.repo.delete_agent(agent_id).await;

        if result.is_ok() {
            self.events.publish(HarnessEvent::AgentDeleted {
                agent_id: agent_id.to_string(),
            });
        }

        result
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
        let messages = vec![ChatMessage {
            role: "user".to_string(),
            content: prompt,
        }];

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
    pub async fn build_context(
        &self,
        agent_id: &str,
        user_message: &str,
    ) -> Result<Vec<ChatMessage>> {
        let history = self.repo.get_conversation(agent_id).await?;

        let mut messages: Vec<ChatMessage> = history
            .into_iter()
            .map(|m| ChatMessage {
                role: m.role,
                content: m.content,
            })
            .collect();

        messages.push(ChatMessage {
            role: "user".to_string(),
            content: user_message.to_string(),
        });

        Ok(messages)
    }
}
