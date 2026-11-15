use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::snapshots::SnapshotManager;
use crate::tools::job_object::{resolve_tool_path, strip_verbatim_prefix};

const BINARY_PROBE_BYTES: usize = 8192;
const MAX_READ_LINES: usize = 10_000;
const MAX_READ_BYTES: usize = 512 * 1024;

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

/// Atomically writes UTF-8 content to a file, creating missing parent directories.
pub async fn exec_write_file(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64)>,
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

    if let Some((snapshots, chat_id, turn_seq)) = backup {
        snapshots
            .backup_file_before_modify(chat_id, turn_seq, &resolved)
            .await?;
    }

    let parent = resolved
        .parent()
        .ok_or_else(|| format!("Invalid target path '{display_path}': no parent directory"))?;
    if !parent.as_os_str().is_empty() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            format!("Failed to create parent directories for '{display_path}': {e}")
        })?;
    }

    atomic_write_bytes(&resolved, parent, &display_path, content.as_bytes()).await?;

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

/// Performs an exact or line-ending-tolerant search-and-replace edit atomically.
pub async fn exec_edit_file(
    cwd: &Path,
    args: &Value,
    backup: Option<(&SnapshotManager, &str, i64)>,
) -> Result<String, String> {
    let raw_path = extract_required_string(args, "path")?;
    if raw_path.trim().is_empty() {
        return Err("Missing or empty 'path' argument".to_string());
    }
    let target = extract_required_string(args, "target")?;
    if target.is_empty() {
        return Err("Invalid 'target': must be a non-empty string".to_string());
    }
    let replacement = extract_required_string(args, "replacement")?;
    let replace_all = extract_optional_bool(args, "replace_all")?.unwrap_or(false);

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

    let (updated, count) = apply_edit(&original, &target, &replacement, replace_all, &display_path)?;

    if let Some((snapshots, chat_id, turn_seq)) = backup {
        snapshots
            .backup_file_before_modify(chat_id, turn_seq, &resolved)
            .await?;
    }

    let parent = resolved
        .parent()
        .ok_or_else(|| format!("Invalid target path '{display_path}': no parent directory"))?;
    atomic_write_bytes(&resolved, parent, &display_path, updated.as_bytes()).await?;

    Ok(format!("Edited {display_path} ({count} replacement(s))"))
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
}
