use serde::Serialize;
use tokio::sync::broadcast;

/// Real-time events pushed to all connected WebSocket clients.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HarnessEvent {
    AgentStatus {
        agent_id: String,
        status: String,
    },
    AgentCreated {
        agent_id: String,
        name: String,
    },
    AgentDeleted {
        agent_id: String,
    },
    AgentRenamed {
        agent_id: String,
        name: String,
    },
    MessageSaved {
        agent_id: String,
        role: String,
        message_id: String,
    },
    ProviderChanged {
        provider_id: String,
    },
    ConversationRewound {
        agent_id: String,
        message_id: String,
    },
    /// Agent is executing a tool call (shown live in the chat).
    ToolCall {
        agent_id: String,
        call_id: String,
        tool: String,
        arguments: String,
    },
    /// Tool finished; result_summary is truncated for display.
    ToolResult {
        agent_id: String,
        call_id: String,
        tool: String,
        is_error: bool,
        result_summary: String,
    },
    /// Projects collection changed (created, deleted).
    ProjectsChanged,
}

/// Broadcast hub. Any component publishes; WS clients subscribe.
#[derive(Clone)]
pub struct EventHub {
    tx: broadcast::Sender<HarnessEvent>,
}

impl EventHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self { tx }
    }

    pub fn publish(&self, event: HarnessEvent) {
        // Send failure means no subscribers; that's fine.
        let _ = self.tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HarnessEvent> {
        self.tx.subscribe()
    }
}

impl Default for EventHub {
    fn default() -> Self {
        Self::new()
    }
}
