use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};

use super::path_guard::resolve_path;
use super::{Tool, ToolContext, ToolResult};

/// read_file: full file or a line range (model decides, no limits).
pub struct ReadFileTool;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a text file. Without start_line/end_line reads the whole file (any size). With a range returns only lines start_line..=end_line (1-based, inclusive).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path (absolute, or relative to workspace)"},
                        "start_line": {"type": "integer", "description": "First line to read (1-based). Omit to read the whole file."},
                        "end_line": {"type": "integer", "description": "Last line to read (inclusive). Omit to read until end."}
                    },
                    "required": ["path"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        let parsed: ReadArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolResult::err(format!("Invalid arguments: {}", e)),
        };

        let path = match resolve_path(&parsed.path, ctx) {
            Ok(p) => p,
            Err(e) => return ToolResult::err(e),
        };

        // Blocking file IO off the async runtime; files can be large.
        let read = tokio::task::spawn_blocking(move || {
            let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
            let selected: String = match (parsed.start_line, parsed.end_line) {
                (None, None) => text,
                (start, end) => {
                    let first = start.unwrap_or(1).max(1);
                    let last = end.unwrap_or(usize::MAX);
                    if last < first {
                        return Err(format!("end_line ({}) is before start_line ({})", last, first));
                    }
                    text.lines()
                        .enumerate()
                        .filter(|(i, _)| i + 1 >= first && i + 1 <= last)
                        .map(|(_, l)| l)
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            };
            Ok(selected)
        })
        .await;

        match read {
            Ok(Ok(content)) => ToolResult::ok(content),
            Ok(Err(e)) => ToolResult::err(format!("read_file failed: {}", e)),
            Err(e) => ToolResult::err(format!("read_file task failed: {}", e)),
        }
    }
}

/// write_file: full overwrite, or replace a line range in an existing file.
pub struct WriteFileTool;

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

#[async_trait]
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }

    fn definition(&self) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Write to a file. Without start_line/end_line: create the file or fully overwrite it with content. With a range: replace only lines start_line..=end_line (1-based, inclusive) in the existing file with content; use end_line = start_line to insert lines.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "File path (absolute, or relative to workspace)"},
                        "content": {"type": "string", "description": "New content (whole file, or replacement for the line range)"},
                        "start_line": {"type": "integer", "description": "First line to replace (1-based). Omit for full overwrite."},
                        "end_line": {"type": "integer", "description": "Last line to replace (inclusive). Omit for full overwrite."}
                    },
                    "required": ["path", "content"]
                }
            }
        })
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> ToolResult {
        let parsed: WriteArgs = match serde_json::from_value(args) {
            Ok(a) => a,
            Err(e) => return ToolResult::err(format!("Invalid arguments: {}", e)),
        };

        let path = match resolve_path(&parsed.path, ctx) {
            Ok(p) => p,
            Err(e) => return ToolResult::err(e),
        };

        let result = tokio::task::spawn_blocking(move || -> Result<String, String> {
            match (parsed.start_line, parsed.end_line) {
                (None, None) => {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    let byte_len = parsed.content.len();
                    std::fs::write(&path, parsed.content).map_err(|e| e.to_string())?;
                    Ok(format!("wrote {} bytes to {}", byte_len, path.display()))
                }
                (start, end) => {
                    let first = start.unwrap_or(1).max(1);
                    let last = end.unwrap_or(usize::MAX);
                    if last < first {
                        return Err(format!("end_line ({}) is before start_line ({})", last, first));
                    }
                    let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    let total = text.lines().count();
                    if first > total + 1 {
                        return Err(format!("start_line ({}) is beyond end of file ({} lines)", first, total));
                    }
                    let mut out: Vec<&str> = Vec::new();
                    let mut replaced = false;
                    for (i, line) in text.lines().enumerate() {
                        let n = i + 1;
                        if n == first {
                            replaced = true;
                            for l in parsed.content.lines() {
                                out.push(l);
                            }
                        }
                        if n < first || n > last {
                            out.push(line);
                        }
                    }
                    // Range beyond EOF: append at the end.
                    if !replaced {
                        if out.last().map(|l| !l.is_empty()).unwrap_or(false) {
                            out.push("");
                        }
                        for l in parsed.content.lines() {
                            out.push(l);
                        }
                    }
                    std::fs::write(&path, out.join("\n") + "\n").map_err(|e| e.to_string())?;
                    Ok(format!("replaced lines {}..={} in {} ({} lines total now)", first, last, path.display(), out.len()))
                }
            }
        })
        .await;

        match result {
            Ok(Ok(msg)) => ToolResult::ok(msg),
            Ok(Err(e)) => ToolResult::err(format!("write_file failed: {}", e)),
            Err(e) => ToolResult::err(format!("write_file task failed: {}", e)),
        }
    }
}
