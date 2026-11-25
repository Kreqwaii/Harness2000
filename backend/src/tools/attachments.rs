use std::path::{Path, PathBuf};
use std::time::Instant;

use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::tools::files::decode_file_bytes;
use crate::tools::job_object::{resolve_tool_path, strip_verbatim_prefix};
use crate::tools::powershell::{exec_powershell_with_pool, WarmPowershellPool};

pub const DEFAULT_ATTACH_FILE_MAX_BYTES: usize = 128 * 1024;
pub const HARD_ATTACH_FILE_MAX_BYTES: usize = 512 * 1024;
pub const DEFAULT_ATTACH_CMD_MAX_BYTES: usize = 64 * 1024;
pub const HARD_ATTACH_CMD_MAX_BYTES: usize = 256 * 1024;
pub const DEFAULT_ATTACH_CMD_TIMEOUT_MS: u64 = 30_000;
pub const HARD_ATTACH_CMD_TIMEOUT_MS: u64 = 120_000;
pub const MIN_ATTACH_CMD_TIMEOUT_MS: u64 = 100;
pub const TOTAL_ATTACHMENTS_MAX_BYTES: usize = 512 * 1024;
pub const MAX_ATTACH_FILES: usize = 32;
pub const MAX_ATTACH_COMMANDS: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachFileSpec {
    pub path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
    pub tail_lines: Option<usize>,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachCommandSpec {
    pub command: String,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
    pub max_bytes: usize,
}

#[derive(Debug, Clone)]
pub struct CollectedAttachments {
    pub xml_block: String,
    pub summary: String,
    #[allow(dead_code)]
    pub file_count: usize,
    #[allow(dead_code)]
    pub command_count: usize,
    #[allow(dead_code)]
    pub total_bytes: usize,
}

enum FileReadOutcome {
    Empty {
        display_path: String,
    },
    Binary {
        display_path: String,
        byte_len: usize,
    },
    Text {
        display_path: String,
        lines_attr: String,
        body: String,
        original_bytes: usize,
    },
    Error {
        display_path: String,
        error: String,
    },
}

struct CommandRunOutcome {
    command: String,
    display_cwd: String,
    duration_ms: u64,
    exit_code: Option<i32>,
    body: String,
    error: Option<String>,
}

/// Parses `attach_files` from `Spawn_Subagent` tool arguments.
/// Accepts either plain string paths or `{ path, start_line?, end_line?, tail_lines?, max_bytes? }` objects.
pub fn parse_attach_files(args: &Value) -> Result<Vec<AttachFileSpec>, String> {
    let Some(raw) = args.get("attach_files") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let arr = raw
        .as_array()
        .ok_or_else(|| "Invalid 'attach_files': expected an array".to_string())?;
    if arr.len() > MAX_ATTACH_FILES {
        return Err(format!(
            "Too many 'attach_files' entries ({}): maximum is {MAX_ATTACH_FILES}",
            arr.len()
        ));
    }

    let mut specs = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        match item {
            Value::String(raw_path) => {
                let path = raw_path.trim();
                if path.is_empty() {
                    return Err(format!(
                        "Invalid 'attach_files[{idx}]': path must be a non-empty string"
                    ));
                }
                specs.push(AttachFileSpec {
                    path: path.to_string(),
                    start_line: None,
                    end_line: None,
                    tail_lines: None,
                    max_bytes: DEFAULT_ATTACH_FILE_MAX_BYTES,
                });
            }
            Value::Object(obj) => {
                let path = obj
                    .get("path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("Invalid 'attach_files[{idx}]': missing non-empty 'path'")
                    })?;
                let start_line = parse_opt_positive_usize(
                    obj.get("start_line"),
                    &format!("attach_files[{idx}].start_line"),
                )?;
                let end_line = parse_opt_positive_usize(
                    obj.get("end_line"),
                    &format!("attach_files[{idx}].end_line"),
                )?;
                let tail_lines = parse_opt_positive_usize(
                    obj.get("tail_lines"),
                    &format!("attach_files[{idx}].tail_lines"),
                )?;
                if let (Some(s), Some(e)) = (start_line, end_line) {
                    if e < s {
                        return Err(format!(
                            "Invalid 'attach_files[{idx}]': end_line ({e}) is less than start_line ({s})"
                        ));
                    }
                }
                let max_bytes = parse_opt_positive_usize(
                    obj.get("max_bytes"),
                    &format!("attach_files[{idx}].max_bytes"),
                )?
                .unwrap_or(DEFAULT_ATTACH_FILE_MAX_BYTES)
                .clamp(1, HARD_ATTACH_FILE_MAX_BYTES);

                specs.push(AttachFileSpec {
                    path: path.to_string(),
                    start_line,
                    end_line,
                    tail_lines,
                    max_bytes,
                });
            }
            _ => {
                return Err(format!(
                    "Invalid 'attach_files[{idx}]': expected a file path string or object"
                ));
            }
        }
    }
    Ok(specs)
}

/// Parses `attach_commands` from `Spawn_Subagent` tool arguments.
/// Accepts either plain command strings or `{ command, cwd?, timeout_ms?, max_bytes? }` objects.
pub fn parse_attach_commands(args: &Value) -> Result<Vec<AttachCommandSpec>, String> {
    let Some(raw) = args.get("attach_commands") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let arr = raw
        .as_array()
        .ok_or_else(|| "Invalid 'attach_commands': expected an array".to_string())?;
    if arr.len() > MAX_ATTACH_COMMANDS {
        return Err(format!(
            "Too many 'attach_commands' entries ({}): maximum is {MAX_ATTACH_COMMANDS}",
            arr.len()
        ));
    }

    let mut specs = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        match item {
            Value::String(raw_cmd) => {
                let command = raw_cmd.trim();
                if command.is_empty() {
                    return Err(format!(
                        "Invalid 'attach_commands[{idx}]': command must be a non-empty string"
                    ));
                }
                specs.push(AttachCommandSpec {
                    command: command.to_string(),
                    cwd: None,
                    timeout_ms: DEFAULT_ATTACH_CMD_TIMEOUT_MS,
                    max_bytes: DEFAULT_ATTACH_CMD_MAX_BYTES,
                });
            }
            Value::Object(obj) => {
                let command = obj
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("Invalid 'attach_commands[{idx}]': missing non-empty 'command'")
                    })?;
                let cwd = match obj.get("cwd") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(s)) => {
                        let trimmed = s.trim();
                        if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.to_string())
                        }
                    }
                    Some(_) => {
                        return Err(format!(
                            "Invalid 'attach_commands[{idx}].cwd': expected a string"
                        ));
                    }
                };
                let timeout_ms = parse_opt_positive_u64(
                    obj.get("timeout_ms"),
                    &format!("attach_commands[{idx}].timeout_ms"),
                )?
                .unwrap_or(DEFAULT_ATTACH_CMD_TIMEOUT_MS)
                .clamp(MIN_ATTACH_CMD_TIMEOUT_MS, HARD_ATTACH_CMD_TIMEOUT_MS);
                let max_bytes = parse_opt_positive_usize(
                    obj.get("max_bytes"),
                    &format!("attach_commands[{idx}].max_bytes"),
                )?
                .unwrap_or(DEFAULT_ATTACH_CMD_MAX_BYTES)
                .clamp(1, HARD_ATTACH_CMD_MAX_BYTES);

                specs.push(AttachCommandSpec {
                    command: command.to_string(),
                    cwd,
                    timeout_ms,
                    max_bytes,
                });
            }
            _ => {
                return Err(format!(
                    "Invalid 'attach_commands[{idx}]': expected a command string or object"
                ));
            }
        }
    }
    Ok(specs)
}

/// Collects all requested file attachments and command outputs in parallel, enforcing per-item and total byte budgets.
pub async fn collect_attachments(
    file_specs: Vec<AttachFileSpec>,
    cmd_specs: Vec<AttachCommandSpec>,
    effective_cwd: &Path,
    ps_pool: Option<&WarmPowershellPool>,
    cancel_rx: watch::Receiver<bool>,
) -> Result<Option<CollectedAttachments>, String> {
    collect_attachments_with_budget(
        file_specs,
        cmd_specs,
        effective_cwd,
        ps_pool,
        cancel_rx,
        TOTAL_ATTACHMENTS_MAX_BYTES,
    )
    .await
}

pub(crate) async fn collect_attachments_with_budget(
    file_specs: Vec<AttachFileSpec>,
    cmd_specs: Vec<AttachCommandSpec>,
    effective_cwd: &Path,
    ps_pool: Option<&WarmPowershellPool>,
    cancel_rx: watch::Receiver<bool>,
    total_budget_bytes: usize,
) -> Result<Option<CollectedAttachments>, String> {
    if file_specs.is_empty() && cmd_specs.is_empty() {
        return Ok(None);
    }

    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    let file_count = file_specs.len();
    let command_count = cmd_specs.len();

    let mut file_join_set: JoinSet<(usize, usize, FileReadOutcome)> = JoinSet::new();
    for (idx, spec) in file_specs.into_iter().enumerate() {
        let cwd_owned = effective_cwd.to_path_buf();
        let max_bytes = spec.max_bytes;
        file_join_set.spawn_blocking(move || {
            let outcome = read_single_attached_file(&cwd_owned, &spec);
            (idx, max_bytes, outcome)
        });
    }

    let mut cmd_join_set: JoinSet<Result<(usize, usize, CommandRunOutcome), String>> = JoinSet::new();
    for (idx, spec) in cmd_specs.into_iter().enumerate() {
        let cwd_owned = effective_cwd.to_path_buf();
        let pool_cloned = ps_pool.cloned();
        let cancel_cloned = cancel_rx.clone();
        let max_bytes = spec.max_bytes;
        cmd_join_set.spawn(async move {
            let outcome =
                run_single_attached_command(&cwd_owned, &spec, pool_cloned.as_ref(), cancel_cloned)
                    .await?;
            Ok((idx, max_bytes, outcome))
        });
    }

    let (file_results, cmd_results) = tokio::join!(
        async {
            let mut items = Vec::with_capacity(file_count);
            while let Some(res) = file_join_set.join_next().await {
                if let Ok(item) = res {
                    items.push(item);
                }
            }
            items.sort_by_key(|(idx, _, _)| *idx);
            items
        },
        async {
            let mut items = Vec::with_capacity(command_count);
            let mut cancelled = false;
            while let Some(res) = cmd_join_set.join_next().await {
                match res {
                    Ok(Ok(item)) => items.push(item),
                    Ok(Err(err)) if err == "[Stopped by user]" => {
                        cancelled = true;
                    }
                    Ok(Err(_)) | Err(_) => {}
                }
            }
            if cancelled {
                return Err("[Stopped by user]".to_string());
            }
            items.sort_by_key(|(idx, _, _)| *idx);
            Ok(items)
        }
    );
    let cmd_results = cmd_results?;

    if *cancel_rx.borrow() {
        return Err("[Stopped by user]".to_string());
    }

    let mut remaining_budget = total_budget_bytes;
    let mut total_attached_bytes = 0usize;
    let mut total_cmd_duration_ms = 0u64;
    let mut blocks: Vec<String> = Vec::with_capacity(file_count + command_count);

    for (_idx, max_bytes, outcome) in file_results {
        match outcome {
            FileReadOutcome::Error {
                display_path,
                error,
            } => {
                blocks.push(format!(
                    "<attached_file path=\"{}\" error=\"{}\"/>",
                    escape_xml_attr(&display_path),
                    escape_xml_attr(&error)
                ));
            }
            FileReadOutcome::Empty { display_path } => {
                blocks.push(format!(
                    "<attached_file path=\"{}\" lines=\"0-0/0\" bytes=\"0\">\n(empty file)\n</attached_file>",
                    escape_xml_attr(&display_path)
                ));
            }
            FileReadOutcome::Binary {
                display_path,
                byte_len,
            } => {
                blocks.push(format!(
                    "<attached_file path=\"{}\" bytes=\"{byte_len}\">\n[skipped binary file, {byte_len} bytes]\n</attached_file>",
                    escape_xml_attr(&display_path)
                ));
            }
            FileReadOutcome::Text {
                display_path,
                lines_attr,
                body,
                original_bytes,
            } => {
                let cap = max_bytes.min(remaining_budget);
                let (rendered, used_bytes) = truncate_with_notice(&body, cap, original_bytes);
                remaining_budget = remaining_budget.saturating_sub(used_bytes);
                total_attached_bytes += used_bytes;
                blocks.push(format!(
                    "<attached_file path=\"{}\" lines=\"{}\" bytes=\"{used_bytes}\">\n{}\n</attached_file>",
                    escape_xml_attr(&display_path),
                    escape_xml_attr(&lines_attr),
                    rendered.trim_end_matches('\n')
                ));
            }
        }
    }

    for (_idx, max_bytes, outcome) in cmd_results {
        total_cmd_duration_ms = total_cmd_duration_ms.saturating_add(outcome.duration_ms);
        let orig_bytes = outcome.body.len();
        let cap = max_bytes.min(remaining_budget);
        let (rendered, used_bytes) = if outcome.body.is_empty() {
            (String::new(), 0)
        } else {
            truncate_with_notice(&outcome.body, cap, orig_bytes)
        };
        remaining_budget = remaining_budget.saturating_sub(used_bytes);
        total_attached_bytes += used_bytes;

        let mut attrs = format!(
            "cmd=\"{}\" cwd=\"{}\"",
            escape_xml_attr(&outcome.command),
            escape_xml_attr(&outcome.display_cwd)
        );
        if let Some(code) = outcome.exit_code {
            attrs.push_str(&format!(" exit_code=\"{code}\""));
        }
        attrs.push_str(&format!(" duration_ms=\"{}\"", outcome.duration_ms));
        if let Some(ref err) = outcome.error {
            attrs.push_str(&format!(" error=\"{}\"", escape_xml_attr(err)));
        }

        if rendered.trim().is_empty() && outcome.error.is_some() {
            blocks.push(format!("<attached_command {attrs}/>"));
        } else {
            let body_display = if rendered.is_empty() {
                "(no output)"
            } else {
                rendered.trim_end_matches('\n')
            };
            blocks.push(format!(
                "<attached_command {attrs}>\n{body_display}\n</attached_command>"
            ));
        }
    }

    let summary = format_attachments_summary(
        file_count,
        command_count,
        total_attached_bytes,
        total_cmd_duration_ms,
    );
    let xml_block = format!(
        "<attachments summary=\"{}\">\n{}\n</attachments>",
        escape_xml_attr(&summary),
        blocks.join("\n")
    );

    Ok(Some(CollectedAttachments {
        xml_block,
        summary,
        file_count,
        command_count,
        total_bytes: total_attached_bytes,
    }))
}

fn read_single_attached_file(effective_cwd: &Path, spec: &AttachFileSpec) -> FileReadOutcome {
    let resolved = resolve_tool_path(effective_cwd, &spec.path);
    let display_path = strip_verbatim_prefix(&resolved);

    let meta = match std::fs::metadata(&resolved) {
        Ok(m) => m,
        Err(e) => {
            return FileReadOutcome::Error {
                display_path,
                error: format!("Cannot access file: {e}"),
            };
        }
    };
    if meta.is_dir() {
        return FileReadOutcome::Error {
            display_path,
            error: "Path is a directory".to_string(),
        };
    }

    let bytes = match std::fs::read(&resolved) {
        Ok(b) => b,
        Err(e) => {
            return FileReadOutcome::Error {
                display_path,
                error: format!("Failed to read file: {e}"),
            };
        }
    };
    if bytes.is_empty() {
        return FileReadOutcome::Empty { display_path };
    }

    let text = match decode_file_bytes(&bytes, &display_path) {
        Ok(t) => t,
        Err(_) => {
            return FileReadOutcome::Binary {
                display_path,
                byte_len: bytes.len(),
            };
        }
    };
    if text.is_empty() {
        return FileReadOutcome::Empty { display_path };
    }

    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return FileReadOutcome::Empty { display_path };
    }

    let total_lines = lines.len();
    let (win_start, win_end) = if let Some(tail) = spec.tail_lines {
        let start = total_lines.saturating_sub(tail) + 1;
        (start.max(1), total_lines)
    } else {
        let start = spec.start_line.unwrap_or(1);
        if start > total_lines {
            return FileReadOutcome::Error {
                display_path,
                error: format!("start_line ({start}) exceeds total lines ({total_lines})"),
            };
        }
        let end = spec.end_line.unwrap_or(total_lines).min(total_lines);
        (start, end)
    };

    let mut body = String::new();
    for line_num in win_start..=win_end {
        let line = lines[line_num - 1];
        body.push_str(&format!("{line_num}: {line}\n"));
    }

    let original_bytes = body.len();
    FileReadOutcome::Text {
        display_path,
        lines_attr: format!("{win_start}-{win_end}/{total_lines}"),
        body,
        original_bytes,
    }
}

async fn run_single_attached_command(
    effective_cwd: &Path,
    spec: &AttachCommandSpec,
    ps_pool: Option<&WarmPowershellPool>,
    cancel_rx: watch::Receiver<bool>,
) -> Result<CommandRunOutcome, String> {
    let resolved_cwd: PathBuf = match spec.cwd.as_deref() {
        Some(raw) => resolve_tool_path(effective_cwd, raw),
        None => effective_cwd.to_path_buf(),
    };
    let display_cwd = strip_verbatim_prefix(&resolved_cwd);

    let mut cmd_args = json!({
        "command": spec.command,
        "timeout_ms": spec.timeout_ms,
    });
    if let Some(ref cwd) = spec.cwd {
        cmd_args["cwd"] = json!(cwd);
    }

    let start = Instant::now();
    match exec_powershell_with_pool(effective_cwd, &cmd_args, cancel_rx, ps_pool).await {
        Ok((formatted, _is_err)) => {
            let duration_ms = start.elapsed().as_millis() as u64;
            let (exit_code, body) = parse_powershell_formatted_output(&formatted);
            Ok(CommandRunOutcome {
                command: spec.command.clone(),
                display_cwd,
                duration_ms,
                exit_code,
                body,
                error: None,
            })
        }
        Err(err) => {
            if err == "[Stopped by user]" {
                return Err(err);
            }
            let duration_ms = start.elapsed().as_millis() as u64;
            let (err_headline, partial_body) = split_powershell_error(&err);
            Ok(CommandRunOutcome {
                command: spec.command.clone(),
                display_cwd,
                duration_ms,
                exit_code: None,
                body: partial_body,
                error: Some(err_headline),
            })
        }
    }
}

fn parse_powershell_formatted_output(formatted: &str) -> (Option<i32>, String) {
    let mut lines = formatted.splitn(3, '\n');
    let first = lines.next().unwrap_or("");
    let second = lines.next().unwrap_or("");
    let rest = lines.next().unwrap_or("");

    if let Some(after_prefix) = first.strip_prefix("Exit code: ") {
        let code = after_prefix
            .split_whitespace()
            .next()
            .and_then(|tok| tok.parse::<i32>().ok());
        if second.starts_with("Working directory: ") {
            return (code, rest.to_string());
        }
    }
    (None, formatted.to_string())
}

fn split_powershell_error(err: &str) -> (String, String) {
    let mut lines = err.splitn(3, '\n');
    let first = lines.next().unwrap_or(err).trim().to_string();
    let second = lines.next().unwrap_or("");
    let rest = lines.next().unwrap_or("");
    if second.starts_with("Working directory: ") && !rest.is_empty() {
        (first, rest.to_string())
    } else if !second.is_empty() {
        let combined = if rest.is_empty() {
            second.to_string()
        } else {
            format!("{second}\n{rest}")
        };
        (first, combined)
    } else {
        (first, String::new())
    }
}

fn truncate_with_notice(text: &str, max_bytes: usize, original_bytes: usize) -> (String, usize) {
    if text.len() <= max_bytes {
        return (text.to_string(), text.len());
    }
    let cut = floor_char_boundary(text, max_bytes);
    let prefix = &text[..cut];
    let notice = format!("[... truncated: showed {cut} of {original_bytes} bytes ...]");
    if prefix.is_empty() {
        (notice, 0)
    } else if prefix.ends_with('\n') {
        (format!("{prefix}{notice}"), cut)
    } else {
        (format!("{prefix}\n{notice}"), cut)
    }
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn escape_xml_attr(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#13;"),
            '\n' => out.push_str("&#10;"),
            other => out.push(other),
        }
    }
    out
}

fn format_bytes_human(bytes: usize) -> String {
    if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn format_attachments_summary(
    file_count: usize,
    command_count: usize,
    total_bytes: usize,
    total_cmd_duration_ms: u64,
) -> String {
    let mut parts = Vec::new();
    if file_count > 0 {
        let label = if file_count == 1 { "file" } else { "files" };
        parts.push(format!(
            "{file_count} {label} ({})",
            format_bytes_human(total_bytes)
        ));
    }
    if command_count > 0 {
        let label = if command_count == 1 { "cmd" } else { "cmds" };
        if file_count == 0 {
            parts.push(format!(
                "{command_count} {label} ({}, {total_cmd_duration_ms}ms)",
                format_bytes_human(total_bytes)
            ));
        } else {
            parts.push(format!("{command_count} {label} ({total_cmd_duration_ms}ms)"));
        }
    }
    parts.join(", ")
}

fn parse_opt_positive_usize(raw: Option<&Value>, field: &str) -> Result<Option<usize>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let n = val
        .as_u64()
        .ok_or_else(|| format!("Invalid '{field}': expected a positive integer"))?;
    if n == 0 {
        return Err(format!("Invalid '{field}': must be >= 1"));
    }
    usize::try_from(n)
        .map(Some)
        .map_err(|_| format!("Invalid '{field}': value too large"))
}

fn parse_opt_positive_u64(raw: Option<&Value>, field: &str) -> Result<Option<u64>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let n = val
        .as_u64()
        .ok_or_else(|| format!("Invalid '{field}': expected a positive integer"))?;
    if n == 0 {
        return Err(format!("Invalid '{field}': must be >= 1"));
    }
    Ok(Some(n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use uuid::Uuid;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness2000_attachments_{label}_{}",
            Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parses_string_and_object_attach_files_and_commands() {
        let args = json!({
            "attach_files": [
                "src/main.rs",
                {
                    "path": "logs/app.log",
                    "tail_lines": 50,
                    "max_bytes": 4096
                },
                {
                    "path": "src/lib.rs",
                    "start_line": 10,
                    "end_line": 25
                }
            ],
            "attach_commands": [
                "git status --short",
                {
                    "command": "cargo --version",
                    "cwd": "backend",
                    "timeout_ms": 5000,
                    "max_bytes": 2048
                }
            ]
        });

        let files = parse_attach_files(&args).expect("parse files");
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path, "src/main.rs");
        assert_eq!(files[0].max_bytes, DEFAULT_ATTACH_FILE_MAX_BYTES);
        assert_eq!(files[1].path, "logs/app.log");
        assert_eq!(files[1].tail_lines, Some(50));
        assert_eq!(files[1].max_bytes, 4096);
        assert_eq!(files[2].start_line, Some(10));
        assert_eq!(files[2].end_line, Some(25));

        let cmds = parse_attach_commands(&args).expect("parse cmds");
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].command, "git status --short");
        assert_eq!(cmds[0].timeout_ms, DEFAULT_ATTACH_CMD_TIMEOUT_MS);
        assert_eq!(cmds[1].command, "cargo --version");
        assert_eq!(cmds[1].cwd.as_deref(), Some("backend"));
        assert_eq!(cmds[1].timeout_ms, 5000);
        assert_eq!(cmds[1].max_bytes, 2048);
    }

    #[tokio::test]
    async fn collects_full_slice_tail_missing_and_binary_files() {
        let dir = make_temp_dir("files");
        let sample = dir.join("sample.txt");
        let content = (1..=10)
            .map(|i| format!("line-{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&sample, content).unwrap();

        let bin = dir.join("blob.bin");
        fs::write(&bin, [0x89u8, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02]).unwrap();

        let specs = vec![
            AttachFileSpec {
                path: "sample.txt".to_string(),
                start_line: None,
                end_line: None,
                tail_lines: None,
                max_bytes: DEFAULT_ATTACH_FILE_MAX_BYTES,
            },
            AttachFileSpec {
                path: "sample.txt".to_string(),
                start_line: Some(3),
                end_line: Some(5),
                tail_lines: None,
                max_bytes: DEFAULT_ATTACH_FILE_MAX_BYTES,
            },
            AttachFileSpec {
                path: "sample.txt".to_string(),
                start_line: None,
                end_line: None,
                tail_lines: Some(2),
                max_bytes: DEFAULT_ATTACH_FILE_MAX_BYTES,
            },
            AttachFileSpec {
                path: "does_not_exist.txt".to_string(),
                start_line: None,
                end_line: None,
                tail_lines: None,
                max_bytes: DEFAULT_ATTACH_FILE_MAX_BYTES,
            },
            AttachFileSpec {
                path: "blob.bin".to_string(),
                start_line: None,
                end_line: None,
                tail_lines: None,
                max_bytes: DEFAULT_ATTACH_FILE_MAX_BYTES,
            },
        ];

        let (_tx, cancel_rx) = watch::channel(false);
        let collected = collect_attachments(specs, Vec::new(), &dir, None, cancel_rx)
            .await
            .expect("collect ok")
            .expect("some attachments");

        assert_eq!(collected.file_count, 5);
        assert_eq!(collected.command_count, 0);
        assert!(collected.xml_block.contains("lines=\"1-10/10\""));
        assert!(collected.xml_block.contains("1: line-1"));
        assert!(collected.xml_block.contains("lines=\"3-5/10\""));
        assert!(collected.xml_block.contains("3: line-3\n4: line-4\n5: line-5"));
        assert!(collected.xml_block.contains("lines=\"9-10/10\""));
        assert!(collected.xml_block.contains("9: line-9\n10: line-10"));
        assert!(collected.xml_block.contains("error=\"Cannot access file:"));
        assert!(collected
            .xml_block
            .contains("[skipped binary file, 7 bytes]"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn enforces_per_file_max_bytes_and_total_budget() {
        let dir = make_temp_dir("budget");
        fs::write(dir.join("a.txt"), "привет мир ".repeat(40)).unwrap();
        fs::write(dir.join("b.txt"), "abcdef0123456789".repeat(40)).unwrap();

        let specs = vec![
            AttachFileSpec {
                path: "a.txt".to_string(),
                start_line: None,
                end_line: None,
                tail_lines: None,
                max_bytes: 50,
            },
            AttachFileSpec {
                path: "b.txt".to_string(),
                start_line: None,
                end_line: None,
                tail_lines: None,
                max_bytes: 200,
            },
        ];

        let (_tx, cancel_rx) = watch::channel(false);
        let collected = collect_attachments_with_budget(specs, Vec::new(), &dir, None, cancel_rx, 80)
            .await
            .expect("collect ok")
            .expect("some attachments");

        assert!(collected.total_bytes <= 80);
        assert!(collected.xml_block.contains("[... truncated: showed "));
        // Ensure valid UTF-8 boundary truncation didn't panic on Cyrillic characters
        assert!(collected.xml_block.contains("1: привет"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn collects_attach_commands_output_truncation_and_timeout() {
        let dir = make_temp_dir("cmds");
        let cmds = vec![
            AttachCommandSpec {
                command: "Write-Output 'hello-attach-cmd'".to_string(),
                cwd: None,
                timeout_ms: 10_000,
                max_bytes: 1024,
            },
            AttachCommandSpec {
                command: "Write-Output ('x' * 300)".to_string(),
                cwd: None,
                timeout_ms: 10_000,
                max_bytes: 40,
            },
            AttachCommandSpec {
                command: "Start-Sleep -Seconds 5".to_string(),
                cwd: None,
                timeout_ms: 300,
                max_bytes: 1024,
            },
        ];

        let (_tx, cancel_rx) = watch::channel(false);
        let collected = collect_attachments(Vec::new(), cmds, &dir, None, cancel_rx)
            .await
            .expect("collect ok")
            .expect("some attachments");

        assert_eq!(collected.command_count, 3);
        assert!(collected.xml_block.contains("hello-attach-cmd"));
        assert!(collected.xml_block.contains("exit_code=\"0\""));
        assert!(collected.xml_block.contains("[... truncated: showed 40 of "));
        assert!(collected.xml_block.contains("timed out after 300ms"));

        let _ = fs::remove_dir_all(&dir);
    }
}
