use std::path::{Path, PathBuf};

use super::{ToolContext, ToolMode};

/// Errors when a path escapes the workspace in Standard mode.
pub fn resolve_path(raw: &str, ctx: &ToolContext) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("path must not be empty".to_string());
    }

    let path = Path::new(raw);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match &ctx.workspace_root {
            Some(root) => root.join(path),
            None => return Err(format!("relative path '{}' requires a workspace (bind the agent to a project or use Omni mode)", raw)),
        }
    };

    if ctx.mode == ToolMode::Standard {
        let root = match &ctx.workspace_root {
            Some(r) => r.clone(),
            // No bound project: there is no workspace to guard, and the powershell
            // tool has full disk access anyway — allow absolute paths so the file
            // tools stay usable; only relative paths remain impossible to resolve.
            None => {
                if path.is_absolute() {
                    return Ok(resolved);
                }
                return Err(format!(
                    "relative path '{}' requires a workspace (bind the agent to a project, use an absolute path, or switch to Omni mode)",
                    raw
                ));
            }
        };
        let root_canon = canonicalize_lossy(&root);
        let path_canon = canonicalize_lossy(&resolved);
        if !path_canon.starts_with(&root_canon) {
            return Err(format!(
                "path '{}' is outside the workspace '{}': switch the agent to Omni mode for full disk access",
                raw,
                root.display()
            ));
        }
    }

    Ok(resolved)
}

/// Canonicalize existing paths; for not-yet-existing ones canonicalize the
/// deepest existing ancestor and append the rest, so new files are checked too.
fn canonicalize_lossy(path: &Path) -> PathBuf {
    match path.canonicalize() {
        Ok(p) => p,
        Err(_) => {
            let mut existing = path.to_path_buf();
            let mut tail: Vec<std::ffi::OsString> = Vec::new();
            while !existing.exists() {
                let name = match existing.file_name() {
                    Some(n) => n.to_os_string(),
                    None => break,
                };
                tail.push(name);
                if !existing.pop() {
                    break;
                }
            }
            let mut canon = existing.canonicalize().unwrap_or(existing);
            for part in tail.iter().rev() {
                canon.push(part);
            }
            canon
        }
    }
}
