use anyhow::Result;
use async_trait::async_trait;
use serde_json::Value;

use crate::events::HarnessEvent;

/// Context passed to plugin hooks. Read-only view of the event.
pub struct HookContext {
    pub event: HookEvent,
}

/// Events plugins can hook into.
#[derive(Debug, Clone)]
pub enum HookEvent {
    /// A message is about to be sent to an LLM provider.
    BeforeLlmRequest { agent_id: String, model: String },
    /// LLM reply fully received and persisted.
    AfterLlmResponse {
        agent_id: String,
        content: String,
        thinking: Option<String>,
    },
    /// Internal harness event (agent status change, etc).
    HarnessEvent(HarnessEvent),
}

/// Plugin trait. Implement this to add behavior to the harness.
///
/// A plugin never blocks the main flow: hook errors are logged and skipped.
#[async_trait]
pub trait Plugin: Send + Sync {
    /// Unique plugin name (shown in the Plugin Manager panel).
    fn name(&self) -> &str;

    /// Plugin version string.
    fn version(&self) -> &str;

    /// Called once when the plugin is loaded.
    fn on_load(&self) -> Result<()> {
        Ok(())
    }

    /// Called once before shutdown.
    fn on_unload(&self) -> Result<()> {
        Ok(())
    }

    /// Generic event hook. Default: no-op.
    async fn on_event(&self, _context: &HookContext) -> Result<()> {
        Ok(())
    }

    /// Optional plugin-provided API route descriptors, e.g.
    /// ("GET", "/api/plugins/myplugin/data"). Returned routes are mounted by
    /// the harness at startup as JSON passthrough endpoints.
    fn api_routes(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Handle a JSON request directed at one of this plugin's API routes.
    async fn handle_api(&self, _method: &str, _path: &str, _body: Value) -> Result<Value> {
        Ok(Value::Null)
    }
}

pub mod builtin;
pub mod registry;

pub use registry::PluginRegistry;
