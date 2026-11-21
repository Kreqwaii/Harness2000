use std::{
    collections::HashSet,
    io::{ErrorKind, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Output, Stdio},
};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use uuid::Uuid;

use crate::tools::job_object::{default_workspace_dir, strip_verbatim_prefix, CREATE_NO_WINDOW};

const SHADOW_EXCLUDE_CONTENT: &str = "\
.git/
.git
target/
target_*/
target-*/
node_modules/
.venv/
venv/
__pycache__/
dist/
build/
.next/
.turbo/
*.db-wal
*.db-shm
*_snapshots/
*_attachments/
OldVer/
*.pdb
*.rlib
*.rmeta
*.ilk
*.gguf
";

const GIT_CONFIG_PAIRS: &[(&str, &str)] = &[
    ("core.bare", "false"),
    ("core.autocrlf", "false"),
    ("core.safecrlf", "false"),
    ("core.quotepath", "false"),
    ("core.longpaths", "true"),
    ("core.fscache", "true"),
    ("gc.auto", "0"),
];

/// Normalizes a filesystem path into a case-folded key on Windows for path comparison.
pub fn normalize_cmp_path(path: &Path) -> String {
    let stripped = strip_verbatim_prefix(path);
    #[cfg(windows)]
    {
        stripped.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped
    }
}

/// Returns true when `project_path` is an existing directory safe for whole-tree shadow snapshots.
pub fn is_safe_project_root(project_path: &Path) -> bool {
    if !project_path.is_dir() {
        return false;
    }

    let clean = PathBuf::from(strip_verbatim_prefix(project_path));
    if clean.parent().is_none() {
        return false;
    }

    let cmp = normalize_cmp_path(&clean);
    if cmp == normalize_cmp_path(&default_workspace_dir()) {
        return false;
    }

    if let Ok(profile) = std::env::var("USERPROFILE").or_else(|_| std::env::var("HOME")) {
        if cmp == normalize_cmp_path(Path::new(&profile)) {
            return false;
        }
    }

    true
}

/// Captures the current project directory tree into an isolated shadow git repo and returns the tree hash.
pub fn capture_tree(shadow_dir: &Path, project_path: &Path) -> Result<String, String> {
    if !project_path.is_dir() {
        return Err(format!(
            "Project directory does not exist: {}",
            strip_verbatim_prefix(project_path)
        ));
    }

    ensure_shadow_repo(shadow_dir)?;

    let stale_lock = shadow_dir.join("index.lock");
    if stale_lock.exists() {
        let _ = clear_readonly_and_remove_file(&stale_lock);
    }

    let add_out = run_git(shadow_dir, Some(project_path), &["add", "-A"], None, None)?;
    if !add_out.status.success() {
        return Err(format_git_err("git add -A", &add_out));
    }

    let tree_out = run_git(shadow_dir, None, &["write-tree"], None, None)?;
    if !tree_out.status.success() {
        return Err(format_git_err("git write-tree", &tree_out));
    }

    let hash = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
    if hash.is_empty() {
        return Err("git write-tree returned empty hash".to_string());
    }

    Ok(hash)
}

/// Returns relative forward-slash paths that differ between two shadow tree hashes.
pub fn diff_tree_paths(
    shadow_dir: &Path,
    from_tree: &str,
    to_tree: &str,
) -> Result<Vec<String>, String> {
    if from_tree == to_tree {
        return Ok(Vec::new());
    }

    let out = run_git(
        shadow_dir,
        None,
        &["diff-tree", "--no-commit-id", "-r", "--name-only", "-z", from_tree, to_tree],
        None,
        None,
    )?;
    if !out.status.success() {
        return Err(format_git_err("git diff-tree", &out));
    }

    Ok(parse_nul_paths(&out.stdout))
}

/// Restores `touched_paths` in `project_path` to their exact state in `target_before_tree`,
/// deleting paths that did not exist in `target_before_tree`. Returns normalized keys of processed disk paths.
pub fn restore_paths_from_tree(
    shadow_dir: &Path,
    project_path: &Path,
    target_before_tree: &str,
    touched_paths: &[String],
) -> Result<HashSet<String>, String> {
    if touched_paths.is_empty() {
        return Ok(HashSet::new());
    }
    if !project_path.is_dir() {
        return Err(format!(
            "Project directory does not exist: {}",
            strip_verbatim_prefix(project_path)
        ));
    }

    let existing_in_tree = list_tree_paths(shadow_dir, target_before_tree)?;

    let mut seen = HashSet::new();
    let mut to_restore = Vec::new();
    let mut to_delete = Vec::new();
    let mut restored_keys = HashSet::new();

    for raw in touched_paths {
        let rel = raw.trim();
        if rel.is_empty() || !is_safe_rel_path(rel) || !seen.insert(rel.to_string()) {
            continue;
        }
        let disk_path = join_rel_path(project_path, rel);
        let (_, canon_disk) = super::file_backups::normalize_backup_target(&disk_path);
        restored_keys.insert(normalize_cmp_path(&canon_disk));

        if existing_in_tree.contains(rel) {
            to_restore.push(rel.to_string());
        } else {
            to_delete.push(rel.to_string());
        }
    }

    for rel in &to_restore {
        prepare_path_for_restore(project_path, rel)?;
    }

    if !to_restore.is_empty() {
        restore_tree_entries(shadow_dir, project_path, target_before_tree, &to_restore)?;
    }

    for rel in &to_delete {
        let disk_path = join_rel_path(project_path, rel);
        delete_disk_entry(&disk_path)?;
        remove_empty_parent_dirs(&disk_path, project_path);
    }

    Ok(restored_keys)
}

/// Recursively deletes a directory tree, clearing Windows read-only attributes on git object files.
pub fn remove_dir_all_force(dir: &Path) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }

    let entries = std::fs::read_dir(dir)
        .map_err(|e| format!("Failed to read directory '{}': {e}", dir.display()))?;

    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed reading entry in '{}': {e}", dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| format!("Failed inspecting '{}': {e}", path.display()))?;

        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            remove_dir_all_force(&path)?;
        } else {
            clear_readonly_and_remove_file(&path)?;
        }
    }

    if let Err(err) = std::fs::remove_dir(dir) {
        if err.kind() != ErrorKind::NotFound {
            return Err(format!("Failed to remove directory '{}': {err}", dir.display()));
        }
    }

    Ok(())
}

/// Removes empty ancestor directories of `file_path` strictly below `stop_root`.
pub fn remove_empty_parent_dirs(file_path: &Path, stop_root: &Path) {
    let stop_key = normalize_cmp_path(stop_root);
    let mut current = file_path.parent();

    while let Some(dir) = current {
        if normalize_cmp_path(dir) == stop_key {
            break;
        }
        if std::fs::remove_dir(dir).is_err() {
            break;
        }
        current = dir.parent();
    }
}

fn ensure_shadow_repo(shadow_dir: &Path) -> Result<(), String> {
    let head = shadow_dir.join("HEAD");
    if !head.is_file() {
        std::fs::create_dir_all(shadow_dir).map_err(|e| {
            format!("Failed to create shadow snapshot dir '{}': {e}", shadow_dir.display())
        })?;

        let shadow_arg = strip_verbatim_prefix(shadow_dir);
        let init_out = run_git_raw(&["init", "--bare", &shadow_arg])?;
        if !init_out.status.success() {
            return Err(format_git_err("git init --bare", &init_out));
        }

        for (key, value) in GIT_CONFIG_PAIRS {
            let cfg_out = run_git(shadow_dir, None, &["config", key, value], None, None)?;
            if !cfg_out.status.success() {
                return Err(format_git_err("git config", &cfg_out));
            }
        }
    }

    let info_dir = shadow_dir.join("info");
    std::fs::create_dir_all(&info_dir).map_err(|e| {
        format!("Failed to create shadow info dir '{}': {e}", info_dir.display())
    })?;
    let exclude_path = info_dir.join("exclude");
    let needs_write = match std::fs::read_to_string(&exclude_path) {
        Ok(existing) => existing != SHADOW_EXCLUDE_CONTENT,
        Err(_) => true,
    };
    if needs_write {
        std::fs::write(&exclude_path, SHADOW_EXCLUDE_CONTENT).map_err(|e| {
            format!("Failed to write shadow exclude file '{}': {e}", exclude_path.display())
        })?;
    }

    Ok(())
}

/// Counts loose git objects under `objects/00..ff`, stopping early once `stop_at` is reached.
pub fn count_loose_objects(shadow_dir: &Path, stop_at: usize) -> usize {
    let objects_dir = shadow_dir.join("objects");
    let Ok(entries) = std::fs::read_dir(&objects_dir) else {
        return 0;
    };

    let mut count = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.len() != 2 || !name_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(sub_entries) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for sub in sub_entries.flatten() {
            if sub.file_type().map(|t| t.is_file()).unwrap_or(false) {
                count += 1;
                if count >= stop_at {
                    return count;
                }
            }
        }
    }

    count
}

/// Anchors all `live_trees` under `refs/harness-keep/*` and runs `git gc --prune=now`
/// so unreferenced loose objects from deleted chats or rewound turns are reclaimed.
pub fn gc_shadow_repo(shadow_dir: &Path, live_trees: &[String]) -> Result<usize, String> {
    if !shadow_dir.join("HEAD").is_file() {
        return Ok(0);
    }

    ensure_shadow_repo(shadow_dir)?;

    let stale_lock = shadow_dir.join("index.lock");
    if stale_lock.exists() {
        let _ = clear_readonly_and_remove_file(&stale_lock);
    }

    // Clear stale keep refs before anchoring the current DB-referenced trees.
    let keep_refs_dir = shadow_dir.join("refs").join("harness-keep");
    if keep_refs_dir.exists() {
        let _ = remove_dir_all_force(&keep_refs_dir);
    }

    let mut unique_trees: Vec<&str> = Vec::new();
    let mut seen = HashSet::new();
    for raw in live_trees {
        let trimmed = raw.trim();
        if trimmed.len() == 40
            && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
            && seen.insert(trimmed)
        {
            unique_trees.push(trimmed);
        }
    }

    let mut anchored = 0usize;
    if !unique_trees.is_empty() {
        let mut check_input = Vec::new();
        for hash in &unique_trees {
            check_input.extend_from_slice(hash.as_bytes());
            check_input.push(b'\n');
        }

        let check_out = run_git(
            shadow_dir,
            None,
            &["cat-file", "--batch-check=%(objectname) %(objecttype)"],
            None,
            Some(&check_input),
        )?;
        if !check_out.status.success() {
            return Err(format_git_err("git cat-file --batch-check", &check_out));
        }

        let mut update_input = Vec::new();
        for line in String::from_utf8_lossy(&check_out.stdout).lines() {
            let mut parts = line.split_whitespace();
            let Some(oid) = parts.next() else {
                continue;
            };
            let Some(kind) = parts.next() else {
                continue;
            };
            if kind == "tree" || kind == "commit" {
                update_input.extend_from_slice(
                    format!("update refs/harness-keep/{oid} {oid}\n").as_bytes(),
                );
                anchored += 1;
            }
        }

        if !update_input.is_empty() {
            let ref_out = run_git(
                shadow_dir,
                None,
                &["update-ref", "--stdin"],
                None,
                Some(&update_input),
            )?;
            if !ref_out.status.success() {
                return Err(format_git_err("git update-ref --stdin", &ref_out));
            }
        }
    }

    let gc_out = run_git(shadow_dir, None, &["gc", "--prune=now", "--quiet"], None, None)?;
    if !gc_out.status.success() {
        return Err(format_git_err("git gc --prune=now", &gc_out));
    }

    Ok(anchored)
}

fn list_tree_paths(shadow_dir: &Path, tree: &str) -> Result<HashSet<String>, String> {
    let out = run_git(
        shadow_dir,
        None,
        &["ls-tree", "-r", "--name-only", "-z", tree],
        None,
        None,
    )?;
    if !out.status.success() {
        return Err(format_git_err("git ls-tree", &out));
    }
    Ok(parse_nul_paths(&out.stdout).into_iter().collect())
}

fn restore_tree_entries(
    shadow_dir: &Path,
    project_path: &Path,
    target_before_tree: &str,
    to_restore: &[String],
) -> Result<(), String> {
    let tmp_index = shadow_dir.join(format!("restore_idx_{}", Uuid::new_v4()));
    let tmp_index_str = strip_verbatim_prefix(&tmp_index);

    let result = (|| -> Result<(), String> {
        let read_out = run_git(
            shadow_dir,
            None,
            &["read-tree", target_before_tree],
            Some(&tmp_index_str),
            None,
        )?;
        if !read_out.status.success() {
            return Err(format_git_err("git read-tree", &read_out));
        }

        let mut stdin_bytes = Vec::new();
        for rel in to_restore {
            stdin_bytes.extend_from_slice(rel.as_bytes());
            stdin_bytes.push(0);
        }

        let checkout_out = run_git(
            shadow_dir,
            Some(project_path),
            &["checkout-index", "-f", "-z", "--stdin"],
            Some(&tmp_index_str),
            Some(&stdin_bytes),
        )?;
        if !checkout_out.status.success() {
            return Err(format_git_err("git checkout-index", &checkout_out));
        }

        Ok(())
    })();

    let _ = clear_readonly_and_remove_file(&tmp_index);
    result
}

fn prepare_path_for_restore(project_path: &Path, rel: &str) -> Result<(), String> {
    let parts: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        return Ok(());
    }

    let mut cur = project_path.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        cur.push(part);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if !meta.file_type().is_dir() {
                clear_readonly_and_remove_file(&cur)?;
            }
        }
    }

    let target = join_rel_path(project_path, rel);
    if let Ok(meta) = std::fs::symlink_metadata(&target) {
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            remove_dir_all_force(&target)?;
        } else if meta.permissions().readonly() {
            make_writable(&target, &meta);
        }
    }

    Ok(())
}

fn delete_disk_entry(path: &Path) -> Result<(), String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!("Failed to inspect '{}': {err}", path.display()));
        }
    };

    if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
        remove_dir_all_force(path)
    } else {
        clear_readonly_and_remove_file(path)
    }
}

fn clear_readonly_and_remove_file(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.permissions().readonly() {
                make_writable(path, &meta);
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(format!("Failed to inspect '{}': {err}", path.display()));
        }
    }

    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("Failed to delete '{}': {err}", path.display())),
    }
}

#[allow(clippy::permissions_set_readonly_false)]
fn make_writable(path: &Path, meta: &std::fs::Metadata) {
    let mut perms = meta.permissions();
    perms.set_readonly(false);
    let _ = std::fs::set_permissions(path, perms);
}

fn join_rel_path(root: &Path, rel: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for seg in rel.split('/').filter(|s| !s.is_empty()) {
        out.push(seg);
    }
    out
}

fn is_safe_rel_path(rel: &str) -> bool {
    let path = Path::new(rel);
    !path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect()
}

fn run_git_raw(args: &[&str]) -> Result<Output, String> {
    let mut cmd = Command::new("git");
    cmd.args(args).env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.output()
        .map_err(|e| format!("Failed to spawn git: {e}"))
}

fn run_git(
    shadow_dir: &Path,
    work_tree: Option<&Path>,
    args: &[&str],
    index_override: Option<&str>,
    stdin_bytes: Option<&[u8]>,
) -> Result<Output, String> {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.autocrlf=false",
        "-c",
        "core.safecrlf=false",
        "-c",
        "core.quotepath=false",
        "-c",
        "core.longpaths=true",
        "-c",
        "gc.auto=0",
        "--git-dir",
    ]);
    cmd.arg(strip_verbatim_prefix(shadow_dir));

    if let Some(wt) = work_tree {
        cmd.arg("--work-tree");
        cmd.arg(strip_verbatim_prefix(wt));
    }

    cmd.args(args);
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(idx) = index_override {
        cmd.env("GIT_INDEX_FILE", idx);
    }

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    if let Some(bytes) = stdin_bytes {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn git: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(bytes)
                .map_err(|e| format!("Failed writing stdin to git: {e}"))?;
        }
        child
            .wait_with_output()
            .map_err(|e| format!("Failed waiting for git: {e}"))
    } else {
        cmd.output().map_err(|e| format!("Failed to spawn git: {e}"))
    }
}

fn format_git_err(op: &str, out: &Output) -> String {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    format!("{op} failed (code {:?}): {detail}", out.status.code())
}
