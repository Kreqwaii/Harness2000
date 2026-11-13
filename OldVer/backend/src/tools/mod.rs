mod fs_tools;
mod path_guard;
mod shell_tools;

use async_trait::async_trait;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

pub use fs_tools::{ReadFileTool, WriteFileTool};
pub use shell_tools::{BgProcess, BgTerminalTool, PowerShellTool};

/// How file tools resolve paths for an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolMode {
    /// Paths must stay inside the project workspace folder.
    Standard,
    /// Full disk access.
    Omni,
}

impl ToolMode {
    /// Only the exact `omni` opt-in grants full disk access: an unknown or empty
    /// value must fall back to the workspace guard, never widen it.
    pub fn from_str(s: &str) -> Self {
        match s {
            "omni" => ToolMode::Omni,
            _ => ToolMode::Standard,
        }
    }
}

/// Per-execution context for a tool call.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub mode: ToolMode,
    pub workspace_root: Option<PathBuf>,
}

/// Result of a tool execution, sent back to the model as a tool message.
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub content: String,
    pub is_error: bool,
}

impl ToolResult {
    pub fn ok(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: false }
    }
    pub fn err(content: impl Into<String>) -> Self {
        Self { content: content.into(), is_error: true }
    }
}

/// A tool exposed to the model.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    /// OpenAI function definition (name, description, parameters JSON schema).
    fn definition(&self) -> Value;
    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult;
}

/// Shared state for background terminal processes, alive across requests.
#[derive(Default)]
pub struct BgTerminalManager {
    pub processes: Mutex<HashMap<String, BgProcess>>,
}

/// Registry of tools available to agents.
#[derive(Clone)]
pub struct ToolRegistry {
    tools: Arc<Vec<Box<dyn Tool>>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        let tools: Vec<Box<dyn Tool>> = vec![
            Box::new(ReadFileTool),
            Box::new(WriteFileTool),
            Box::new(PowerShellTool),
            Box::new(BgTerminalTool::new()),
        ];
        Self { tools: Arc::new(tools) }
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools.iter().map(|t| t.definition()).collect()
    }

    pub async fn execute(&self, name: &str, args: Value, ctx: &ToolContext) -> ToolResult {
        match self.tools.iter().find(|t| t.name() == name) {
            Some(tool) => tool.execute(args, ctx).await,
            None => ToolResult::err(format!("Unknown tool: {}", name)),
        }
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}
