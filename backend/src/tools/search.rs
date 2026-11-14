use std::path::{Path, PathBuf};

use ignore::{overrides::OverrideBuilder, WalkBuilder};
use regex::RegexBuilder;
use serde_json::Value;
use tokio::sync::watch;

use crate::tools::files::decode_file_bytes;
use crate::tools::job_object::{resolve_tool_path, strip_verbatim_prefix};

const DEFAULT_GREP_MAX_RESULTS: usize = 100;
const MAX_GREP_RESULTS_LIMIT: usize = 500;
const DEFAULT_FIND_MAX_RESULTS: usize = 200;
const MAX_FIND_RESULTS_LIMIT: usize = 1000;
const MAX_GREP_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_LINE_DISPLAY_CHARS: usize = 300;
const MAX_SEARCH_OUTPUT_BYTES: usize = 65_536;

/// Searches text files under a file or directory using regex or literal substring matching.
pub async fn exec_grep(
    cwd: &Path,
    args: &Value,
    cancel_rx: watch::Receiver<bool>,
) -> Result<String, String> {
    let pattern = extract_required_string(args, "pattern")?;
    if pattern.is_empty() {
        return Err("Invalid 'pattern': must be a non-empty string".to_string());
    }

    let raw_path = extract_optional_string(args, "path")?;
    let glob = extract_optional_string(args, "glob")?;
    let case_insensitive = extract_optional_bool(args, "case_insensitive")?.unwrap_or(false);
    let fixed_strings = extract_optional_bool(args, "fixed_strings")?.unwrap_or(false);
    let no_ignore = extract_optional_bool(args, "no_ignore")?.unwrap_or(false);
    let max_results = extract_optional_usize(args, "max_results")?
        .unwrap_or(DEFAULT_GREP_MAX_RESULTS)
        .clamp(1, MAX_GREP_RESULTS_LIMIT);

    let regex_pattern = if fixed_strings {
        regex::escape(&pattern)
    } else {
        pattern.clone()
    };
    let regex = RegexBuilder::new(&regex_pattern)
        .case_insensitive(case_insensitive)
        .build()
        .map_err(|err| format!("Invalid regex pattern '{pattern}': {err}"))?;

    let target_root = match raw_path {
        Some(p) => resolve_tool_path(cwd, &p),
        None => cwd.to_path_buf(),
    };
    let display_root = strip_verbatim_prefix(&target_root);

    let meta = tokio::fs::metadata(&target_root)
        .await
        .map_err(|e| format!("Cannot access '{display_root}': {e}"))?;

    let is_single_file = meta.is_file();
    if !is_single_file && !meta.is_dir() {
        return Err(format!(
            "Cannot search '{display_root}': path is neither a file nor a directory"
        ));
    }

    tokio::task::spawn_blocking(move || {
        exec_grep_sync(
            &target_root,
            &display_root,
            &pattern,
            is_single_file,
            &regex,
            glob.as_deref(),
            no_ignore,
            max_results,
            &cancel_rx,
        )
    })
    .await
    .map_err(|err| format!("Grep task failed: {err}"))?
}

/// Finds files under a root directory by optional glob or filename substring while respecting `.gitignore`.
pub async fn exec_find_files(
    cwd: &Path,
    args: &Value,
    cancel_rx: watch::Receiver<bool>,
) -> Result<String, String> {
    let raw_path = extract_optional_string(args, "path")?;
    let pattern = extract_optional_string(args, "pattern")?;
    let no_ignore = extract_optional_bool(args, "no_ignore")?.unwrap_or(false);
    let max_results = extract_optional_usize(args, "max_results")?
        .unwrap_or(DEFAULT_FIND_MAX_RESULTS)
        .clamp(1, MAX_FIND_RESULTS_LIMIT);

    let target_root = match raw_path {
        Some(p) => resolve_tool_path(cwd, &p),
        None => cwd.to_path_buf(),
    };
    let display_root = strip_verbatim_prefix(&target_root);

    let meta = tokio::fs::metadata(&target_root)
        .await
        .map_err(|e| format!("Cannot access '{display_root}': {e}"))?;
    if !meta.is_dir() {
        return Err(format!(
            "Cannot search '{display_root}': path is not a directory"
        ));
    }

    tokio::task::spawn_blocking(move || {
        exec_find_files_sync(
            &target_root,
            &display_root,
            pattern.as_deref(),
            no_ignore,
            max_results,
            &cancel_rx,
        )
    })
    .await
    .map_err(|err| format!("Find_Files task failed: {err}"))?
}

#[allow(clippy::too_many_arguments)]
fn exec_grep_sync(
    root: &Path,
    display_root: &str,
    raw_pattern: &str,
    is_single_file: bool,
    regex: &regex::Regex,
    glob: Option<&str>,
    no_ignore: bool,
    max_results: usize,
    cancel_rx: &watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel_rx.borrow() {
        return Err("Search cancelled".to_string());
    }

    let mut matches: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;

    if is_single_file {
        let label = Path::new(display_root)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(display_root);
        search_single_file(
            root,
            label,
            regex,
            max_results,
            &mut matches,
            &mut used_bytes,
            &mut truncated,
        );
    } else {
        let walker = build_walker(root, glob, no_ignore, true)?;
        for entry in walker {
            if *cancel_rx.borrow() {
                return Err("Search cancelled".to_string());
            }
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let file_path = entry.path();
            let rel_label = format_rel_display(root, file_path);
            search_single_file(
                file_path,
                &rel_label,
                regex,
                max_results,
                &mut matches,
                &mut used_bytes,
                &mut truncated,
            );
            if truncated || matches.len() >= max_results {
                break;
            }
        }
    }

    if matches.is_empty() {
        return Ok(format!(
            "No matches found for '{raw_pattern}' in {display_root}."
        ));
    }

    let suffix = if truncated {
        format!(", truncated at {}", matches.len())
    } else {
        String::new()
    };
    Ok(format!(
        "Matches in {display_root} ({} match(es){suffix}):\n{}",
        matches.len(),
        matches.join("\n")
    ))
}

fn search_single_file(
    file_path: &Path,
    label: &str,
    regex: &regex::Regex,
    max_results: usize,
    matches: &mut Vec<String>,
    used_bytes: &mut usize,
    truncated: &mut bool,
) {
    let Ok(meta) = std::fs::metadata(file_path) else {
        return;
    };
    if meta.len() == 0 || meta.len() > MAX_GREP_FILE_BYTES {
        return;
    }
    let Ok(bytes) = std::fs::read(file_path) else {
        return;
    };
    let Ok(text) = decode_file_bytes(&bytes, label) else {
        return;
    };

    for (idx, line) in text.lines().enumerate() {
        if !regex.is_match(line) {
            continue;
        }
        let clipped = truncate_display_line(line, MAX_LINE_DISPLAY_CHARS);
        let entry_line = format!("{label}:{}: {clipped}", idx + 1);
        let next_bytes = *used_bytes + entry_line.len() + 1;
        if !matches.is_empty() && next_bytes > MAX_SEARCH_OUTPUT_BYTES {
            *truncated = true;
            return;
        }
        *used_bytes = next_bytes;
        matches.push(entry_line);
        if matches.len() >= max_results {
            *truncated = true;
            return;
        }
    }
}

fn exec_find_files_sync(
    root: &Path,
    display_root: &str,
    pattern: Option<&str>,
    no_ignore: bool,
    max_results: usize,
    cancel_rx: &watch::Receiver<bool>,
) -> Result<String, String> {
    if *cancel_rx.borrow() {
        return Err("Search cancelled".to_string());
    }

    let (glob_filter, substr_filter) = match pattern {
        Some(pat) if is_glob_pattern(pat) => (Some(pat), None),
        Some(pat) => (None, Some(pat.to_ascii_lowercase())),
        None => (None, None),
    };

    let walker = build_walker(root, glob_filter, no_ignore, false)?;
    let mut paths: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    let mut truncated = false;

    for entry in walker {
        if *cancel_rx.borrow() {
            return Err("Search cancelled".to_string());
        }
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let rel_label = format_rel_display(root, entry.path());
        if let Some(ref needle) = substr_filter {
            if !rel_label.to_ascii_lowercase().contains(needle) {
                continue;
            }
        }
        let next_bytes = used_bytes + rel_label.len() + 1;
        if !paths.is_empty() && next_bytes > MAX_SEARCH_OUTPUT_BYTES {
            truncated = true;
            break;
        }
        used_bytes = next_bytes;
        paths.push(rel_label);
        if paths.len() >= max_results {
            truncated = true;
            break;
        }
    }

    if paths.is_empty() {
        return Ok(match pattern {
            Some(pat) => format!("No files found matching '{pat}' in {display_root}."),
            None => format!("No files found in {display_root}."),
        });
    }

    paths.sort();
    let suffix = if truncated {
        format!(", truncated at {}", paths.len())
    } else {
        String::new()
    };
    Ok(format!(
        "Files in {display_root} ({} file(s){suffix}):\n{}",
        paths.len(),
        paths.join("\n")
    ))
}

fn build_walker(
    root: &Path,
    glob: Option<&str>,
    no_ignore: bool,
    sorted: bool,
) -> Result<ignore::Walk, String> {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .require_git(false)
        .parents(!no_ignore)
        .ignore(!no_ignore)
        .git_ignore(!no_ignore)
        .git_global(false)
        .git_exclude(!no_ignore);

    if !no_ignore {
        builder.filter_entry(|entry| entry.file_name() != ".git");
    }

    if sorted {
        builder.sort_by_file_name(|a, b| a.cmp(b));
    }

    if let Some(raw_glob) = glob {
        let mut overrides = OverrideBuilder::new(root);
        let normalized = raw_glob.trim().replace('\\', "/");
        if normalized.is_empty() {
            return Err("Invalid 'glob': must be non-empty".to_string());
        }
        if cfg!(windows) {
            let _ = overrides.case_insensitive(true);
        }
        overrides
            .add(&normalized)
            .map_err(|err| format!("Invalid glob '{raw_glob}': {err}"))?;
        let built = overrides
            .build()
            .map_err(|err| format!("Invalid glob '{raw_glob}': {err}"))?;
        builder.overrides(built);
    }

    Ok(builder.build())
}

fn is_glob_pattern(pat: &str) -> bool {
    pat.contains('*') || pat.contains('?') || pat.contains('[')
}

fn format_rel_display(root: &Path, file_path: &Path) -> String {
    let clean_root = strip_verbatim_prefix(root);
    let clean_file = strip_verbatim_prefix(file_path);
    if let Ok(rel) = Path::new(&clean_file).strip_prefix(Path::new(&clean_root)) {
        let s = rel.to_string_lossy();
        if !s.is_empty() {
            return s.replace('\\', "/");
        }
    }
    PathBuf::from(clean_file).to_string_lossy().replace('\\', "/")
}

fn truncate_display_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        return line.to_string();
    }
    let prefix: String = line.chars().take(max_chars).collect();
    format!("{prefix}...[truncated]")
}

fn extract_required_string(args: &Value, key: &str) -> Result<String, String> {
    match args.get(key) {
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(format!("Invalid '{key}': expected a string")),
        None => Err(format!("Missing required '{key}' argument")),
    }
}

fn extract_optional_string(args: &Value, key: &str) -> Result<Option<String>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_string()))
        }
        Some(_) => Err(format!("Invalid '{key}': expected a string")),
    }
}

fn extract_optional_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("Invalid '{key}': expected a boolean")),
    }
}

fn extract_optional_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                if u == 0 {
                    return Err(format!("Invalid '{key}': must be >= 1"));
                }
                return usize::try_from(u)
                    .map(Some)
                    .map_err(|_| format!("Invalid '{key}': integer out of range"));
            }
            if let Some(i) = n.as_i64() {
                if i <= 0 {
                    return Err(format!("Invalid '{key}': must be >= 1"));
                }
                return usize::try_from(i as u64)
                    .map(Some)
                    .map_err(|_| format!("Invalid '{key}': integer out of range"));
            }
            Err(format!("Invalid '{key}': expected an integer"))
        }
        Some(_) => Err(format!("Invalid '{key}': expected an integer")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    struct TempSearchDir {
        path: PathBuf,
    }

    impl TempSearchDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("h2k_search_test_{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempSearchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn grep_respects_gitignore_skips_binary_and_supports_regex_glob_and_single_file() {
        let dir = TempSearchDir::new();
        std::fs::write(dir.path.join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
        std::fs::create_dir_all(dir.path.join("src")).unwrap();
        std::fs::create_dir_all(dir.path.join("ignored_dir")).unwrap();
        std::fs::create_dir_all(dir.path.join(".git")).unwrap();
        std::fs::create_dir_all(dir.path.join(".agents")).unwrap();

        std::fs::write(
            dir.path.join("src").join("main.rs"),
            "fn alpha_beta() {}\nlet token = \"FIND_ME_1\";\n",
        )
        .unwrap();
        std::fs::write(
            dir.path.join("src").join("notes.txt"),
            "find_me_2 lowercase\n",
        )
        .unwrap();
        std::fs::write(
            dir.path.join(".agents").join("rule.md"),
            "FIND_ME_DOTDIR\n",
        )
        .unwrap();
        std::fs::write(
            dir.path.join("ignored_dir").join("secret.rs"),
            "FIND_ME_IGNORED\n",
        )
        .unwrap();
        std::fs::write(dir.path.join("app.log"), "FIND_ME_LOG\n").unwrap();
        std::fs::write(dir.path.join(".git").join("HEAD"), "FIND_ME_GIT\n").unwrap();
        std::fs::write(
            dir.path.join("src").join("bin.dat"),
            b"FIND_ME_BIN\x00\x01\x02",
        )
        .unwrap();

        let (_tx, cancel_rx) = watch::channel(false);

        let res = exec_grep(
            &dir.path,
            &json!({ "pattern": "find_me_[0-9a-z]+", "case_insensitive": true }),
            cancel_rx.clone(),
        )
        .await
        .expect("grep");
        assert!(res.contains("src/main.rs:2:"));
        assert!(res.contains("src/notes.txt:1:"));
        assert!(res.contains(".agents/rule.md:1:"));
        assert!(!res.contains("FIND_ME_IGNORED"));
        assert!(!res.contains("FIND_ME_LOG"));
        assert!(!res.contains("FIND_ME_GIT"));
        assert!(!res.contains("FIND_ME_BIN"));

        let globbed = exec_grep(
            &dir.path,
            &json!({ "pattern": "find_me", "glob": "*.rs", "case_insensitive": true }),
            cancel_rx.clone(),
        )
        .await
        .expect("globbed grep");
        assert!(globbed.contains("src/main.rs:2:"));
        assert!(!globbed.contains("src/notes.txt"));

        let fixed = exec_grep(
            &dir.path,
            &json!({ "pattern": "alpha_beta()", "fixed_strings": true }),
            cancel_rx.clone(),
        )
        .await
        .expect("fixed grep");
        assert!(fixed.contains("src/main.rs:1:"));

        let with_ignored = exec_grep(
            &dir.path,
            &json!({ "pattern": "FIND_ME_IGNORED", "no_ignore": true }),
            cancel_rx.clone(),
        )
        .await
        .expect("no_ignore grep");
        assert!(with_ignored.contains("ignored_dir/secret.rs:1:"));

        // Direct single-file search bypasses .gitignore so explicitly targeted files still work.
        let single_file = exec_grep(
            &dir.path,
            &json!({ "pattern": "FIND_ME_LOG", "path": "app.log" }),
            cancel_rx,
        )
        .await
        .expect("single file grep");
        assert!(single_file.contains("app.log:1:"));
    }

    #[tokio::test]
    async fn find_files_supports_globs_substrings_and_gitignore() {
        let dir = TempSearchDir::new();
        std::fs::write(dir.path.join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(dir.path.join("src").join("components")).unwrap();
        std::fs::create_dir_all(dir.path.join("target").join("debug")).unwrap();

        std::fs::write(dir.path.join("src").join("main.rs"), "").unwrap();
        std::fs::write(
            dir.path.join("src").join("components").join("Composer.tsx"),
            "",
        )
        .unwrap();
        std::fs::write(dir.path.join("target").join("debug").join("app.rs"), "").unwrap();

        let (_tx, cancel_rx) = watch::channel(false);

        let rs_files = exec_find_files(
            &dir.path,
            &json!({ "pattern": "*.rs" }),
            cancel_rx.clone(),
        )
        .await
        .expect("find *.rs");
        assert!(rs_files.contains("src/main.rs"));
        assert!(!rs_files.contains("Composer.tsx"));
        assert!(!rs_files.contains("target/debug/app.rs"));

        let by_substr = exec_find_files(
            &dir.path,
            &json!({ "pattern": "composer" }),
            cancel_rx.clone(),
        )
        .await
        .expect("find substr");
        assert!(by_substr.contains("src/components/Composer.tsx"));
        assert!(!by_substr.contains("src/main.rs"));

        let all_with_ignored = exec_find_files(
            &dir.path,
            &json!({ "pattern": "*.rs", "no_ignore": true }),
            cancel_rx,
        )
        .await
        .expect("find no_ignore");
        assert!(all_with_ignored.contains("target/debug/app.rs"));
    }
}
