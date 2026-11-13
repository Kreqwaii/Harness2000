use anyhow::Result;
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::RwLock;

use super::{HookContext, Plugin};

/// Thread-safe plugin registry. Plugins are compile-time registered (Arc<dyn Plugin>);
/// dynamic loading (dylib/WASM) can layer on top later without changing call sites.
#[derive(Clone, Default)]
pub struct PluginRegistry {
    plugins: Arc<RwLock<Vec<Arc<dyn Plugin>>>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register and on_load a plugin. Duplicate names are rejected.
    pub async fn register(&self, plugin: Arc<dyn Plugin>) -> Result<()> {
        let name = plugin.name().to_string();

        {
            let plugins = self.plugins.read().await;
            if plugins.iter().any(|p| p.name() == name) {
                anyhow::bail!("Plugin already registered: {}", name);
            }
        }

        plugin.on_load()?;
        tracing::info!("Plugin loaded: {} v{}", name, plugin.version());

        self.plugins.write().await.push(plugin);
        Ok(())
    }

    pub async fn list(&self) -> Vec<PluginInfo> {
        self.plugins
            .read()
            .await
            .iter()
            .map(|p| PluginInfo {
                name: p.name().to_string(),
                version: p.version().to_string(),
                routes: p.api_routes(),
            })
            .collect()
    }

    /// Fan out an event to all plugins. Errors are logged, never propagated.
    pub async fn dispatch(&self, context: HookContext) {
        let plugins = self.plugins.read().await.clone();
        for plugin in plugins {
            if let Err(e) = plugin.on_event(&context).await {
                tracing::warn!("Plugin {} hook error: {}", plugin.name(), e);
            }
        }
    }

    /// Route a JSON API call to the plugin that owns the path prefix.
    pub async fn handle_api(&self, method: &str, path: &str, body: Value) -> Result<Value> {
        let plugins = self.plugins.read().await.clone();

        for plugin in plugins {
            for (_, route) in plugin.api_routes() {
                if path_starts_with(path, &route) {
                    return plugin.handle_api(method, path, body).await;
                }
            }
        }

        anyhow::bail!("No plugin handles path: {}", path)
    }

    /// on_unload all plugins (shutdown sequence).
    pub async fn unload_all(&self) {
        let plugins = self.plugins.read().await.clone();
        for plugin in plugins {
            if let Err(e) = plugin.on_unload() {
                tracing::warn!("Plugin {} unload error: {}", plugin.name(), e);
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PluginInfo {
    pub name: String,
    pub version: String,
    pub routes: Vec<(String, String)>,
}

fn path_starts_with(path: &str, prefix: &str) -> bool {
    let path = path.trim_end_matches('/');
    let prefix = prefix.trim_end_matches('/');
    path.starts_with(prefix)
}
