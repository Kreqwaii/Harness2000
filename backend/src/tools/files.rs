use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::db::file_changes::{
    baseline_from_text, read_file_baseline, FileBaseline, FileDeltaCapture,
};
use crate::snapshots::SnapshotManager;
use crate::tools::job_object::{resolve_tool_path, strip_verbatim_prefix};

const BINARY_PROBE_BYTES: usize = 8192;
const MAX_READ_LINES: usize = 10_000;
const MAX_READ_BYTES: usize = 512 * 1024;
const MAX_TRACKED_DIR_FILES: usize = 200;

/// Reads a text file with line numbers, binary/BOM handling, and line/byte caps.
pub async fn exec_read_file(cwd: &Path, args: &Value) -> Result<String, String> {
    let raw_path = extract_required_string(args, "path")?;
    if raw_path.trim().is_empty() {
        return Err("Missing or empty 'path' argument".to_string());
    }

    let start_line = extract_optional_usize(args, "start_line")?.unwrap_or(1);
    if start_line == 0 {
        return Err("Invalid 'start_line': must be >= 1".to_string());
    }

    let end_line = extract_optional_usize(args, "end_line")?;
    if let Some(end) = end_line {
        if end == 0 {
            return Err("Invalid 'end_line': must be >= 1".to_string());
        }
        if end < start_line {
            return Err(format!(
                "Invalid line range: end_line ({end}) is less than start_line ({start_line})"
            ));
        }
    }

    let resolved = resolve_tool_path(cwd, &raw_path);
    let display_path = strip_verbatim_prefix(&resolved);

    let meta = tokio::fs::metadata(&resolved)
        .await
        .map_err(|e| format!("Cannot access '{display_path}': {e}"))?;
    if meta.is_dir() {
        return Err(format!("Cannot read '{display_path}': path is a directory"));
    }

    let bytes = tokio::fs::read(&resolved)
        .await
        .map_err(|e| format!("Failed to read '{display_path}': {e}"))?;

    if bytes.is_empty() {
        return Ok(format!("File: {display_path} (Empty file, 0 lines)"));
    }

    let text = decode_file_bytes(&bytes, &display_path)?;
    if text.is_empty() {
        return Ok(format!("File: {display_path} (Empty file, 0 lines)"));
    }

    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return Ok(format!("File: {display_path} (Empty file, 0 lines)"));
    }

    let total_lines = lines.len();
    if start_line > total_lines {
        return Err(format!(
            "start_line ({start_line}) exceeds total lines ({total_lines}) in {display_path}"
        ));
    }

    let target_end = end_line.unwrap_or(total_lines).min(total_lines);
    let (body, actual_end, capped_by_limit, single_line_truncated) =
        format_line_window(&lines, start_line, target_end);

    let mut result = format!(
        "File: {display_path} (Showing lines {start_line}-{actual_end} of {total_lines})\n{body}"
    );

    if capped_by_limit {
        result.push_str(&format!(
            "\n[Output truncated at line {actual_end} of {total_lines}. Call Read_File with start_line={} to continue.]",
            actual_end + 1
        ));
    } else if single_line_truncated {
        result.push_str(&format!(
            "\n[Line {actual_end} truncated due to {MAX_READ_BYTES}-byte output limit.]"
        ));
    }

    Ok(result)
}

async fn backup_single_file(
    backup: Option<(&SnapshotManager, &str, i64, Option<&str>)>,
    resolved_path: &Path,
) -> Result<(), String> {
    let Some((snapshots, chat_id, turn_seq, tool_call_id)) = backup else {
        return Ok(());
    };
    if let Some(tid) = tool_call_id.map(str::trim).filter(|s| !s.is_empty()) {
        snapshots
            .backup_file_before_tool_modify(chat_id, turn_seq, tid, resolved_path)
            .await
    } else {
        snapshots
            .backup_file_before_modify(chat_id, turn_seq, resolved_path)
            .await
    }
}

async fn backup_dir_files(
    backup: Option<(&SnapshotManager, &str, i64, Option<&str>)>,
    files: &[PathBuf],
) -> Result<(), String> {
    let Some((snapshots, chat_id, turn_seq, tool_call_id)) = backup else {
        return Ok(());
    };
    if let Some(tid) = tool_call_id.map(str::trim).filter(|s| !s.is_empty()) {
        snapshots
            .backup_dir_files_before_tool_modify(chat_id, turn_seq, tid, files)
            .await
    } else {
        snapshots
            .backup_dir_files_before_modify(chat_id, turn_seq, files)
            .await
    }
}

/// Atomically writes UTF-8 content to a file, creating missing parent directories.
#[cfg(test)]
pub async fn exec_write_file(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64)>,
) -> Result<String, String> {
    exec_write_file_tracked(
        cwd,
        args,
        backup.map(|(s, c, seq)| (s, c, seq, None)),
        None,
    )
    .await
}

/// Atomically writes UTF-8 content to a file and optionally records its before/after delta.
pub async fn exec_write_file_tracked(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64, Option<&str>)>,
    deltas: Option<&mut Vec<FileDeltaCapture>>,
) -> Result<String, String> {
    let raw_path = extract_required_string(args, "path")?;
    if raw_path.trim().is_empty() {
        return Err("Missing or empty 'path' argument".to_string());
    }
    let content = extract_required_string(args, "content")?;

    let resolved = resolve_tool_path(cwd, &raw_path);
    let display_path = strip_verbatim_prefix(&resolved);

    if let Ok(meta) = tokio::fs::metadata(&resolved).await {
        if meta.is_dir() {
            return Err(format!("Cannot write '{display_path}': path is a directory"));
        }
    }

    let before = if deltas.is_some() {
        Some(read_file_baseline(&resolved).await)
    } else {
        None
    };

    backup_single_file(backup, &resolved).await?;

    let parent = resolved
        .parent()
        .ok_or_else(|| format!("Invalid target path '{display_path}': no parent directory"))?;
    if !parent.as_os_str().is_empty() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            format!("Failed to create parent directories for '{display_path}': {e}")
        })?;
    }

    atomic_write_bytes(&resolved, parent, &display_path, content.as_bytes()).await?;

    if let (Some(out), Some(before)) = (deltas, before) {
        out.push(FileDeltaCapture {
            path: resolved.clone(),
            before,
            after: baseline_from_text(&content),
        });
    }

    let byte_count = content.len();
    let line_count = if content.is_empty() {
        0
    } else {
        content.lines().count()
    };

    Ok(format!(
        "Wrote {byte_count} bytes ({line_count} lines) to {display_path}"
    ))
}

struct ParsedEdit {
    target: String,
    replacement: String,
    replace_all: bool,
}

/// Performs single or multi-edit exact/line-ending-tolerant search-and-replace atomically.
#[cfg(test)]
pub async fn exec_edit_file(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64)>,
) -> Result<String, String> {
    exec_edit_file_tracked(
        cwd,
        args,
        backup.map(|(s, c, seq)| (s, c, seq, None)),
        None,
    )
    .await
}

/// Performs single or multi-edit search-and-replace atomically and optionally records its delta.
pub async fn exec_edit_file_tracked(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64, Option<&str>)>,
    deltas: Option<&mut Vec<FileDeltaCapture>>,
) -> Result<String, String> {
    let raw_path = extract_required_string(args, "path")?;
    if raw_path.trim().is_empty() {
        return Err("Missing or empty 'path' argument".to_string());
    }

    let multi_edits = parse_multi_edits(args)?;
    let single_edit = if multi_edits.is_none() {
        let target = extract_required_string(args, "target")?;
        if target.is_empty() {
            return Err("Invalid 'target': must be a non-empty string".to_string());
        }
        let replacement = extract_required_string(args, "replacement")?;
        let replace_all = extract_optional_bool(args, "replace_all")?.unwrap_or(false);
        Some(ParsedEdit {
            target,
            replacement,
            replace_all,
        })
    } else {
        None
    };

    let resolved = resolve_tool_path(cwd, &raw_path);
    let display_path = strip_verbatim_prefix(&resolved);

    if let Ok(meta) = tokio::fs::metadata(&resolved).await {
        if meta.is_dir() {
            return Err(format!("Cannot edit '{display_path}': path is a directory"));
        }
    }

    let original = tokio::fs::read_to_string(&resolved)
        .await
        .map_err(|e| format!("Failed to read '{display_path}': {e}"))?;
    let before = deltas.as_ref().map(|_| baseline_from_text(&original));

    let (updated, response) = if let Some(edits) = multi_edits {
        let edits_len = edits.len();
        let mut current = original;
        let mut total_replacements = 0usize;
        for (idx, edit) in edits.iter().enumerate() {
            let (next, count) = apply_edit(
                &current,
                &edit.target,
                &edit.replacement,
                edit.replace_all,
                &display_path,
            )
            .map_err(|err| format!("Edit #{} failed: {err}", idx + 1))?;
            current = next;
            total_replacements += count;
        }
        (
            current,
            format!("Edited {display_path} ({edits_len} edit(s), {total_replacements} replacement(s))"),
        )
    } else {
        let edit = single_edit.expect("single_edit present when multi_edits is None");
        let (updated, count) = apply_edit(
            &original,
            &edit.target,
            &edit.replacement,
            edit.replace_all,
            &display_path,
        )?;
        (
            updated,
            format!("Edited {display_path} ({count} replacement(s))"),
        )
    };

    backup_single_file(backup, &resolved).await?;

    let parent = resolved
        .parent()
        .ok_or_else(|| format!("Invalid target path '{display_path}': no parent directory"))?;
    atomic_write_bytes(&resolved, parent, &display_path, updated.as_bytes()).await?;

    if let (Some(out), Some(before)) = (deltas, before) {
        out.push(FileDeltaCapture {
            path: resolved.clone(),
            before,
            after: baseline_from_text(&updated),
        });
    }

    Ok(response)
}

fn parse_multi_edits(args: &Value) -> Result<Option<Vec<ParsedEdit>>, String> {
    let Some(edits_val) = args.get("edits") else {
        return Ok(None);
    };
    if edits_val.is_null() {
        return Ok(None);
    }

    let arr = edits_val
        .as_array()
        .ok_or_else(|| "Invalid 'edits': expected an array of edit objects".to_string())?;
    if arr.is_empty() {
        return Err("Invalid 'edits': must be a non-empty array".to_string());
    }

    let mut parsed = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        if !item.is_object() {
            return Err(format!("Invalid edit #{}: expected an object", idx + 1));
        }
        let target = extract_required_string(item, "target")
            .map_err(|err| format!("Invalid edit #{}: {err}", idx + 1))?;
        if target.is_empty() {
            return Err(format!(
                "Invalid edit #{} 'target': must be a non-empty string",
                idx + 1
            ));
        }
        let replacement = extract_required_string(item, "replacement")
            .map_err(|err| format!("Invalid edit #{}: {err}", idx + 1))?;
        let replace_all = extract_optional_bool(item, "replace_all")
            .map_err(|err| format!("Invalid edit #{}: {err}", idx + 1))?
            .unwrap_or(false);
        parsed.push(ParsedEdit {
            target,
            replacement,
            replace_all,
        });
    }

    Ok(Some(parsed))
}

/// Moves or renames a file, symlink, or directory with snapshot backup and cross-drive fallback.
#[cfg(test)]
pub async fn exec_move_file(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64)>,
) -> Result<String, String> {
    exec_move_file_tracked(
        cwd,
        args,
        backup.map(|(s, c, seq)| (s, c, seq, None)),
        None,
    )
    .await
}

/// Moves or renames a file, symlink, or directory and optionally records affected file deltas.
pub async fn exec_move_file_tracked(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64, Option<&str>)>,
    deltas: Option<&mut Vec<FileDeltaCapture>>,
) -> Result<String, String> {
    let raw_src = extract_required_string(args, "source")?;
    if raw_src.trim().is_empty() {
        return Err("Missing or empty 'source' argument".to_string());
    }
    let raw_dst = extract_required_string(args, "destination")?;
    if raw_dst.trim().is_empty() {
        return Err("Missing or empty 'destination' argument".to_string());
    }
    let overwrite = extract_optional_bool(args, "overwrite")?.unwrap_or(false);

    let src_resolved = resolve_tool_path(cwd, &raw_src);
    let dst_resolved = resolve_tool_path(cwd, &raw_dst);
    let src_display = strip_verbatim_prefix(&src_resolved);
    let dst_display = strip_verbatim_prefix(&dst_resolved);

    let src_meta = tokio::fs::symlink_metadata(&src_resolved)
        .await
        .map_err(|e| format!("Cannot access source '{src_display}': {e}"))?;

    let dst_meta = match tokio::fs::symlink_metadata(&dst_resolved).await {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Cannot access destination '{dst_display}': {e}")),
    };

    if src_meta.is_dir() {
        if is_same_or_inside(&dst_resolved, &src_resolved).await {
            return Err(format!(
                "Cannot move directory '{src_display}' into itself ('{dst_display}')"
            ));
        }

        if let Some(ref meta) = dst_meta {
            if !meta.is_dir() {
                return Err(format!(
                    "Cannot move directory '{src_display}' to existing file '{dst_display}'"
                ));
            }
            if !overwrite {
                return Err(format!(
                    "Destination '{dst_display}' already exists; set overwrite=true to replace it"
                ));
            }
        }

        let src_files = collect_files_recursive(&src_resolved).await?;
        let existing_dst_files = if dst_meta.is_some() {
            collect_files_recursive(&dst_resolved).await?
        } else {
            Vec::new()
        };

        let mut tracked_dir_moves: Vec<(PathBuf, PathBuf, FileBaseline, FileBaseline)> = Vec::new();
        let mut tracked_removed_dst: Vec<(PathBuf, FileBaseline)> = Vec::new();
        if deltas.is_some() {
            let mut covered_dst_keys = HashSet::new();
            for src_file in src_files.iter().take(MAX_TRACKED_DIR_FILES) {
                let rel = src_file.strip_prefix(&src_resolved).map_err(|e| {
                    format!(
                        "Failed to compute relative path for '{}': {e}",
                        src_file.display()
                    )
                })?;
                let dst_file = dst_resolved.join(rel);
                covered_dst_keys.insert(path_match_key(&dst_file));
                let src_before = read_file_baseline(src_file).await;
                let dst_before = read_file_baseline(&dst_file).await;
                tracked_dir_moves.push((src_file.clone(), dst_file, src_before, dst_before));
            }

            if dst_meta.is_some() && overwrite {
                for old_dst_file in existing_dst_files
                    .iter()
                    .filter(|p| !covered_dst_keys.contains(&path_match_key(p)))
                    .take(MAX_TRACKED_DIR_FILES)
                {
                    let old_before = read_file_baseline(old_dst_file).await;
                    tracked_removed_dst.push((old_dst_file.clone(), old_before));
                }
            }
        }

        if backup.is_some()
            && (!crate::snapshots::should_skip_backup_path(&src_resolved)
                || !crate::snapshots::should_skip_backup_path(&dst_resolved))
        {
            let mut targets = Vec::with_capacity(src_files.len() * 2 + existing_dst_files.len());
            for src_file in &src_files {
                let rel = src_file.strip_prefix(&src_resolved).map_err(|e| {
                    format!(
                        "Failed to compute relative path for '{}': {e}",
                        src_file.display()
                    )
                })?;
                targets.push(src_file.clone());
                targets.push(dst_resolved.join(rel));
            }
            targets.extend(existing_dst_files.iter().cloned());
            backup_dir_files(backup, &targets).await?;
        }

        ensure_parent_dirs(&dst_resolved, &dst_display).await?;
        if dst_meta.is_some() && overwrite {
            remove_dir_all_clearing_readonly(&dst_resolved)
                .await
                .map_err(|e| format!("Failed to replace existing '{dst_display}': {e}"))?;
        }

        if tokio::fs::rename(&src_resolved, &dst_resolved).await.is_err() {
            copy_dir_recursive(&src_resolved, &dst_resolved).await?;
            remove_dir_all_clearing_readonly(&src_resolved)
                .await
                .map_err(|e| format!("Failed to remove source directory '{src_display}': {e}"))?;
        }

        if let Some(out) = deltas {
            for (src_path, dst_path, src_before, dst_before) in tracked_dir_moves {
                out.push(FileDeltaCapture {
                    path: src_path,
                    before: src_before.clone(),
                    after: FileBaseline::Missing,
                });
                out.push(FileDeltaCapture {
                    path: dst_path,
                    before: dst_before,
                    after: src_before,
                });
            }
            for (old_dst_path, old_dst_before) in tracked_removed_dst {
                out.push(FileDeltaCapture {
                    path: old_dst_path,
                    before: old_dst_before,
                    after: FileBaseline::Missing,
                });
            }
        }

        return Ok(format!("Moved {src_display} -> {dst_display}"));
    }

    if let Some(ref meta) = dst_meta {
        if meta.is_dir() {
            return Err(format!(
                "Cannot move '{src_display}' to '{dst_display}': destination is a directory"
            ));
        }
        if !overwrite {
            return Err(format!(
                "Destination '{dst_display}' already exists; set overwrite=true to replace it"
            ));
        }
        if is_same_exact_file(&src_resolved, &dst_resolved).await {
            return Ok(format!("Moved {src_display} -> {dst_display}"));
        }
    }

    let file_baselines = if deltas.is_some() {
        let src_before = read_file_baseline(&src_resolved).await;
        let dst_before = read_file_baseline(&dst_resolved).await;
        Some((src_before, dst_before))
    } else {
        None
    };

    backup_single_file(backup, &src_resolved).await?;
    backup_single_file(backup, &dst_resolved).await?;

    ensure_parent_dirs(&dst_resolved, &dst_display).await?;
    if dst_meta.is_some() && overwrite {
        clear_readonly(&dst_resolved).await;
    }

    move_file_with_fallback(&src_resolved, &dst_resolved, &src_display, &dst_display).await?;

    if let (Some(out), Some((src_before, dst_before))) = (deltas, file_baselines) {
        out.push(FileDeltaCapture {
            path: src_resolved.clone(),
            before: src_before.clone(),
            after: FileBaseline::Missing,
        });
        out.push(FileDeltaCapture {
            path: dst_resolved.clone(),
            before: dst_before,
            after: src_before,
        });
    }

    Ok(format!("Moved {src_display} -> {dst_display}"))
}

/// Deletes a file, symlink, or (when `recursive=true`) directory with snapshot backup.
#[cfg(test)]
pub async fn exec_delete_file(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64)>,
) -> Result<String, String> {
    exec_delete_file_tracked(
        cwd,
        args,
        backup.map(|(s, c, seq)| (s, c, seq, None)),
        None,
    )
    .await
}

/// Deletes a file, symlink, or directory and optionally records affected file deltas.
pub async fn exec_delete_file_tracked(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64, Option<&str>)>,
    deltas: Option<&mut Vec<FileDeltaCapture>>,
) -> Result<String, String> {
    let raw_path = extract_required_string(args, "path")?;
    if raw_path.trim().is_empty() {
        return Err("Missing or empty 'path' argument".to_string());
    }
    let recursive = extract_optional_bool(args, "recursive")?.unwrap_or(false);

    let resolved = resolve_tool_path(cwd, &raw_path);
    let display_path = strip_verbatim_prefix(&resolved);

    let meta = tokio::fs::symlink_metadata(&resolved)
        .await
        .map_err(|e| format!("Cannot access '{display_path}': {e}"))?;

    if meta.is_dir() {
        if !recursive {
            return Err(format!(
                "Cannot delete directory '{display_path}': set recursive=true to delete a directory"
            ));
        }

        let skip_backup = crate::snapshots::should_skip_backup_path(&resolved);
        let files = if skip_backup {
            Vec::new()
        } else {
            collect_files_recursive(&resolved).await?
        };
        let count = files.len();

        let mut tracked_dir_deletes: Vec<(PathBuf, FileBaseline)> = Vec::new();
        if deltas.is_some() {
            if !skip_backup {
                for file_path in files.iter().take(MAX_TRACKED_DIR_FILES) {
                    let before = read_file_baseline(file_path).await;
                    tracked_dir_deletes.push((file_path.clone(), before));
                }
            } else if let Ok(capped_files) =
                collect_files_recursive_capped(&resolved, MAX_TRACKED_DIR_FILES).await
            {
                for file_path in capped_files {
                    let before = read_file_baseline(&file_path).await;
                    tracked_dir_deletes.push((file_path, before));
                }
            }
        }

        if !skip_backup {
            backup_dir_files(backup, &files).await?;
        }

        remove_dir_all_clearing_readonly(&resolved)
            .await
            .map_err(|e| format!("Failed to delete directory '{display_path}': {e}"))?;

        if let Some(out) = deltas {
            for (path, before) in tracked_dir_deletes {
                out.push(FileDeltaCapture {
                    path,
                    before,
                    after: FileBaseline::Missing,
                });
            }
        }

        if skip_backup {
            return Ok(format!("Deleted directory {display_path}"));
        }
        return Ok(format!(
            "Deleted directory {display_path} ({count} file(s))"
        ));
    }

    let before = if deltas.is_some() {
        Some(read_file_baseline(&resolved).await)
    } else {
        None
    };

    backup_single_file(backup, &resolved).await?;

    clear_readonly(&resolved).await;
    tokio::fs::remove_file(&resolved)
        .await
        .map_err(|e| format!("Failed to delete '{display_path}': {e}"))?;

    if let (Some(out), Some(before)) = (deltas, before) {
        out.push(FileDeltaCapture {
            path: resolved.clone(),
            before,
            after: FileBaseline::Missing,
        });
    }

    Ok(format!("Deleted {display_path}"))
}

async fn ensure_parent_dirs(target: &Path, display_path: &str) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                format!("Failed to create parent directories for '{display_path}': {e}")
            })?;
        }
    }
    Ok(())
}

async fn move_file_with_fallback(
    src: &Path,
    dst: &Path,
    src_display: &str,
    dst_display: &str,
) -> Result<(), String> {
    if tokio::fs::rename(src, dst).await.is_ok() {
        return Ok(());
    }

    let bytes = tokio::fs::read(src)
        .await
        .map_err(|e| format!("Failed to read '{src_display}' for move: {e}"))?;
    let parent = dst
        .parent()
        .ok_or_else(|| format!("Invalid destination path '{dst_display}': no parent directory"))?;
    atomic_write_bytes(dst, parent, dst_display, &bytes).await?;

    clear_readonly(src).await;
    tokio::fs::remove_file(src)
        .await
        .map_err(|e| format!("Copied '{src_display}' to '{dst_display}' but failed to remove source: {e}"))?;
    Ok(())
}

async fn copy_dir_recursive(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    let mut dirs = vec![src_root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let rel = dir
            .strip_prefix(src_root)
            .map_err(|e| format!("Path prefix mismatch during directory move: {e}"))?;
        let target_dir = if rel.as_os_str().is_empty() {
            dst_root.to_path_buf()
        } else {
            dst_root.join(rel)
        };
        tokio::fs::create_dir_all(&target_dir).await.map_err(|e| {
            format!(
                "Failed to create directory '{}': {e}",
                strip_verbatim_prefix(&target_dir)
            )
        })?;

        let mut reader = tokio::fs::read_dir(&dir).await.map_err(|e| {
            format!(
                "Failed to read directory '{}': {e}",
                strip_verbatim_prefix(&dir)
            )
        })?;
        while let Some(entry) = reader
            .next_entry()
            .await
            .map_err(|e| format!("Failed iterating directory: {e}"))?
        {
            let entry_path = entry.path();
            let meta = tokio::fs::symlink_metadata(&entry_path)
                .await
                .map_err(|e| format!("Failed reading metadata for '{}': {e}", entry_path.display()))?;
            if meta.is_dir() {
                dirs.push(entry_path);
            } else {
                let file_rel = entry_path
                    .strip_prefix(src_root)
                    .map_err(|e| format!("Path prefix mismatch: {e}"))?;
                let dst_file = dst_root.join(file_rel);
                let dst_display = strip_verbatim_prefix(&dst_file);
                let bytes = tokio::fs::read(&entry_path).await.map_err(|e| {
                    format!(
                        "Failed reading '{}': {e}",
                        strip_verbatim_prefix(&entry_path)
                    )
                })?;
                let parent = dst_file.parent().unwrap_or(dst_root);
                atomic_write_bytes(&dst_file, parent, &dst_display, &bytes).await?;
            }
        }
    }
    Ok(())
}

async fn collect_files_recursive(root: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let mut reader = tokio::fs::read_dir(&dir).await.map_err(|e| {
            format!(
                "Failed to read directory '{}': {e}",
                strip_verbatim_prefix(&dir)
            )
        })?;
        while let Some(entry) = reader
            .next_entry()
            .await
            .map_err(|e| format!("Failed iterating directory: {e}"))?
        {
            let path = entry.path();
            let meta = tokio::fs::symlink_metadata(&path)
                .await
                .map_err(|e| format!("Failed reading metadata for '{}': {e}", path.display()))?;
            if meta.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }

    Ok(files)
}

async fn collect_files_recursive_capped(
    root: &Path,
    max_files: usize,
) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        if files.len() >= max_files {
            break;
        }
        let mut reader = tokio::fs::read_dir(&dir).await.map_err(|e| {
            format!(
                "Failed to read directory '{}': {e}",
                strip_verbatim_prefix(&dir)
            )
        })?;
        while let Some(entry) = reader
            .next_entry()
            .await
            .map_err(|e| format!("Failed iterating directory: {e}"))?
        {
            if files.len() >= max_files {
                break;
            }
            let path = entry.path();
            let meta = tokio::fs::symlink_metadata(&path)
                .await
                .map_err(|e| format!("Failed reading metadata for '{}': {e}", path.display()))?;
            if meta.is_dir() {
                stack.push(path);
            } else {
                files.push(path);
            }
        }
    }

    Ok(files)
}

#[cfg(windows)]
fn path_match_key(path: &Path) -> String {
    strip_verbatim_prefix(path).to_ascii_lowercase()
}

#[cfg(not(windows))]
fn path_match_key(path: &Path) -> String {
    strip_verbatim_prefix(path)
}

#[allow(clippy::permissions_set_readonly_false)]
async fn clear_readonly(path: &Path) {
    if let Ok(meta) = tokio::fs::symlink_metadata(path).await {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = tokio::fs::set_permissions(path, perms).await;
        }
    }
}

async fn remove_dir_all_clearing_readonly(root: &Path) -> std::io::Result<()> {
    let mut stack = vec![root.to_path_buf()];
    let mut all_dirs = Vec::new();
    while let Some(dir) = stack.pop() {
        clear_readonly(&dir).await;
        all_dirs.push(dir.clone());
        if let Ok(mut reader) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(entry)) = reader.next_entry().await {
                let path = entry.path();
                if let Ok(meta) = tokio::fs::symlink_metadata(&path).await {
                    if meta.is_dir() {
                        stack.push(path);
                    } else {
                        clear_readonly(&path).await;
                    }
                }
            }
        }
    }
    for dir in all_dirs.into_iter().rev() {
        clear_readonly(&dir).await;
    }
    tokio::fs::remove_dir_all(root).await
}

async fn normalize_with_existing_prefix(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut suffix = Vec::new();
    loop {
        if let Ok(canon) = tokio::fs::canonicalize(&current).await {
            let mut base = PathBuf::from(strip_verbatim_prefix(&canon));
            for part in suffix.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        match current.file_name() {
            Some(name) => {
                suffix.push(name.to_os_string());
                if !current.pop() {
                    break;
                }
            }
            None => break,
        }
    }
    PathBuf::from(strip_verbatim_prefix(path))
}

fn normalized_components(path: &Path) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if matches!(parts.last().map(String::as_str), Some(last) if last != "\\" && !last.ends_with(':'))
                {
                    parts.pop();
                }
            }
            _ => {
                let raw = comp.as_os_str().to_string_lossy();
                #[cfg(windows)]
                parts.push(raw.to_lowercase());
                #[cfg(not(windows))]
                parts.push(raw.into_owned());
            }
        }
    }
    parts
}

async fn is_same_or_inside(candidate: &Path, root: &Path) -> bool {
    let norm_root = normalize_with_existing_prefix(root).await;
    let norm_cand = normalize_with_existing_prefix(candidate).await;
    let root_parts = normalized_components(&norm_root);
    let cand_parts = normalized_components(&norm_cand);
    !root_parts.is_empty() && cand_parts.starts_with(&root_parts)
}

async fn is_same_exact_file(a: &Path, b: &Path) -> bool {
    let Ok(ca) = tokio::fs::canonicalize(a).await else {
        return false;
    };
    let Ok(cb) = tokio::fs::canonicalize(b).await else {
        return false;
    };
    ca == cb && a.file_name() == b.file_name()
}

fn apply_edit(
    original: &str,
    target: &str,
    replacement: &str,
    replace_all: bool,
    display_path: &str,
) -> Result<(String, usize), String> {
    let uses_crlf = original.contains("\r\n");
    let exact_count = original.matches(target).count();

    if exact_count > 0 {
        if !replace_all && exact_count > 1 {
            return Err(format!(
                "Target matched {exact_count} locations in {display_path}; provide more context or set replace_all=true"
            ));
        }
        let replaced = if replace_all {
            original.replace(target, replacement)
        } else {
            original.replacen(target, replacement, 1)
        };
        let count = if replace_all { exact_count } else { 1 };
        return Ok((replaced, count));
    }

    // Fallback: normalize line endings to LF so CRLF files match LF snippets from JSON.
    let norm_original = original.replace("\r\n", "\n");
    let norm_target = target.replace("\r\n", "\n");
    let norm_replacement = replacement.replace("\r\n", "\n");

    let norm_count = norm_original.matches(&norm_target).count();
    if norm_count == 0 {
        return Err(format!("Target snippet not found in {display_path}"));
    }
    if !replace_all && norm_count > 1 {
        return Err(format!(
            "Target matched {norm_count} locations in {display_path}; provide more context or set replace_all=true"
        ));
    }

    let updated_norm = if replace_all {
        norm_original.replace(&norm_target, &norm_replacement)
    } else {
        norm_original.replacen(&norm_target, &norm_replacement, 1)
    };

    let restored = if uses_crlf {
        updated_norm.replace('\n', "\r\n")
    } else {
        updated_norm
    };
    let count = if replace_all { norm_count } else { 1 };
    Ok((restored, count))
}

async fn atomic_write_bytes(
    target: &Path,
    parent: &Path,
    display_path: &str,
    bytes: &[u8],
) -> Result<(), String> {
    let temp_name = format!(".harness_tmp_{}", uuid::Uuid::new_v4());
    let temp_path = if parent.as_os_str().is_empty() {
        PathBuf::from(&temp_name)
    } else {
        parent.join(&temp_name)
    };

    if let Err(e) = tokio::fs::write(&temp_path, bytes).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(format!(
            "Failed to write temporary file for '{display_path}': {e}"
        ));
    }

    if let Err(e) = tokio::fs::rename(&temp_path, target).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(format!(
            "Failed to finalize write to '{display_path}': {e}"
        ));
    }

    Ok(())
}

pub(crate) fn decode_file_bytes(bytes: &[u8], display_path: &str) -> Result<String, String> {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], true, display_path);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], false, display_path);
    }

    let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
    if bytes[..probe_len].contains(&0x00) {
        return Err(format!("Cannot read binary file: {display_path}"));
    }

    let payload = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    Ok(String::from_utf8_lossy(payload).into_owned())
}

fn decode_utf16(bytes: &[u8], little_endian: bool, display_path: &str) -> Result<String, String> {
    if !bytes.len().is_multiple_of(2) {
        return Err(format!("Cannot read binary file: {display_path}"));
    }

    let code_units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect();

    Ok(String::from_utf16_lossy(&code_units))
}

fn format_line_window(
    lines: &[&str],
    start_line: usize,
    target_end: usize,
) -> (String, usize, bool, bool) {
    let mut body = String::new();
    let mut used_bytes = 0usize;
    let mut actual_end = start_line;
    let mut capped_by_limit = false;
    let mut single_line_truncated = false;

    for (line_count, line_num) in (start_line..=target_end).enumerate() {
        if line_count >= MAX_READ_LINES {
            capped_by_limit = true;
            break;
        }

        let line = lines[line_num - 1];
        let entry = format!("{line_num}: {line}\n");

        if line_count > 0 && used_bytes + entry.len() > MAX_READ_BYTES {
            capped_by_limit = true;
            break;
        }

        if line_count == 0 && entry.len() > MAX_READ_BYTES {
            let prefix = format!("{line_num}: ");
            let suffix = "...[line truncated]\n";
            let budget = MAX_READ_BYTES.saturating_sub(prefix.len() + suffix.len());
            let cut = floor_char_boundary(line, budget);
            body.push_str(&prefix);
            body.push_str(&line[..cut]);
            body.push_str(suffix);
            actual_end = line_num;
            single_line_truncated = true;
            capped_by_limit = line_num < target_end;
            break;
        }

        used_bytes += entry.len();
        body.push_str(&entry);
        actual_end = line_num;
    }

    (body, actual_end, capped_by_limit, single_line_truncated)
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

fn extract_required_string(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("Invalid '{key}': expected a string")),
        None => Err(format!("Missing required '{key}' argument")),
    }
}

fn extract_optional_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    let Some(val) = args.get(key) else {
        return Ok(None);
    };

    match val {
        Value::Null => Ok(None),
        Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                let parsed = usize::try_from(u)
                    .map_err(|_| format!("Invalid '{key}': integer out of range"))?;
                return Ok(Some(parsed));
            }
            if let Some(i) = n.as_i64() {
                if i < 0 {
                    return Err(format!("Invalid '{key}': must be a non-negative integer"));
                }
                let parsed = usize::try_from(i as u64)
                    .map_err(|_| format!("Invalid '{key}': integer out of range"))?;
                return Ok(Some(parsed));
            }
            if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= (usize::MAX as f64) {
                    return Ok(Some(f as usize));
                }
            }
            Err(format!("Invalid '{key}': expected a non-negative integer"))
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            let parsed = trimmed
                .parse::<usize>()
                .map_err(|_| format!("Invalid '{key}': expected an integer, got '{s}'"))?;
            Ok(Some(parsed))
        }
        _ => Err(format!("Invalid '{key}': expected an integer")),
    }
}

fn extract_optional_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("Invalid '{key}': expected a boolean")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir()
                .join(format!("harness2000_files_test_{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn read_file_basic_and_ranges() {
        let dir = TestDir::new();
        let file_path = dir.path.join("sample.txt");
        tokio::fs::write(&file_path, "alpha\nbeta\ngamma\ndelta\n")
            .await
            .unwrap();

        let full = exec_read_file(&dir.path, &json!({ "path": "sample.txt" }))
            .await
            .unwrap();
        assert!(full.contains("Showing lines 1-4 of 4"));
        assert!(full.contains("1: alpha\n2: beta\n3: gamma\n4: delta\n"));
        assert!(!full.contains("Truncated"));

        let slice = exec_read_file(
            &dir.path,
            &json!({ "path": "sample.txt", "start_line": "2", "end_line": 3.0 }),
        )
        .await
        .unwrap();
        assert!(slice.contains("Showing lines 2-3 of 4"));
        assert!(slice.contains("2: beta\n3: gamma\n"));
        assert!(!slice.contains("alpha"));
        assert!(!slice.contains("delta"));
        assert!(!slice.contains("Truncated"));
    }

    #[tokio::test]
    async fn read_file_empty_missing_directory_and_invalid_ranges() {
        let dir = TestDir::new();
        let empty = dir.path.join("empty.txt");
        tokio::fs::write(&empty, b"").await.unwrap();

        let empty_out = exec_read_file(&dir.path, &json!({ "path": "empty.txt" }))
            .await
            .unwrap();
        assert!(empty_out.ends_with("(Empty file, 0 lines)"));

        let missing_err = exec_read_file(&dir.path, &json!({ "path": "missing.txt" }))
            .await
            .unwrap_err();
        assert!(missing_err.contains("Cannot access"));

        let dir_err = exec_read_file(&dir.path, &json!({ "path": "." }))
            .await
            .unwrap_err();
        assert!(dir_err.contains("path is a directory"));

        let zero_err = exec_read_file(
            &dir.path,
            &json!({ "path": "empty.txt", "start_line": 0 }),
        )
        .await
        .unwrap_err();
        assert!(zero_err.contains("must be >= 1"));

        let non_empty = dir.path.join("two.txt");
        tokio::fs::write(&non_empty, "a\nb\n").await.unwrap();
        let inverted = exec_read_file(
            &dir.path,
            &json!({ "path": "two.txt", "start_line": 2, "end_line": 1 }),
        )
        .await
        .unwrap_err();
        assert!(inverted.contains("less than start_line"));

        let oob = exec_read_file(
            &dir.path,
            &json!({ "path": "two.txt", "start_line": 5 }),
        )
        .await
        .unwrap_err();
        assert!(oob.contains("exceeds total lines"));
    }

    #[tokio::test]
    async fn read_file_binary_and_utf16_bom() {
        let dir = TestDir::new();

        let bin_path = dir.path.join("data.bin");
        tokio::fs::write(&bin_path, b"MZ\x90\x00\x03\x00")
            .await
            .unwrap();
        let bin_err = exec_read_file(&dir.path, &json!({ "path": "data.bin" }))
            .await
            .unwrap_err();
        assert!(bin_err.starts_with("Cannot read binary file:"));

        let text = "hello\nworld";
        let mut utf16_le = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            utf16_le.extend_from_slice(&unit.to_le_bytes());
        }
        let le_path = dir.path.join("le.txt");
        tokio::fs::write(&le_path, &utf16_le).await.unwrap();
        let le_out = exec_read_file(&dir.path, &json!({ "path": "le.txt" }))
            .await
            .unwrap();
        assert!(le_out.contains("Showing lines 1-2 of 2"));
        assert!(le_out.contains("1: hello\n2: world\n"));

        let mut utf16_be = vec![0xFE, 0xFF];
        for unit in text.encode_utf16() {
            utf16_be.extend_from_slice(&unit.to_be_bytes());
        }
        let be_path = dir.path.join("be.txt");
        tokio::fs::write(&be_path, &utf16_be).await.unwrap();
        let be_out = exec_read_file(&dir.path, &json!({ "path": "be.txt" }))
            .await
            .unwrap();
        assert!(be_out.contains("Showing lines 1-2 of 2"));
        assert!(be_out.contains("1: hello\n2: world\n"));
    }

    #[tokio::test]
    async fn read_file_line_and_byte_truncation() {
        let dir = TestDir::new();

        let mut many_lines = String::new();
        for i in 1..=10_050 {
            many_lines.push_str(&format!("line {i}\n"));
        }
        let many_path = dir.path.join("many.txt");
        tokio::fs::write(&many_path, &many_lines).await.unwrap();

        let out = exec_read_file(&dir.path, &json!({ "path": "many.txt" }))
            .await
            .unwrap();
        assert!(out.contains("Showing lines 1-10000 of 10050"));
        assert!(out.contains("start_line=10001"));

        let big_line = "x".repeat(180_000);
        let big_content = format!("{big_line}\n{big_line}\n{big_line}\n{big_line}\n");
        let big_path = dir.path.join("big.txt");
        tokio::fs::write(&big_path, &big_content).await.unwrap();

        let big_out = exec_read_file(&dir.path, &json!({ "path": "big.txt" }))
            .await
            .unwrap();
        assert!(big_out.contains("Showing lines 1-2 of 4"));
        assert!(big_out.contains("start_line=3"));

        let huge_single = format!("{}\nnext", "a".repeat(600_000));
        let huge_path = dir.path.join("huge_single.txt");
        tokio::fs::write(&huge_path, &huge_single).await.unwrap();
        let huge_out = exec_read_file(&dir.path, &json!({ "path": "huge_single.txt" }))
            .await
            .unwrap();
        assert!(huge_out.contains("Showing lines 1-1 of 2"));
        assert!(huge_out.contains("...[line truncated]"));
        assert!(huge_out.contains("start_line=2"));
    }

    #[tokio::test]
    async fn write_file_creates_parents_and_overwrites_atomically() {
        let dir = TestDir::new();
        let out1 = exec_write_file(
            &dir.path,
            &json!({
                "path": "nested/sub/note.txt",
                "content": "line 1\nline 2\n"
            }),
            None,
        )
        .await
        .unwrap();
        assert!(out1.starts_with("Wrote 14 bytes (2 lines) to "));

        let target = dir.path.join("nested/sub/note.txt");
        assert_eq!(tokio::fs::read_to_string(&target).await.unwrap(), "line 1\nline 2\n");

        let out2 = exec_write_file(
            &dir.path,
            &json!({
                "path": "nested/sub/note.txt",
                "content": "replaced"
            }),
            None,
        )
        .await
        .unwrap();
        assert!(out2.starts_with("Wrote 8 bytes (1 lines) to "));
        assert_eq!(tokio::fs::read_to_string(&target).await.unwrap(), "replaced");

        let mut entries = tokio::fs::read_dir(target.parent().unwrap()).await.unwrap();
        while let Some(entry) = entries.next_entry().await.unwrap() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(!name.starts_with(".harness_tmp_"), "leftover temp file: {name}");
        }
    }

    #[tokio::test]
    async fn edit_file_exact_crlf_tolerant_and_errors() {
        let dir = TestDir::new();
        let file = dir.path.join("code.rs");
        tokio::fs::write(&file, "fn a() {}\r\nfn b() {\r\n    let x = 1;\r\n}\r\n")
            .await
            .unwrap();

        let empty_target = exec_edit_file(
            &dir.path,
            &json!({ "path": "code.rs", "target": "", "replacement": "x" }),
            None,
        )
        .await
        .unwrap_err();
        assert!(empty_target.contains("non-empty"));

        let missing = exec_edit_file(
            &dir.path,
            &json!({ "path": "code.rs", "target": "not_here", "replacement": "x" }),
            None,
        )
        .await
        .unwrap_err();
        assert!(missing.contains("Target snippet not found"));

        let crlf_edit = exec_edit_file(
            &dir.path,
            &json!({
                "path": "code.rs",
                "target": "fn b() {\n    let x = 1;\n}",
                "replacement": "fn b() {\n    let x = 2;\n}"
            }),
            None,
        )
        .await
        .unwrap();
        assert!(crlf_edit.ends_with("(1 replacement(s))"));

        let after_crlf = tokio::fs::read_to_string(&file).await.unwrap();
        assert_eq!(
            after_crlf,
            "fn a() {}\r\nfn b() {\r\n    let x = 2;\r\n}\r\n"
        );

        let dup_file = dir.path.join("dup.txt");
        tokio::fs::write(&dup_file, "foo\nbar\nfoo\n").await.unwrap();
        let dup_err = exec_edit_file(
            &dir.path,
            &json!({ "path": "dup.txt", "target": "foo", "replacement": "baz" }),
            None,
        )
        .await
        .unwrap_err();
        assert!(dup_err.contains("Target matched 2 locations"));

        let dup_ok = exec_edit_file(
            &dir.path,
            &json!({
                "path": "dup.txt",
                "target": "foo",
                "replacement": "baz",
                "replace_all": true
            }),
            None,
        )
        .await
        .unwrap();
        assert!(dup_ok.ends_with("(2 replacement(s))"));
        assert_eq!(tokio::fs::read_to_string(&dup_file).await.unwrap(), "baz\nbar\nbaz\n");
    }

    #[tokio::test]
    async fn edit_file_multi_edit_success_and_atomic_failure() {
        let dir = TestDir::new();
        let file = dir.path.join("multi.txt");
        let initial = "alpha = 1\nbeta = 2\nalpha = 1\ngamma = 3\n";
        tokio::fs::write(&file, initial).await.unwrap();

        let empty_err = exec_edit_file(
            &dir.path,
            &json!({ "path": "multi.txt", "edits": [] }),
            None,
        )
        .await
        .unwrap_err();
        assert!(empty_err.contains("non-empty"));

        let fail_err = exec_edit_file(
            &dir.path,
            &json!({
                "path": "multi.txt",
                "edits": [
                    { "target": "beta = 2", "replacement": "beta = 20" },
                    { "target": "nonexistent_line", "replacement": "x" }
                ]
            }),
            None,
        )
        .await
        .unwrap_err();
        assert!(fail_err.contains("Edit #2 failed"), "err was: {fail_err}");
        // File must remain completely untouched on disk when any edit fails.
        assert_eq!(tokio::fs::read_to_string(&file).await.unwrap(), initial);

        let ok = exec_edit_file(
            &dir.path,
            &json!({
                "path": "multi.txt",
                "edits": [
                    { "target": "alpha = 1", "replacement": "alpha = 10", "replace_all": true },
                    { "target": "gamma = 3", "replacement": "gamma = 30" }
                ]
            }),
            None,
        )
        .await
        .unwrap();
        assert!(
            ok.ends_with("(2 edit(s), 3 replacement(s))"),
            "unexpected output: {ok}"
        );
        assert_eq!(
            tokio::fs::read_to_string(&file).await.unwrap(),
            "alpha = 10\nbeta = 2\nalpha = 10\ngamma = 30\n"
        );
    }

    #[tokio::test]
    async fn move_file_new_dest_overwrite_directory_and_errors() {
        let dir = TestDir::new();
        let src = dir.path.join("src.txt");
        tokio::fs::write(&src, "hello move").await.unwrap();

        let missing_err = exec_move_file(
            &dir.path,
            &json!({ "source": "nope.txt", "destination": "dest.txt" }),
            None,
        )
        .await
        .unwrap_err();
        assert!(missing_err.contains("Cannot access source"));

        let moved = exec_move_file(
            &dir.path,
            &json!({ "source": "src.txt", "destination": "nested/dest.txt" }),
            None,
        )
        .await
        .unwrap();
        assert!(moved.starts_with("Moved "));
        assert!(!src.exists());
        let nested_dst = dir.path.join("nested/dest.txt");
        assert_eq!(tokio::fs::read_to_string(&nested_dst).await.unwrap(), "hello move");

        let other = dir.path.join("other.txt");
        tokio::fs::write(&other, "new content").await.unwrap();
        let exists_err = exec_move_file(
            &dir.path,
            &json!({ "source": "other.txt", "destination": "nested/dest.txt" }),
            None,
        )
        .await
        .unwrap_err();
        assert!(exists_err.contains("set overwrite=true to replace it"));
        assert!(other.exists());

        exec_move_file(
            &dir.path,
            &json!({
                "source": "other.txt",
                "destination": "nested/dest.txt",
                "overwrite": true
            }),
            None,
        )
        .await
        .unwrap();
        assert!(!other.exists());
        assert_eq!(tokio::fs::read_to_string(&nested_dst).await.unwrap(), "new content");

        let folder_a = dir.path.join("folder_a");
        tokio::fs::create_dir_all(folder_a.join("sub")).await.unwrap();
        tokio::fs::write(folder_a.join("sub/item.txt"), "inside")
            .await
            .unwrap();

        let into_self_err = exec_move_file(
            &dir.path,
            &json!({ "source": "folder_a", "destination": "folder_a/sub/moved" }),
            None,
        )
        .await
        .unwrap_err();
        assert!(into_self_err.contains("into itself"));

        exec_move_file(
            &dir.path,
            &json!({ "source": "folder_a", "destination": "folder_b" }),
            None,
        )
        .await
        .unwrap();
        assert!(!folder_a.exists());
        assert_eq!(
            tokio::fs::read_to_string(dir.path.join("folder_b/sub/item.txt"))
                .await
                .unwrap(),
            "inside"
        );
    }

    #[tokio::test]
    async fn delete_file_regular_and_recursive_directory() {
        let dir = TestDir::new();
        let file = dir.path.join("bye.txt");
        tokio::fs::write(&file, "temp").await.unwrap();

        let del_file = exec_delete_file(&dir.path, &json!({ "path": "bye.txt" }), None)
            .await
            .unwrap();
        assert!(del_file.starts_with("Deleted "));
        assert!(!file.exists());

        let folder = dir.path.join("tree");
        tokio::fs::create_dir_all(folder.join("deep")).await.unwrap();
        tokio::fs::write(folder.join("a.txt"), "a").await.unwrap();
        tokio::fs::write(folder.join("deep/b.txt"), "b").await.unwrap();

        let dir_no_rec_err = exec_delete_file(&dir.path, &json!({ "path": "tree" }), None)
            .await
            .unwrap_err();
        assert!(dir_no_rec_err.contains("set recursive=true"));
        assert!(folder.exists());

        let del_dir = exec_delete_file(
            &dir.path,
            &json!({ "path": "tree", "recursive": true }),
            None,
        )
        .await
        .unwrap();
        assert!(del_dir.contains("Deleted directory "));
        assert!(del_dir.contains("(2 file(s))"));
        assert!(!folder.exists());
    }

    #[tokio::test]
    async fn tracked_write_and_edit_capture_exact_deltas() {
        let dir = TestDir::new();
        let file = dir.path.join("notes.txt");

        let mut write_deltas = Vec::new();
        exec_write_file_tracked(
            &dir.path,
            &json!({ "path": "notes.txt", "content": "line 1\nline 2\n" }),
            None,
            Some(&mut write_deltas),
        )
        .await
        .unwrap();
        assert_eq!(write_deltas.len(), 1);
        assert_eq!(write_deltas[0].path, file);
        assert_eq!(write_deltas[0].before, FileBaseline::Missing);
        assert_eq!(
            write_deltas[0].after,
            FileBaseline::Text("line 1\nline 2\n".to_string())
        );

        let mut overwrite_deltas = Vec::new();
        exec_write_file_tracked(
            &dir.path,
            &json!({ "path": "notes.txt", "content": "replaced\n" }),
            None,
            Some(&mut overwrite_deltas),
        )
        .await
        .unwrap();
        assert_eq!(overwrite_deltas.len(), 1);
        assert_eq!(
            overwrite_deltas[0].before,
            FileBaseline::Text("line 1\nline 2\n".to_string())
        );
        assert_eq!(
            overwrite_deltas[0].after,
            FileBaseline::Text("replaced\n".to_string())
        );

        let mut edit_deltas = Vec::new();
        exec_edit_file_tracked(
            &dir.path,
            &json!({ "path": "notes.txt", "target": "replaced", "replacement": "updated" }),
            None,
            Some(&mut edit_deltas),
        )
        .await
        .unwrap();
        assert_eq!(edit_deltas.len(), 1);
        assert_eq!(edit_deltas[0].path, file);
        assert_eq!(
            edit_deltas[0].before,
            FileBaseline::Text("replaced\n".to_string())
        );
        assert_eq!(
            edit_deltas[0].after,
            FileBaseline::Text("updated\n".to_string())
        );
    }

    #[tokio::test]
    async fn tracked_move_file_and_directory_capture_exact_deltas() {
        let dir = TestDir::new();
        let src = dir.path.join("src.txt");
        let dst = dir.path.join("dst.txt");
        tokio::fs::write(&src, "hello").await.unwrap();
        tokio::fs::write(&dst, "old").await.unwrap();

        let mut file_deltas = Vec::new();
        exec_move_file_tracked(
            &dir.path,
            &json!({ "source": "src.txt", "destination": "dst.txt", "overwrite": true }),
            None,
            Some(&mut file_deltas),
        )
        .await
        .unwrap();
        assert_eq!(file_deltas.len(), 2);
        assert_eq!(file_deltas[0].path, src);
        assert_eq!(file_deltas[0].before, FileBaseline::Text("hello".to_string()));
        assert_eq!(file_deltas[0].after, FileBaseline::Missing);
        assert_eq!(file_deltas[1].path, dst);
        assert_eq!(file_deltas[1].before, FileBaseline::Text("old".to_string()));
        assert_eq!(file_deltas[1].after, FileBaseline::Text("hello".to_string()));

        // Directory move with overwrite: keeps moved file and records orphaned old dst file removal
        let src_dir = dir.path.join("dir_src");
        let dst_dir = dir.path.join("dir_dst");
        tokio::fs::create_dir_all(&src_dir).await.unwrap();
        tokio::fs::create_dir_all(&dst_dir).await.unwrap();
        let src_a = src_dir.join("a.txt");
        let dst_a = dst_dir.join("a.txt");
        let dst_old = dst_dir.join("orphan.txt");
        tokio::fs::write(&src_a, "new a").await.unwrap();
        tokio::fs::write(&dst_a, "old a").await.unwrap();
        tokio::fs::write(&dst_old, "gone").await.unwrap();

        let mut dir_deltas = Vec::new();
        exec_move_file_tracked(
            &dir.path,
            &json!({ "source": "dir_src", "destination": "dir_dst", "overwrite": true }),
            None,
            Some(&mut dir_deltas),
        )
        .await
        .unwrap();
        assert_eq!(dir_deltas.len(), 3);
        let find_delta = |p: &Path| {
            let key = path_match_key(p);
            dir_deltas
                .iter()
                .find(|d| path_match_key(&d.path) == key)
                .unwrap()
        };
        assert_eq!(find_delta(&src_a).before, FileBaseline::Text("new a".to_string()));
        assert_eq!(find_delta(&src_a).after, FileBaseline::Missing);
        assert_eq!(find_delta(&dst_a).before, FileBaseline::Text("old a".to_string()));
        assert_eq!(find_delta(&dst_a).after, FileBaseline::Text("new a".to_string()));
        assert_eq!(find_delta(&dst_old).before, FileBaseline::Text("gone".to_string()));
        assert_eq!(find_delta(&dst_old).after, FileBaseline::Missing);
    }

    #[tokio::test]
    async fn tracked_delete_file_and_directory_capture_exact_deltas() {
        let dir = TestDir::new();
        let single = dir.path.join("gone.txt");
        tokio::fs::write(&single, "bye").await.unwrap();

        let mut single_deltas = Vec::new();
        exec_delete_file_tracked(
            &dir.path,
            &json!({ "path": "gone.txt" }),
            None,
            Some(&mut single_deltas),
        )
        .await
        .unwrap();
        assert_eq!(single_deltas.len(), 1);
        assert_eq!(path_match_key(&single_deltas[0].path), path_match_key(&single));
        assert_eq!(single_deltas[0].before, FileBaseline::Text("bye".to_string()));
        assert_eq!(single_deltas[0].after, FileBaseline::Missing);

        let folder = dir.path.join("rm_tree");
        tokio::fs::create_dir_all(folder.join("sub")).await.unwrap();
        let f1 = folder.join("one.txt");
        let f2 = folder.join("sub").join("two.txt");
        tokio::fs::write(&f1, "1").await.unwrap();
        tokio::fs::write(&f2, "2").await.unwrap();

        let mut dir_deltas = Vec::new();
        exec_delete_file_tracked(
            &dir.path,
            &json!({ "path": "rm_tree", "recursive": true }),
            None,
            Some(&mut dir_deltas),
        )
        .await
        .unwrap();
        assert_eq!(dir_deltas.len(), 2);
        let d1 = dir_deltas
            .iter()
            .find(|d| path_match_key(&d.path) == path_match_key(&f1))
            .unwrap();
        let d2 = dir_deltas
            .iter()
            .find(|d| path_match_key(&d.path) == path_match_key(&f2))
            .unwrap();
        assert_eq!(d1.before, FileBaseline::Text("1".to_string()));
        assert_eq!(d1.after, FileBaseline::Missing);
        assert_eq!(d2.before, FileBaseline::Text("2".to_string()));
        assert_eq!(d2.after, FileBaseline::Missing);
    }
}
