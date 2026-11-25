use crate::db::CacheDb;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitCommit {
    pub hash: String,
    pub date: String,
    pub author: String,
    pub subject: String,
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirtyFile {
    pub status: String,
    pub path: String,
    pub changed_symbols: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChurnEntry {
    pub path: String,
    pub touches: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitOverview {
    pub is_git_repo: bool,
    pub branch: String,
    pub head_short: String,
    pub dirty_files: Vec<DirtyFile>,
    pub recent_commits: Vec<GitCommit>,
    pub hotspots: Vec<ChurnEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct GitStatusSummary {
    pub is_git_repo: bool,
    pub branch: String,
    pub head_short: String,
    pub dirty_count: usize,
}

pub fn is_git_repo(repo_root: &Path) -> bool {
    find_git_dir(repo_root).is_some()
}

pub fn collect_git_status_summary(repo_root: &Path) -> GitStatusSummary {
    let Some((git_dir, _worktree_root)) = find_git_dir(repo_root) else {
        return GitStatusSummary::default();
    };

    let head_info = read_git_head_info(&git_dir);
    let Some(status_out) = run_git(repo_root, &["status", "--porcelain=v1", "-uall"]) else {
        return GitStatusSummary::default();
    };

    let dirty_count = parse_status_porcelain(&status_out).len();
    let branch = head_info
        .branch
        .unwrap_or_else(|| current_branch(repo_root));
    let head_short = head_info.head_short.unwrap_or_default();

    GitStatusSummary {
        is_git_repo: true,
        branch,
        head_short,
        dirty_count,
    }
}

pub fn collect_git_overview(repo_root: &Path, db: &CacheDb, commit_limit: usize) -> GitOverview {
    let Some((git_dir, worktree_root)) = find_git_dir(repo_root) else {
        return GitOverview::default();
    };

    let log_limit = commit_limit.max(50);
    let log_limit_str = log_limit.to_string();

    let (status_out, log_out, head_info) = std::thread::scope(|scope| {
        let status_handle =
            scope.spawn(|| run_git(repo_root, &["status", "--porcelain=v1", "-uall"]));
        let log_handle = scope.spawn(|| {
            run_git(
                repo_root,
                &[
                    "log",
                    "-n",
                    &log_limit_str,
                    "--name-only",
                    "--pretty=format:COMMIT%x1f%h%x1f%ad%x1f%an%x1f%s",
                    "--date=short",
                ],
            )
        });
        let head_info = read_git_head_info(&git_dir);
        let status_out = status_handle.join().unwrap_or(None);
        let log_out = log_handle.join().unwrap_or(None);
        (status_out, log_out, head_info)
    });

    if status_out.is_none() && log_out.is_none() {
        return GitOverview::default();
    }

    let all_commits = log_out
        .as_deref()
        .map(parse_git_log_commits)
        .unwrap_or_default();
    let head_exists = !all_commits.is_empty();
    let head_short = all_commits
        .first()
        .map(|c| c.hash.clone())
        .or(head_info.head_short)
        .unwrap_or_default();
    let branch = head_info
        .branch
        .unwrap_or_else(|| current_branch(repo_root));

    let hotspots = compute_hotspots_from_commits(&all_commits, 50);
    let recent_commits: Vec<GitCommit> = all_commits.into_iter().take(commit_limit).collect();

    let status_entries = status_out
        .as_deref()
        .map(parse_status_porcelain)
        .unwrap_or_default();

    let dirty_files = if status_entries.is_empty() {
        Vec::new()
    } else {
        collect_dirty_files_from_status(
            repo_root,
            db,
            &worktree_root,
            status_entries,
            head_exists,
        )
    };

    GitOverview {
        is_git_repo: true,
        branch,
        head_short,
        dirty_files,
        recent_commits,
        hotspots,
    }
}

pub fn collect_file_history(repo_root: &Path, rel_path: &str, limit: usize) -> Vec<GitCommit> {
    if limit == 0 || rel_path.trim().is_empty() || find_git_dir(repo_root).is_none() {
        return Vec::new();
    }

    let norm_path = normalize_rel_path(rel_path.trim());
    if norm_path.is_empty() {
        return Vec::new();
    }

    let limit_str = limit.to_string();
    let Some(out) = run_git(
        repo_root,
        &[
            "log",
            "-n",
            &limit_str,
            "--pretty=format:%h%x1f%ad%x1f%an%x1f%s",
            "--date=short",
            "--",
            &norm_path,
        ],
    ) else {
        return Vec::new();
    };

    let mut commits = Vec::new();
    for raw_line in out.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(4, '\x1f');
        let hash = parts.next().unwrap_or("").trim().to_string();
        let date = parts.next().unwrap_or("").trim().to_string();
        let author = parts.next().unwrap_or("").trim().to_string();
        let subject = parts.next().unwrap_or("").trim().to_string();
        if hash.is_empty() {
            continue;
        }
        commits.push(GitCommit {
            hash,
            date,
            author,
            subject,
            files: Vec::new(),
        });
    }
    commits
}

pub fn collect_files_history(
    repo_root: &Path,
    rel_paths: &[String],
    limit: usize,
) -> Vec<GitCommit> {
    if limit == 0 || rel_paths.is_empty() || find_git_dir(repo_root).is_none() {
        return Vec::new();
    }

    let mut norm_paths: Vec<String> = Vec::with_capacity(rel_paths.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(rel_paths.len());
    for raw in rel_paths {
        let norm = normalize_rel_path(raw.trim());
        if !norm.is_empty() && seen.insert(norm.clone()) {
            norm_paths.push(norm);
        }
    }
    if norm_paths.is_empty() {
        return Vec::new();
    }

    let limit_str = limit.to_string();
    let mut args: Vec<&str> = Vec::with_capacity(7 + norm_paths.len());
    args.push("log");
    args.push("-n");
    args.push(&limit_str);
    args.push("--name-only");
    args.push("--pretty=format:COMMIT%x1f%h%x1f%ad%x1f%an%x1f%s");
    args.push("--date=short");
    args.push("--");
    for p in &norm_paths {
        args.push(p.as_str());
    }

    let Some(out) = run_git(repo_root, &args) else {
        return Vec::new();
    };
    parse_git_log_commits(&out)
}

pub fn collect_diff_symbols(
    repo_root: &Path,
    db: &CacheDb,
    since_ref: Option<&str>,
) -> Vec<DirtyFile> {
    let Some((git_dir, worktree_root)) = find_git_dir(repo_root) else {
        return Vec::new();
    };
    let show_prefix = compute_show_prefix(repo_root, &worktree_root);

    if let Some(target_ref) = since_ref {
        let trimmed_ref = target_ref.trim();
        if trimmed_ref.is_empty() || trimmed_ref.starts_with('-') {
            return Vec::new();
        }
        let Some(diff_out) = run_git(repo_root, &["diff", "-U0", trimmed_ref]) else {
            return Vec::new();
        };
        let parsed = parse_diff_output(&diff_out);
        return parsed
            .into_iter()
            .map(|entry| {
                let changed_symbols =
                    lookup_changed_symbols(db, &entry.path, &show_prefix, &entry.hunks);
                DirtyFile {
                    status: entry.status,
                    path: entry.path,
                    changed_symbols,
                }
            })
            .collect();
    }

    let status_entries = run_git(repo_root, &["status", "--porcelain=v1", "-uall"])
        .map(|s| parse_status_porcelain(&s))
        .unwrap_or_default();
    if status_entries.is_empty() {
        return Vec::new();
    }

    let head_exists = read_git_head_info(&git_dir)
        .head_short
        .is_some_and(|s| !s.is_empty())
        || has_head_commit(repo_root);
    collect_dirty_files_from_status(repo_root, db, &worktree_root, status_entries, head_exists)
}

fn collect_dirty_files_from_status(
    repo_root: &Path,
    db: &CacheDb,
    worktree_root: &Path,
    status_entries: Vec<(String, String)>,
    head_exists: bool,
) -> Vec<DirtyFile> {
    let needs_diff = status_entries.iter().any(|(st, _)| st != "??");
    if !needs_diff {
        return status_entries
            .into_iter()
            .map(|(status, path)| DirtyFile {
                status,
                path,
                changed_symbols: Vec::new(),
            })
            .collect();
    }

    let show_prefix = compute_show_prefix(repo_root, worktree_root);
    let mut diff_entries: Vec<DiffFileData> = Vec::new();
    let mut diff_idx_by_path: HashMap<String, usize> = HashMap::new();

    if head_exists {
        if let Some(diff_out) = run_git(repo_root, &["diff", "HEAD", "-U0"]) {
            merge_diff_entries(&diff_out, &mut diff_entries, &mut diff_idx_by_path);
        }
    } else {
        let (unstaged_out, cached_out) = std::thread::scope(|scope| {
            let h1 = scope.spawn(|| run_git(repo_root, &["diff", "-U0"]));
            let h2 = scope.spawn(|| run_git(repo_root, &["diff", "--cached", "-U0"]));
            (h1.join().unwrap_or(None), h2.join().unwrap_or(None))
        });
        if let Some(diff_out) = unstaged_out {
            merge_diff_entries(&diff_out, &mut diff_entries, &mut diff_idx_by_path);
        }
        if let Some(cached_out) = cached_out {
            merge_diff_entries(&cached_out, &mut diff_entries, &mut diff_idx_by_path);
        }
    }

    let mut result: Vec<DirtyFile> = Vec::with_capacity(status_entries.len());
    let mut seen_paths: HashSet<String> = HashSet::with_capacity(status_entries.len());

    for (status, path) in status_entries {
        seen_paths.insert(path.clone());
        let changed_symbols = if let Some(&idx) = diff_idx_by_path.get(&path) {
            lookup_changed_symbols(db, &path, &show_prefix, &diff_entries[idx].hunks)
        } else {
            Vec::new()
        };
        result.push(DirtyFile {
            status,
            path,
            changed_symbols,
        });
    }

    for entry in diff_entries {
        if seen_paths.insert(entry.path.clone()) {
            let changed_symbols =
                lookup_changed_symbols(db, &entry.path, &show_prefix, &entry.hunks);
            result.push(DirtyFile {
                status: entry.status,
                path: entry.path,
                changed_symbols,
            });
        }
    }

    result
}

#[derive(Debug, Clone)]
struct DiffFileData {
    status: String,
    path: String,
    hunks: Vec<(u32, u32)>,
}

fn merge_diff_entries(
    diff_out: &str,
    dest: &mut Vec<DiffFileData>,
    idx_map: &mut HashMap<String, usize>,
) {
    for entry in parse_diff_output(diff_out) {
        if let Some(&existing_idx) = idx_map.get(&entry.path) {
            dest[existing_idx].hunks.extend(entry.hunks);
        } else {
            let idx = dest.len();
            idx_map.insert(entry.path.clone(), idx);
            dest.push(entry);
        }
    }
}

fn parse_git_log_commits(out: &str) -> Vec<GitCommit> {
    let mut commits: Vec<GitCommit> = Vec::new();
    let mut current: Option<GitCommit> = None;
    let mut seen_files: HashSet<String> = HashSet::new();

    for raw_line in out.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("COMMIT\x1f") {
            if let Some(prev) = current.take() {
                commits.push(prev);
            }
            seen_files.clear();
            let mut parts = rest.splitn(4, '\x1f');
            let hash = parts.next().unwrap_or("").trim().to_string();
            let date = parts.next().unwrap_or("").trim().to_string();
            let author = parts.next().unwrap_or("").trim().to_string();
            let subject = parts.next().unwrap_or("").trim().to_string();
            if hash.is_empty() {
                current = None;
            } else {
                current = Some(GitCommit {
                    hash,
                    date,
                    author,
                    subject,
                    files: Vec::new(),
                });
            }
        } else if !line.trim().is_empty() {
            if let Some(cur) = current.as_mut() {
                let path = unquote_git_path(line);
                if !path.is_empty() && seen_files.insert(path.clone()) {
                    cur.files.push(path);
                }
            }
        }
    }

    if let Some(last) = current.take() {
        commits.push(last);
    }

    commits
}

fn compute_hotspots_from_commits(commits: &[GitCommit], max_commits: usize) -> Vec<ChurnEntry> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for commit in commits.iter().take(max_commits) {
        for path in &commit.files {
            if !path.is_empty() {
                *counts.entry(path.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut entries: Vec<ChurnEntry> = counts
        .into_iter()
        .map(|(path, touches)| ChurnEntry { path, touches })
        .collect();
    entries.sort_by(|a, b| b.touches.cmp(&a.touches).then_with(|| a.path.cmp(&b.path)));
    entries.truncate(10);
    entries
}

fn lookup_changed_symbols(
    db: &CacheDb,
    path: &str,
    show_prefix: &str,
    ranges: &[(u32, u32)],
) -> Vec<String> {
    if ranges.is_empty() {
        return Vec::new();
    }

    let file = match db.get_file_by_path(path) {
        Ok(Some(f)) => Some(f),
        Ok(None) if !show_prefix.is_empty() => path
            .strip_prefix(show_prefix)
            .and_then(|sub| db.get_file_by_path(sub).ok().flatten()),
        _ => None,
    };

    let Some(file) = file else {
        return Vec::new();
    };

    let Ok(symbols) = db.list_symbols_for_file(file.id) else {
        return Vec::new();
    };

    let mut changed = Vec::new();
    let mut seen = HashSet::new();
    for sym in symbols {
        let sym_start = sym.start_line;
        let sym_end = sym.end_line.max(sym.start_line);
        let overlaps = ranges
            .iter()
            .any(|&(h_start, h_end)| sym_start <= h_end && h_start <= sym_end);
        if overlaps {
            let label = if sym.qualified_name.is_empty() {
                sym.name
            } else {
                sym.qualified_name
            };
            if seen.insert(label.clone()) {
                changed.push(label);
            }
        }
    }
    changed
}

#[derive(Debug, Default)]
struct GitHeadInfo {
    branch: Option<String>,
    head_short: Option<String>,
}

fn find_git_dir(repo_root: &Path) -> Option<(PathBuf, PathBuf)> {
    if !repo_root.is_dir() {
        return None;
    }
    let clean = clean_git_root(repo_root);
    if clean.components().any(|c| c.as_os_str() == ".git") {
        return None;
    }
    let mut cur: Option<&Path> = Some(&clean);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() && dot_git.join("HEAD").is_file() {
            return Some((dot_git, dir.to_path_buf()));
        }
        if dot_git.is_file() {
            if let Ok(text) = std::fs::read_to_string(&dot_git) {
                if let Some(rest) = text.trim().strip_prefix("gitdir:") {
                    let raw_gd = rest.trim();
                    let gd_path = Path::new(raw_gd);
                    let resolved = if gd_path.is_absolute() {
                        gd_path.to_path_buf()
                    } else {
                        dir.join(gd_path)
                    };
                    if resolved.join("HEAD").is_file() {
                        return Some((resolved, dir.to_path_buf()));
                    }
                }
            }
        }
        cur = dir.parent();
    }
    None
}

fn resolve_common_git_dir(git_dir: &Path) -> PathBuf {
    let commondir_path = git_dir.join("commondir");
    if let Ok(text) = std::fs::read_to_string(&commondir_path) {
        let rel = text.trim();
        if !rel.is_empty() {
            let p = Path::new(rel);
            if p.is_absolute() {
                return p.to_path_buf();
            }
            return git_dir.join(p);
        }
    }
    git_dir.to_path_buf()
}

fn read_ref_oid(git_dir: &Path, ref_name: &str) -> Option<String> {
    let mut search_dirs = vec![git_dir.to_path_buf()];
    let common = resolve_common_git_dir(git_dir);
    if common != git_dir {
        search_dirs.push(common.clone());
    }

    for dir in &search_dirs {
        let ref_path = dir.join(ref_name);
        if let Ok(raw) = std::fs::read_to_string(&ref_path) {
            let trimmed = raw.trim();
            if trimmed.len() >= 7 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(trimmed.to_string());
            }
        }
    }

    let packed_path = common.join("packed-refs");
    if let Ok(packed) = std::fs::read_to_string(&packed_path) {
        for line in packed.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('^') {
                continue;
            }
            if let Some((oid, name)) = trimmed.split_once(' ') {
                if name.trim() == ref_name
                    && oid.len() >= 7
                    && oid.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Some(oid.to_string());
                }
            }
        }
    }

    None
}

fn read_git_head_info(git_dir: &Path) -> GitHeadInfo {
    let Ok(raw_head) = std::fs::read_to_string(git_dir.join("HEAD")) else {
        return GitHeadInfo::default();
    };
    let head = raw_head.trim();
    if let Some(ref_part) = head.strip_prefix("ref:") {
        let ref_name = ref_part.trim();
        if ref_name.is_empty() || ref_name == "refs/heads/.invalid" {
            return GitHeadInfo::default();
        }
        let branch = ref_name
            .strip_prefix("refs/heads/")
            .unwrap_or(ref_name)
            .to_string();
        let head_short = read_ref_oid(git_dir, ref_name).map(|oid| oid[..7].to_string());
        return GitHeadInfo {
            branch: Some(branch),
            head_short,
        };
    }

    if head.len() >= 7 && head.bytes().all(|b| b.is_ascii_hexdigit()) {
        return GitHeadInfo {
            branch: Some("HEAD".to_string()),
            head_short: Some(head[..7].to_string()),
        };
    }

    GitHeadInfo::default()
}

fn compute_show_prefix(repo_root: &Path, worktree_root: &Path) -> String {
    let clean = clean_git_root(repo_root);
    if clean == worktree_root {
        return String::new();
    }
    if let Ok(rel) = clean.strip_prefix(worktree_root) {
        let norm = normalize_rel_path(&rel.to_string_lossy());
        let trimmed = norm.trim_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        return format!("{trimmed}/");
    }
    git_show_prefix(repo_root)
}

fn has_head_commit(repo_root: &Path) -> bool {
    run_git(repo_root, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_some()
}

fn current_branch(repo_root: &Path) -> String {
    if let Some(out) = run_git(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        let trimmed = out.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(out) = run_git(repo_root, &["symbolic-ref", "--short", "HEAD"]) {
        let trimmed = out.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    String::new()
}

fn git_show_prefix(repo_root: &Path) -> String {
    run_git(repo_root, &["rev-parse", "--show-prefix"])
        .map(|s| normalize_rel_path(s.trim()))
        .unwrap_or_default()
}

fn clean_git_root(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn run_git(repo_root: &Path, args: &[&str]) -> Option<String> {
    if !repo_root.is_dir() {
        return None;
    }

    let clean_root = clean_git_root(repo_root);
    let mut cmd = Command::new("git");
    cmd.env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("-c")
        .arg("diff.noprefix=false")
        .arg("-c")
        .arg("diff.mnemonicPrefix=false")
        .arg("-C")
        .arg(&clean_root)
        .args(args);

    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn parse_status_porcelain(output: &str) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        let bytes = line.as_bytes();
        if bytes.len() < 4 || !bytes[0].is_ascii() || !bytes[1].is_ascii() || bytes[2] != b' ' {
            continue;
        }
        let code_slice = &line[..2];
        let trimmed_code = code_slice.trim();
        let status = if trimmed_code.is_empty() {
            "M".to_string()
        } else {
            trimmed_code.to_string()
        };
        let rest = &line[3..];
        let is_rename_or_copy = code_slice.contains('R') || code_slice.contains('C');
        let path = parse_porcelain_path(rest, is_rename_or_copy);
        if !path.is_empty() {
            entries.push((status, path));
        }
    }
    entries
}

fn parse_porcelain_path(rest: &str, is_rename_or_copy: bool) -> String {
    if !is_rename_or_copy {
        return unquote_git_path(rest);
    }
    if rest.starts_with('"') {
        if let Some(end_quote) = find_closing_quote(rest) {
            let after_first = &rest[end_quote + 1..];
            if let Some(target) = after_first.strip_prefix(" -> ") {
                return unquote_git_path(target);
            }
        }
    }
    if let Some((_, target)) = rest.split_once(" -> ") {
        return unquote_git_path(target);
    }
    unquote_git_path(rest)
}

fn parse_diff_output(diff_text: &str) -> Vec<DiffFileData> {
    let mut files: Vec<DiffFileData> = Vec::new();
    let mut current: Option<DiffFileData> = None;
    let mut in_header = false;

    for raw_line in diff_text.lines() {
        let line = raw_line.trim_end_matches('\r');

        if line.starts_with("diff --git ") {
            if let Some(prev) = current.take() {
                if !prev.path.is_empty() {
                    files.push(prev);
                }
            }
            in_header = true;
            let fallback_path = parse_diff_git_b_path(line).unwrap_or_default();
            current = Some(DiffFileData {
                status: "M".to_string(),
                path: fallback_path,
                hunks: Vec::new(),
            });
            continue;
        }

        if let Some(rest) = line.strip_prefix("diff --cc ") {
            if let Some(prev) = current.take() {
                if !prev.path.is_empty() {
                    files.push(prev);
                }
            }
            in_header = true;
            current = Some(DiffFileData {
                status: "UU".to_string(),
                path: unquote_git_path(rest),
                hunks: Vec::new(),
            });
            continue;
        }

        let Some(cur) = current.as_mut() else {
            continue;
        };

        if in_header {
            if line.starts_with("@@ ") || line.starts_with("@@@ ") {
                in_header = false;
                if let Some(range) = parse_hunk_new_range(line) {
                    cur.hunks.push(range);
                }
            } else if line.starts_with("new file mode ") {
                cur.status = "A".to_string();
            } else if line.starts_with("deleted file mode ") {
                cur.status = "D".to_string();
            } else if line.starts_with("rename from ") {
                cur.status = "R".to_string();
            } else if let Some(p) = line.strip_prefix("rename to ") {
                cur.status = "R".to_string();
                cur.path = unquote_git_path(p);
            } else if line.starts_with("copy from ") {
                cur.status = "C".to_string();
            } else if let Some(p) = line.strip_prefix("copy to ") {
                cur.status = "C".to_string();
                cur.path = unquote_git_path(p);
            } else if line == "+++ /dev/null" {
                cur.status = "D".to_string();
            } else if let Some(p) = parse_diff_header_path(line, "+++ ", "b/") {
                cur.path = p;
            } else if line.starts_with("--- ") && cur.path.is_empty() {
                if let Some(p) = parse_diff_header_path(line, "--- ", "a/") {
                    cur.path = p;
                }
            }
        } else if line.starts_with("@@ ") || line.starts_with("@@@ ") {
            if let Some(range) = parse_hunk_new_range(line) {
                cur.hunks.push(range);
            }
        }
    }

    if let Some(last) = current.take() {
        if !last.path.is_empty() {
            files.push(last);
        }
    }

    files
}

fn parse_diff_git_b_path(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;

    // Check quoted first token or quoted second token.
    if rest.starts_with('"') {
        if let Some(end_quote) = find_closing_quote(rest) {
            let second = rest[end_quote + 1..].trim_start();
            let decoded = unquote_git_path(second);
            let stripped = decoded.strip_prefix("b/").unwrap_or(&decoded);
            return Some(normalize_rel_path(stripped));
        }
    }

    if rest.ends_with('"') {
        if let Some((_, quoted_tail)) = rest.rsplit_once(" \"b/") {
            let reconstructed = format!("\"{}", quoted_tail);
            return Some(unquote_git_path(&reconstructed));
        }
    }

    // Match `a/<X> b/<X>` even when paths contain spaces.
    if let Some(a_rest) = rest.strip_prefix("a/") {
        for (idx, _) in a_rest.match_indices(" b/") {
            let left = &a_rest[..idx];
            let right = &a_rest[idx + 3..];
            if left == right {
                return Some(normalize_rel_path(right));
            }
        }
    }

    if let Some((_, right)) = rest.rsplit_once(" b/") {
        return Some(unquote_git_path(right));
    }

    None
}

fn parse_diff_header_path(line: &str, line_prefix: &str, side_prefix: &str) -> Option<String> {
    let raw = line.strip_prefix(line_prefix)?;
    if raw == "/dev/null" {
        return None;
    }
    let decoded = unquote_git_path(raw);
    let clean = decoded.strip_prefix(side_prefix).unwrap_or(&decoded);
    let norm = normalize_rel_path(clean);
    if norm.is_empty() {
        None
    } else {
        Some(norm)
    }
}

fn parse_hunk_new_range(line: &str) -> Option<(u32, u32)> {
    let (rest, delim) = if let Some(r) = line.strip_prefix("@@@ ") {
        (r, " @@@")
    } else if let Some(r) = line.strip_prefix("@@ ") {
        (r, " @@")
    } else {
        return None;
    };

    let end_idx = rest.find(delim)?;
    let header = &rest[..end_idx];
    let plus_tok = header.split_whitespace().find(|tok| tok.starts_with('+'))?;
    let nums = &plus_tok[1..];
    let (new_s, new_c) = if let Some((s, c)) = nums.split_once(',') {
        (s.parse::<u32>().ok()?, c.parse::<u32>().ok()?)
    } else {
        (nums.parse::<u32>().ok()?, 1u32)
    };

    let hunk_start = new_s;
    let hunk_end = new_s.saturating_add(new_c.max(1) - 1);
    Some((hunk_start, hunk_end))
}

fn find_closing_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first().copied() != Some(b'"') {
        return None;
    }
    let mut i = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn normalize_rel_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('\r');
    let slash = trimmed.replace('\\', "/");
    slash.strip_prefix("./").unwrap_or(&slash).to_string()
}

fn unquote_git_path(raw: &str) -> String {
    let s = raw.trim_end_matches('\r');
    if !(s.starts_with('"') && s.ends_with('"') && s.len() >= 2) {
        return normalize_rel_path(s);
    }

    let inner = &s[1..s.len() - 1];
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0C);
                    i += 2;
                }
                b'v' => {
                    out.push(0x0B);
                    i += 2;
                }
                b'0'..=b'3'
                    if i + 3 < bytes.len()
                        && (b'0'..=b'7').contains(&bytes[i + 2])
                        && (b'0'..=b'7').contains(&bytes[i + 3]) =>
                {
                    let val = ((bytes[i + 1] - b'0') << 6)
                        | ((bytes[i + 2] - b'0') << 3)
                        | (bytes[i + 3] - b'0');
                    out.push(val);
                    i += 4;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }

    let decoded = String::from_utf8_lossy(&out);
    normalize_rel_path(&decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::FileIndexEntry;
    use crate::parser;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(prefix: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ctxmap_git_info_{}_{}_{}",
                prefix,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = CacheDb::remove_repo_cache(&self.path);
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn git_exec(dir: &Path, args: &[&str]) {
        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(dir).args(args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn test_parse_hunk_new_range_variants() {
        assert_eq!(
            parse_hunk_new_range("@@ -10,2 +15,7 @@ pub fn foo()"),
            Some((15, 21))
        );
        assert_eq!(parse_hunk_new_range("@@ -0,0 +1,20 @@"), Some((1, 20)));
        assert_eq!(parse_hunk_new_range("@@ -5 +5 @@"), Some((5, 5)));
        assert_eq!(parse_hunk_new_range("@@ -10,3 +9,0 @@"), Some((9, 9)));
        assert_eq!(parse_hunk_new_range("@@ -1,5 +0,0 @@"), Some((0, 0)));
        assert_eq!(
            parse_hunk_new_range("@@@ -10,2 -12,2 +11,4 @@@"),
            Some((11, 14))
        );
    }

    #[test]
    fn test_unquote_and_status_parsing() {
        assert_eq!(
            unquote_git_path(r#""src/caf\303\251 file.rs""#),
            "src/café file.rs"
        );
        let status_out = concat!(
            " M src/lib.rs\n",
            "M  src/main.rs\n",
            "MM src/db.rs\n",
            "A  src/new.rs\n",
            " D src/old.rs\n",
            "R  src/a.rs -> src/b.rs\n",
            "bad\n",
            "??x skip\n",
            "?? \"dir/my file.rs\"\n",
        );
        let parsed = parse_status_porcelain(status_out);
        assert_eq!(
            parsed,
            vec![
                ("M".to_string(), "src/lib.rs".to_string()),
                ("M".to_string(), "src/main.rs".to_string()),
                ("MM".to_string(), "src/db.rs".to_string()),
                ("A".to_string(), "src/new.rs".to_string()),
                ("D".to_string(), "src/old.rs".to_string()),
                ("R".to_string(), "src/b.rs".to_string()),
                ("??".to_string(), "dir/my file.rs".to_string()),
            ]
        );
    }

    #[test]
    fn test_parse_diff_output_ignores_hunk_dashes() {
        let diff = "\
diff --git a/notes.md b/notes.md
index 111..222 100644
--- a/notes.md
+++ b/notes.md
@@ -3,2 +3,1 @@
---
-old
+new
@@ -10,0 +11 @@
+added
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
index 111..000
--- a/gone.rs
+++ /dev/null
@@ -1,5 +0,0 @@
-fn dead() {}
";
        let files = parse_diff_output(diff);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].status, "M");
        assert_eq!(files[0].path, "notes.md");
        assert_eq!(files[0].hunks, vec![(3, 3), (11, 11)]);
        assert_eq!(files[1].status, "D");
        assert_eq!(files[1].path, "gone.rs");
        assert_eq!(files[1].hunks, vec![(0, 0)]);
    }

    #[test]
    fn test_non_git_folder_graceful() {
        let dir = TestDir::new("nongit");
        assert!(!is_git_repo(&dir.path));
        let db = CacheDb::open(&dir.path).expect("open db");
        let ov = collect_git_overview(&dir.path, &db, 10);
        assert!(!ov.is_git_repo);
        assert!(ov.branch.is_empty());
        assert!(ov.head_short.is_empty());
        assert!(ov.dirty_files.is_empty());
        assert!(ov.recent_commits.is_empty());
        assert!(ov.hotspots.is_empty());
        assert!(collect_file_history(&dir.path, "src/lib.rs", 10).is_empty());
        assert!(collect_diff_symbols(&dir.path, &db, None).is_empty());
    }

    #[test]
    fn test_zero_commit_repo_graceful() {
        let dir = TestDir::new("zero_commits");
        git_exec(&dir.path, &["init"]);

        let src_dir = dir.path.join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        let lib_content = "pub fn staged_fn() -> i32 {\n    42\n}\n";
        fs::write(src_dir.join("lib.rs"), lib_content).expect("write lib.rs");
        fs::write(dir.path.join("untracked.txt"), "hello\n").expect("write untracked");

        git_exec(&dir.path, &["add", "src/lib.rs"]);

        let mut db = CacheDb::open(&dir.path).expect("open db");
        let parsed = parser::parse_file("src/lib.rs", lib_content);
        db.upsert_file_batch(&[FileIndexEntry {
            path: "src/lib.rs".to_string(),
            size_bytes: lib_content.len() as u64,
            mtime_secs: 1,
            hash: "h1".to_string(),
            content: lib_content.to_string(),
            parsed,
        }])
        .expect("upsert");

        assert!(is_git_repo(&dir.path));
        let ov = collect_git_overview(&dir.path, &db, 10);
        assert!(ov.is_git_repo);
        assert!(ov.head_short.is_empty());
        assert!(ov.recent_commits.is_empty());
        assert!(ov.hotspots.is_empty());
        assert_eq!(ov.dirty_files.len(), 2);

        let staged = ov
            .dirty_files
            .iter()
            .find(|d| d.path == "src/lib.rs")
            .expect("staged file");
        assert_eq!(staged.status, "A");
        assert_eq!(staged.changed_symbols, vec!["staged_fn"]);

        let untracked = ov
            .dirty_files
            .iter()
            .find(|d| d.path == "untracked.txt")
            .expect("untracked file");
        assert_eq!(untracked.status, "??");
        assert!(untracked.changed_symbols.is_empty());
    }

    #[test]
    fn test_repo_overview_diff_symbols_and_history() {
        let dir = TestDir::new("full_repo");
        git_exec(&dir.path, &["init"]);
        git_exec(&dir.path, &["config", "user.name", "Test User"]);
        git_exec(&dir.path, &["config", "user.email", "test@example.com"]);
        git_exec(&dir.path, &["config", "commit.gpgsign", "false"]);

        let src_dir = dir.path.join("src");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        let v1 = "\
pub fn alpha() -> i32 {
    1
}

pub fn beta() -> i32 {
    2
}
";
        fs::write(src_dir.join("lib.rs"), v1).expect("write v1");
        git_exec(&dir.path, &["add", "src/lib.rs"]);
        git_exec(&dir.path, &["commit", "-m", "Initial commit"]);

        let v2 = "\
pub fn alpha() -> i32 {
    1
}

pub fn beta() -> i32 {
    99
}
";
        fs::write(src_dir.join("lib.rs"), v2).expect("write v2");
        fs::write(dir.path.join("notes.txt"), "scratch\n").expect("write notes");

        let mut db = CacheDb::open(&dir.path).expect("open db");
        let parsed = parser::parse_file("src/lib.rs", v2);
        db.upsert_file_batch(&[FileIndexEntry {
            path: "src/lib.rs".to_string(),
            size_bytes: v2.len() as u64,
            mtime_secs: 2,
            hash: "h2".to_string(),
            content: v2.to_string(),
            parsed,
        }])
        .expect("upsert");

        let ov = collect_git_overview(&dir.path, &db, 10);
        assert!(ov.is_git_repo);
        assert!(!ov.branch.is_empty());
        assert!(!ov.head_short.is_empty());
        assert_eq!(ov.recent_commits.len(), 1);
        assert_eq!(ov.recent_commits[0].subject, "Initial commit");
        assert_eq!(ov.recent_commits[0].files, vec!["src/lib.rs"]);
        assert_eq!(ov.hotspots.len(), 1);
        assert_eq!(ov.hotspots[0].path, "src/lib.rs");
        assert_eq!(ov.hotspots[0].touches, 1);

        let dirty_lib = ov
            .dirty_files
            .iter()
            .find(|d| d.path == "src/lib.rs")
            .expect("dirty lib.rs");
        assert_eq!(dirty_lib.status, "M");
        assert_eq!(dirty_lib.changed_symbols, vec!["beta"]);

        let since_head = collect_diff_symbols(&dir.path, &db, Some("HEAD"));
        assert_eq!(since_head.len(), 1);
        assert_eq!(since_head[0].path, "src/lib.rs");
        assert_eq!(since_head[0].changed_symbols, vec!["beta"]);

        let hist = collect_file_history(&dir.path, "src/lib.rs", 5);
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].subject, "Initial commit");

        assert!(collect_files_history(&dir.path, &[], 5).is_empty());
        let multi_hist = collect_files_history(
            &dir.path,
            &["src/lib.rs".to_string(), "notes.txt".to_string()],
            6,
        );
        assert_eq!(multi_hist.len(), 1);
        assert_eq!(multi_hist[0].subject, "Initial commit");
        assert_eq!(multi_hist[0].files, vec!["src/lib.rs"]);

        let status_sum = collect_git_status_summary(&dir.path);
        assert!(status_sum.is_git_repo);
        assert!(!status_sum.branch.is_empty());
        assert!(!status_sum.head_short.is_empty());
        assert_eq!(status_sum.dirty_count, 2);
    }
}
