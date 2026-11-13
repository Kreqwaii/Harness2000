use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use crate::plugins::{HookContext, Plugin};

/// Built-in example plugin: counts LLM requests/responses and exposes stats.
pub struct StatsPlugin {
    requests: AtomicU64,
    responses: AtomicU64,
}

impl StatsPlugin {
    pub fn new() -> Self {
        Self {
            requests: AtomicU64::new(0),
            responses: AtomicU64::new(0),
        }
    }
}

impl Default for StatsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Plugin for StatsPlugin {
    fn name(&self) -> &str {
        "stats"
    }

    fn version(&self) -> &str {
        "0.1.0"
    }

    async fn on_event(&self, context: &HookContext) -> anyhow::Result<()> {
        match &context.event {
            crate::plugins::HookEvent::BeforeLlmRequest { .. } => {
                self.requests.fetch_add(1, Ordering::Relaxed);
            }
            crate::plugins::HookEvent::AfterLlmResponse { .. } => {
                self.responses.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        Ok(())
    }

    fn api_routes(&self) -> Vec<(String, String)> {
        vec![("GET".to_string(), "/api/plugins/stats".to_string())]
    }

    async fn handle_api(&self, _method: &str, _path: &str, _body: Value) -> anyhow::Result<Value> {
        Ok(json!({
            "plugin": "stats",
            "llm_requests": self.requests.load(Ordering::Relaxed),
            "llm_responses": self.responses.load(Ordering::Relaxed),
        }))
    }
}

/// Convenience constructor for registry registration.
pub fn stats_plugin() -> Arc<dyn Plugin> {
    Arc::new(StatsPlugin::new())
}
