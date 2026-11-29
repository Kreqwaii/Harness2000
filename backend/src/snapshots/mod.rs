mod file_backups;
mod git_shadow;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::Utc;
use sqlx::SqlitePool;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::error::AppError;

const BACKUPS_SUBDIR: &str = "backups";
const PROJECTS_SUBDIR: &str = "projects";
const SHADOW_GC_LOOSE_THRESHOLD: usize = 300;
const BATCH_SNAPSHOT_COALESCE_WINDOW: Duration = Duration::from_millis(500);
const TURN_FINALIZE_CACHE_WINDOW: Duration = Duration::from_secs(2);

pub use file_backups::should_skip_backup_path;

#[derive(sqlx::FromRow)]
struct TurnSnapshotRow {
    project_id: Option<String>,
    project_path: Option<String>,
    before_tree: Option<String>,
    after_tree: Option<String>,
    touched_paths_json: String,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct ToolSnapshotRow {
    turn_seq: i64,
    project_id: String,
    project_path: String,
    before_tree: String,
    after_tree: Option<String>,
    touched_paths_json: String,
    created_at: String,
}

#[derive(sqlx::FromRow)]
struct MultiTurnBackupRow {
    chat_id: String,
    path_key: String,
    file_path: String,
    existed: i64,
    backup_file: Option<String>,
}

#[derive(sqlx::FromRow)]
struct TimedBackupRow {
    chat_id: String,
    path_key: String,
    file_path: String,
    existed: i64,
    backup_file: Option<String>,
    created_at: String,
}

#[derive(Clone)]
struct CachedProjectTree {
    tree_hash: String,
    captured_at: Instant,
    mutation_gen: u64,
    post_tool: bool,
}

/// Manages per-turn shadow-git project snapshots and per-file tool backups for exact rewind.
#[derive(Clone)]
pub struct SnapshotManager {
    db: SqlitePool,
    snapshots_dir: PathBuf,
    project_locks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
    backup_locks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
    captured_turns: Arc<Mutex<HashSet<(String, i64)>>>,
    project_mutation_gen: Arc<Mutex<HashMap<String, u64>>>,
    project_tree_cache: Arc<Mutex<HashMap<String, CachedProjectTree>>>,
}

impl SnapshotManager {
    /// Creates a new manager storing shadow git repos and file backups under `snapshots_dir`.
    pub fn new(db: SqlitePool, snapshots_dir: PathBuf) -> Self {
        Self {
            db,
            snapshots_dir,
            project_locks: Arc::new(Mutex::new(HashMap::new())),
            backup_locks: Arc::new(Mutex::new(HashMap::new())),
            captured_turns: Arc::new(Mutex::new(HashSet::new())),
            project_mutation_gen: Arc::new(Mutex::new(HashMap::new())),
            project_tree_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Invalidates cached shadow-git tree hashes for `project_id` after any file/shell mutation.
    pub fn invalidate_project_tree_cache(&self, project_id: Option<&str>) {
        let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let mut gen_guard = self
            .project_mutation_gen
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let entry = gen_guard.entry(pid.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        drop(gen_guard);

        let mut cache_guard = self
            .project_tree_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        cache_guard.remove(pid);
    }

    fn current_project_gen(&self, project_id: &str) -> u64 {
        self.project_mutation_gen
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(project_id)
            .copied()
            .unwrap_or(0)
    }

    fn bump_project_gen(&self, project_id: &str) -> u64 {
        let mut gen_guard = self
            .project_mutation_gen
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let entry = gen_guard.entry(project_id.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    fn fresh_cached_tree(
        &self,
        project_id: &str,
        max_age: Duration,
        require_post_tool: bool,
    ) -> Option<String> {
        let cur_gen = self.current_project_gen(project_id);
        let guard = self
            .project_tree_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.get(project_id).and_then(|cached| {
            if cached.mutation_gen == cur_gen
                && cached.captured_at.elapsed() <= max_age
                && (!require_post_tool || cached.post_tool)
            {
                Some(cached.tree_hash.clone())
            } else {
                None
            }
        })
    }

    fn store_cached_tree(
        &self,
        project_id: &str,
        tree_hash: String,
        mutation_gen: u64,
        post_tool: bool,
    ) {
        let mut guard = self
            .project_tree_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        guard.insert(
            project_id.to_string(),
            CachedProjectTree {
                tree_hash,
                captured_at: Instant::now(),
                mutation_gen,
                post_tool,
            },
        );
    }

    fn backups_root(&self) -> PathBuf {
        self.snapshots_dir.join(BACKUPS_SUBDIR)
    }

    fn shadow_repo_dir(&self, project_id: &str) -> PathBuf {
        self.snapshots_dir.join(PROJECTS_SUBDIR).join(project_id)
    }

    fn lock_for_project(&self, project_id: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self
            .project_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            guard
                .entry(project_id.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn lock_for_backup_key(&self, chat_id: &str, seq: i64, path_key: &str) -> Arc<AsyncMutex<()>> {
        let composite = format!("{chat_id}:{seq}:{path_key}");
        let mut guard = self
            .backup_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            guard
                .entry(composite)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    fn lock_for_tool_backup_key(
        &self,
        chat_id: &str,
        tool_call_id: &str,
        path_key: &str,
    ) -> Arc<AsyncMutex<()>> {
        let composite = format!("{chat_id}:tool:{tool_call_id}:{path_key}");
        let mut guard = self
            .backup_locks
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            guard
                .entry(composite)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Lazily ensures a pre-turn shadow-git snapshot exists before the first shell tool runs in `(chat_id, seq)`.
    #[cfg(test)]
    pub async fn ensure_turn_snapshot(
        &self,
        chat_id: &str,
        seq: i64,
        project_id: Option<&str>,
        project_path: Option<&Path>,
    ) {
        {
            let guard = self
                .captured_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.contains(&(chat_id.to_string(), seq)) {
                return;
            }
        }
        self.begin_turn_snapshot(chat_id, seq, project_id, project_path)
            .await;
    }

    /// Captures the pre-turn shadow-git tree for a project-bound turn.
    #[cfg(test)]
    pub async fn begin_turn_snapshot(
        &self,
        chat_id: &str,
        seq: i64,
        project_id: Option<&str>,
        project_path: Option<&Path>,
    ) {
        let (Some(pid), Some(proj_path)) = (
            project_id.map(str::trim).filter(|s| !s.is_empty()),
            project_path,
        ) else {
            return;
        };

        if !git_shadow::is_safe_project_root(proj_path) {
            tracing::warn!(
                chat_id = %chat_id,
                seq = seq,
                path = %proj_path.display(),
                "Skipping shadow snapshot for unsafe root directory"
            );
            return;
        }

        let lock = self.lock_for_project(pid);
        let _guard = lock.lock().await;

        {
            let guard = self
                .captured_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if guard.contains(&(chat_id.to_string(), seq)) {
                return;
            }
        }

        let shadow_dir = self.shadow_repo_dir(pid);
        let proj_owned = proj_path.to_path_buf();
        let captured = tokio::task::spawn_blocking(move || {
            git_shadow::capture_tree(&shadow_dir, &proj_owned)
        })
        .await;

        let before_tree = match captured {
            Ok(Ok(hash)) => Some(hash),
            Ok(Err(err)) => {
                tracing::warn!(
                    chat_id = %chat_id,
                    seq = seq,
                    project_id = %pid,
                    error = %err,
                    "Failed capturing pre-turn shadow snapshot"
                );
                None
            }
            Err(err) => {
                tracing::warn!(
                    chat_id = %chat_id,
                    seq = seq,
                    error = %err,
                    "Shadow snapshot task panicked"
                );
                None
            }
        };

        let now = Utc::now().to_rfc3339();
        let proj_str = proj_path.to_string_lossy().into_owned();
        if let Err(err) = sqlx::query(
            "INSERT INTO turn_snapshots
                (chat_id, seq, project_id, project_path, before_tree, after_tree, touched_paths_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, NULL, '[]', ?, ?)
             ON CONFLICT(chat_id, seq) DO UPDATE SET
                project_id = excluded.project_id,
                project_path = excluded.project_path,
                before_tree = COALESCE(turn_snapshots.before_tree, excluded.before_tree),
                updated_at = excluded.updated_at",
        )
        .bind(chat_id)
        .bind(seq)
        .bind(pid)
        .bind(&proj_str)
        .bind(&before_tree)
        .bind(&now)
        .bind(&now)
        .execute(&self.db)
        .await
        {
            tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Failed saving pre-turn snapshot");
        } else if before_tree.is_some() {
            let mut guard = self
                .captured_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.insert((chat_id.to_string(), seq));
        }
    }

    /// Captures the post-turn shadow-git tree and computes per-chat touched paths.
    /// May reuse a fresh post-tool tree hash captured immediately after a synchronous shell tool.
    pub async fn finalize_or_refresh_turn_snapshot(&self, chat_id: &str, seq: i64) {
        self.finalize_or_refresh_turn_snapshot_inner(chat_id, seq, false)
            .await;
    }

    /// Forces a fresh disk capture of the shadow-git tree (bypassing tree cache),
    /// used when a background terminal exits/is killed or during rewind.
    pub async fn refresh_turn_snapshot_fresh(&self, chat_id: &str, seq: i64) {
        self.finalize_or_refresh_turn_snapshot_inner(chat_id, seq, true)
            .await;
    }

    async fn finalize_or_refresh_turn_snapshot_inner(
        &self,
        chat_id: &str,
        seq: i64,
        force_rescan: bool,
    ) {
        let row = match sqlx::query_as::<_, TurnSnapshotRow>(
            "SELECT project_id, project_path, before_tree, after_tree, touched_paths_json, created_at
             FROM turn_snapshots
             WHERE chat_id = ? AND seq = ?",
        )
        .bind(chat_id)
        .bind(seq)
        .fetch_optional(&self.db)
        .await
        {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Failed loading turn snapshot");
                return;
            }
        };

        let (Some(pid), Some(proj_str), Some(before_tree)) = (
            row.project_id.as_deref(),
            row.project_path.as_deref(),
            row.before_tree.as_deref(),
        ) else {
            return;
        };

        let proj_path = PathBuf::from(proj_str);
        if !proj_path.is_dir() {
            return;
        }

        let lock = self.lock_for_project(pid);
        let _guard = lock.lock().await;

        let shadow_dir = self.shadow_repo_dir(pid);
        let shadow_clone = shadow_dir.clone();
        let proj_clone = proj_path.clone();
        let baseline_tree = row
            .after_tree
            .clone()
            .unwrap_or_else(|| before_tree.to_string());

        let cached_tree = if force_rescan {
            None
        } else {
            self.fresh_cached_tree(pid, TURN_FINALIZE_CACHE_WINDOW, true)
        };
        let (current_tree, delta_paths) = if let Some(cached) = cached_tree {
            if cached == baseline_tree {
                return;
            }
            let cached_for_diff = cached.clone();
            let diff_res = tokio::task::spawn_blocking(move || {
                git_shadow::diff_tree_paths(&shadow_clone, &baseline_tree, &cached_for_diff)
            })
            .await;
            match diff_res {
                Ok(Ok(delta)) => (cached, delta),
                Ok(Err(err)) => {
                    tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Failed diffing cached post-turn shadow snapshot");
                    return;
                }
                Err(err) => {
                    tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Cached post-turn diff task panicked");
                    return;
                }
            }
        } else {
            let cur_gen = self.current_project_gen(pid);
            let git_res =
                tokio::task::spawn_blocking(move || -> Result<(String, Vec<String>), String> {
                    let current_tree = git_shadow::capture_tree(&shadow_clone, &proj_clone)?;
                    let delta =
                        git_shadow::diff_tree_paths(&shadow_clone, &baseline_tree, &current_tree)?;
                    Ok((current_tree, delta))
                })
                .await;

            match git_res {
                Ok(Ok((tree, delta))) => {
                    self.store_cached_tree(pid, tree.clone(), cur_gen, false);
                    (tree, delta)
                }
                Ok(Err(err)) => {
                    tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Failed capturing post-turn shadow snapshot");
                    return;
                }
                Err(err) => {
                    tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Post-turn snapshot task panicked");
                    return;
                }
            }
        };

        let existing_touched: Vec<String> =
            serde_json::from_str(&row.touched_paths_json).unwrap_or_default();
        let mut merged: HashSet<String> = existing_touched.into_iter().collect();

        if !delta_paths.is_empty() {
            let other_chat_paths = self
                .load_concurrent_other_chat_paths(pid, &proj_path, chat_id, &row.created_at)
                .await;
            let own_tool_rel_paths = self
                .load_own_tool_rel_paths(chat_id, seq, &proj_path)
                .await;

            for rel in delta_paths {
                let is_claimed_by_other =
                    other_chat_paths.contains(&rel) && !own_tool_rel_paths.contains(&rel);
                if !is_claimed_by_other {
                    merged.insert(rel);
                }
            }
        }

        let mut sorted: Vec<String> = merged.into_iter().collect();
        sorted.sort();
        let touched_json = serde_json::to_string(&sorted).unwrap_or_else(|_| "[]".to_string());
        let now = Utc::now().to_rfc3339();

        if let Err(err) = sqlx::query(
            "UPDATE turn_snapshots
             SET after_tree = ?, touched_paths_json = ?, updated_at = ?
             WHERE chat_id = ? AND seq = ?",
        )
        .bind(&current_tree)
        .bind(&touched_json)
        .bind(&now)
        .bind(chat_id)
        .bind(seq)
        .execute(&self.db)
        .await
        {
            tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Failed updating post-turn snapshot");
        }
    }

    /// Captures both pre-turn and pre-tool shadow-git snapshots under a single project lock and
    /// at most one `git_shadow::capture_tree` invocation (reusing a fresh batch-coalesced tree when clean).
    pub async fn begin_shell_tool_snapshot(
        &self,
        chat_id: &str,
        seq: i64,
        tool_call_id: &str,
        project_id: Option<&str>,
        project_path: Option<&Path>,
    ) {
        let (Some(pid), Some(proj_path)) = (
            project_id.map(str::trim).filter(|s| !s.is_empty()),
            project_path,
        ) else {
            return;
        };

        if !git_shadow::is_safe_project_root(proj_path) {
            tracing::warn!(
                chat_id = %chat_id,
                seq = seq,
                tool_call_id = %tool_call_id,
                path = %proj_path.display(),
                "Skipping shell shadow snapshot for unsafe root directory"
            );
            return;
        }

        let tid = tool_call_id.trim();
        let lock = self.lock_for_project(pid);
        let _guard = lock.lock().await;

        let need_turn = {
            let guard = self
                .captured_turns
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            !guard.contains(&(chat_id.to_string(), seq))
        };

        let need_tool = if tid.is_empty() {
            false
        } else {
            sqlx::query_scalar::<_, i64>(
                "SELECT 1 FROM tool_snapshots WHERE chat_id = ? AND tool_call_id = ?",
            )
            .bind(chat_id)
            .bind(tid)
            .fetch_optional(&self.db)
            .await
            .ok()
            .flatten()
            .is_none()
        };

        if !need_turn && !need_tool {
            return;
        }

        let before_tree = if let Some(cached) =
            self.fresh_cached_tree(pid, BATCH_SNAPSHOT_COALESCE_WINDOW, false)
        {
            cached
        } else {
            let cur_gen = self.current_project_gen(pid);
            let shadow_dir = self.shadow_repo_dir(pid);
            let proj_owned = proj_path.to_path_buf();
            let captured = tokio::task::spawn_blocking(move || {
                git_shadow::capture_tree(&shadow_dir, &proj_owned)
            })
            .await;

            match captured {
                Ok(Ok(hash)) => {
                    self.store_cached_tree(pid, hash.clone(), cur_gen, false);
                    hash
                }
                Ok(Err(err)) => {
                    tracing::warn!(
                        chat_id = %chat_id,
                        seq = seq,
                        tool_call_id = %tid,
                        project_id = %pid,
                        error = %err,
                        "Failed capturing pre-shell shadow snapshot"
                    );
                    return;
                }
                Err(err) => {
                    tracing::warn!(
                        chat_id = %chat_id,
                        seq = seq,
                        tool_call_id = %tid,
                        error = %err,
                        "Pre-shell shadow snapshot task panicked"
                    );
                    return;
                }
            }
        };

        let now = Utc::now().to_rfc3339();
        let proj_str = proj_path.to_string_lossy().into_owned();

        if need_turn {
            if let Err(err) = sqlx::query(
                "INSERT INTO turn_snapshots
                    (chat_id, seq, project_id, project_path, before_tree, after_tree, touched_paths_json, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, NULL, '[]', ?, ?)
                 ON CONFLICT(chat_id, seq) DO UPDATE SET
                    project_id = excluded.project_id,
                    project_path = excluded.project_path,
                    before_tree = COALESCE(turn_snapshots.before_tree, excluded.before_tree),
                    updated_at = excluded.updated_at",
            )
            .bind(chat_id)
            .bind(seq)
            .bind(pid)
            .bind(&proj_str)
            .bind(&before_tree)
            .bind(&now)
            .bind(&now)
            .execute(&self.db)
            .await
            {
                tracing::warn!(chat_id = %chat_id, seq = seq, error = %err, "Failed saving pre-turn snapshot");
            } else {
                let mut guard = self
                    .captured_turns
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                guard.insert((chat_id.to_string(), seq));
            }
        }

        if need_tool {
            if let Err(err) = sqlx::query(
                "INSERT OR IGNORE INTO tool_snapshots
                    (chat_id, turn_seq, tool_call_id, project_id, project_path, before_tree, after_tree, touched_paths_json, created_at, updated_at)
                 VALUES (?, ?, ?, ?, ?, ?, NULL, '[]', ?, ?)",
            )
            .bind(chat_id)
            .bind(seq)
            .bind(tid)
            .bind(pid)
            .bind(&proj_str)
            .bind(&before_tree)
            .bind(&now)
            .bind(&now)
            .execute(&self.db)
            .await
            {
                tracing::warn!(
                    chat_id = %chat_id,
                    seq = seq,
                    tool_call_id = %tid,
                    error = %err,
                    "Failed saving pre-tool snapshot"
                );
            }
        }
    }

    /// Captures the pre-tool shadow-git tree before a shell/terminal tool executes.
    #[cfg(test)]
    pub async fn begin_tool_snapshot(
        &self,
        chat_id: &str,
        seq: i64,
        tool_call_id: &str,
        project_id: Option<&str>,
        project_path: Option<&Path>,
    ) {
        let tid = tool_call_id.trim();
        if tid.is_empty() {
            return;
        }
        let (Some(pid), Some(proj_path)) = (
            project_id.map(str::trim).filter(|s| !s.is_empty()),
            project_path,
        ) else {
            return;
        };

        if !git_shadow::is_safe_project_root(proj_path) {
            tracing::warn!(
                chat_id = %chat_id,
                seq = seq,
                tool_call_id = %tid,
                path = %proj_path.display(),
                "Skipping tool shadow snapshot for unsafe root directory"
            );
            return;
        }

        let lock = self.lock_for_project(pid);
        let _guard = lock.lock().await;

        let already: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM tool_snapshots WHERE chat_id = ? AND tool_call_id = ?",
        )
        .bind(chat_id)
        .bind(tid)
        .fetch_optional(&self.db)
        .await
        .ok()
        .flatten();
        if already.is_some() {
            return;
        }

        let shadow_dir = self.shadow_repo_dir(pid);
        let proj_owned = proj_path.to_path_buf();
        let captured = tokio::task::spawn_blocking(move || {
            git_shadow::capture_tree(&shadow_dir, &proj_owned)
        })
        .await;

        let before_tree = match captured {
            Ok(Ok(hash)) => hash,
            Ok(Err(err)) => {
                tracing::warn!(
                    chat_id = %chat_id,
                    seq = seq,
                    tool_call_id = %tid,
                    project_id = %pid,
                    error = %err,
                    "Failed capturing pre-tool shadow snapshot"
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    chat_id = %chat_id,
                    seq = seq,
                    tool_call_id = %tid,
                    error = %err,
                    "Pre-tool shadow snapshot task panicked"
                );
                return;
            }
        };

        let now = Utc::now().to_rfc3339();
        let proj_str = proj_path.to_string_lossy().into_owned();
        if let Err(err) = sqlx::query(
            "INSERT OR IGNORE INTO tool_snapshots
                (chat_id, turn_seq, tool_call_id, project_id, project_path, before_tree, after_tree, touched_paths_json, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, NULL, '[]', ?, ?)",
        )
        .bind(chat_id)
        .bind(seq)
        .bind(tid)
        .bind(pid)
        .bind(&proj_str)
        .bind(&before_tree)
        .bind(&now)
        .bind(&now)
        .execute(&self.db)
        .await
        {
            tracing::warn!(
                chat_id = %chat_id,
                seq = seq,
                tool_call_id = %tid,
                error = %err,
                "Failed saving pre-tool snapshot"
            );
        }
    }

    /// Captures the post-tool shadow-git tree and updates `touched_paths_json` for `(chat_id, tool_call_id)`.
    pub async fn finalize_tool_snapshot(&self, chat_id: &str, tool_call_id: &str) {
        let tid = tool_call_id.trim();
        if tid.is_empty() {
            return;
        }

        let row = match sqlx::query_as::<_, ToolSnapshotRow>(
            "SELECT turn_seq, project_id, project_path, before_tree, after_tree, touched_paths_json, created_at
             FROM tool_snapshots
             WHERE chat_id = ? AND tool_call_id = ?",
        )
        .bind(chat_id)
        .bind(tid)
        .fetch_optional(&self.db)
        .await
        {
            Ok(Some(row)) => row,
            Ok(None) => return,
            Err(err) => {
                tracing::warn!(chat_id = %chat_id, tool_call_id = %tid, error = %err, "Failed loading tool snapshot");
                return;
            }
        };

        let proj_path = PathBuf::from(&row.project_path);
        if !proj_path.is_dir() {
            return;
        }

        let lock = self.lock_for_project(&row.project_id);
        let _guard = lock.lock().await;
        let next_gen = self.bump_project_gen(&row.project_id);

        let shadow_dir = self.shadow_repo_dir(&row.project_id);
        let shadow_clone = shadow_dir.clone();
        let proj_clone = proj_path.clone();
        let baseline_tree = row
            .after_tree
            .clone()
            .unwrap_or_else(|| row.before_tree.clone());

        let git_res = tokio::task::spawn_blocking(move || -> Result<(String, Vec<String>), String> {
            let current_tree = git_shadow::capture_tree(&shadow_clone, &proj_clone)?;
            let delta = git_shadow::diff_tree_paths(&shadow_clone, &baseline_tree, &current_tree)?;
            Ok((current_tree, delta))
        })
        .await;

        let (current_tree, delta_paths) = match git_res {
            Ok(Ok(pair)) => {
                self.store_cached_tree(&row.project_id, pair.0.clone(), next_gen, true);
                pair
            }
            Ok(Err(err)) => {
                tracing::warn!(chat_id = %chat_id, tool_call_id = %tid, error = %err, "Failed capturing post-tool shadow snapshot");
                return;
            }
            Err(err) => {
                tracing::warn!(chat_id = %chat_id, tool_call_id = %tid, error = %err, "Post-tool snapshot task panicked");
                return;
            }
        };

        let existing_touched: Vec<String> =
            serde_json::from_str(&row.touched_paths_json).unwrap_or_default();
        let mut merged: HashSet<String> = existing_touched.into_iter().collect();

        if !delta_paths.is_empty() {
            let other_chat_paths = self
                .load_concurrent_other_chat_paths(&row.project_id, &proj_path, chat_id, &row.created_at)
                .await;
            let own_tool_rel_paths = self
                .load_own_tool_rel_paths(chat_id, row.turn_seq, &proj_path)
                .await;

            for rel in delta_paths {
                let is_claimed_by_other =
                    other_chat_paths.contains(&rel) && !own_tool_rel_paths.contains(&rel);
                if !is_claimed_by_other {
                    merged.insert(rel);
                }
            }
        }

        let mut sorted: Vec<String> = merged.into_iter().collect();
        sorted.sort();
        let touched_json = serde_json::to_string(&sorted).unwrap_or_else(|_| "[]".to_string());
        let now = Utc::now().to_rfc3339();

        if let Err(err) = sqlx::query(
            "UPDATE tool_snapshots
             SET after_tree = ?, touched_paths_json = ?, updated_at = ?
             WHERE chat_id = ? AND tool_call_id = ?",
        )
        .bind(&current_tree)
        .bind(&touched_json)
        .bind(&now)
        .bind(chat_id)
        .bind(tid)
        .execute(&self.db)
        .await
        {
            tracing::warn!(chat_id = %chat_id, tool_call_id = %tid, error = %err, "Failed updating post-tool snapshot");
        }
    }

    /// Saves a pre-modification backup for `Write_File` / `Edit_File` once per `(chat_id, seq, file)`.
    /// Build/cache directories, binary build artifacts, and files above `MAX_BACKUP_FILE_BYTES` are skipped.
    pub async fn backup_file_before_modify(
        &self,
        chat_id: &str,
        seq: i64,
        resolved_path: &Path,
    ) -> Result<(), String> {
        let _ = self
            .backup_file_before_modify_bytes(chat_id, seq, resolved_path)
            .await?;
        Ok(())
    }

    async fn capture_and_insert_turn_backup(
        &self,
        chat_id: &str,
        seq: i64,
        path_key: &str,
        clean_path: &Path,
    ) -> Result<Option<(bool, Option<String>, u64)>, String> {
        let lock = self.lock_for_backup_key(chat_id, seq, path_key);
        let _guard = lock.lock().await;

        let already: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM turn_file_backups WHERE chat_id = ? AND seq = ? AND path_key = ?",
        )
        .bind(chat_id)
        .bind(seq)
        .bind(path_key)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| format!("Failed checking file backup state: {e}"))?;

        if already.is_some() {
            return Ok(None);
        }

        let backups_root = self.backups_root();
        let (existed, backup_file, bytes) =
            match file_backups::capture_backup_file(&backups_root, chat_id, clean_path).await? {
                file_backups::BackupCapture::Captured {
                    existed,
                    backup_file,
                    bytes,
                } => (existed, backup_file, bytes),
                file_backups::BackupCapture::Skipped => return Ok(None),
            };

        let id = Uuid::new_v4().to_string();
        let file_str = clean_path.to_string_lossy().into_owned();
        let now = Utc::now().to_rfc3339();

        let res = sqlx::query(
            "INSERT OR IGNORE INTO turn_file_backups
                (id, chat_id, seq, path_key, file_path, existed, backup_file, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(chat_id)
        .bind(seq)
        .bind(path_key)
        .bind(&file_str)
        .bind(if existed { 1_i64 } else { 0_i64 })
        .bind(&backup_file)
        .bind(&now)
        .execute(&self.db)
        .await
        .map_err(|e| format!("Failed saving file backup record: {e}"))?;

        if res.rows_affected() == 0 {
            if let Some(fname) = backup_file {
                file_backups::delete_backup_files(&backups_root, chat_id, &[fname]).await;
            }
            return Ok(None);
        }

        Ok(Some((existed, backup_file, bytes)))
    }

    async fn backup_file_before_modify_bytes(
        &self,
        chat_id: &str,
        seq: i64,
        resolved_path: &Path,
    ) -> Result<Option<u64>, String> {
        let (path_key, clean_path) = file_backups::normalize_backup_target(resolved_path);
        if file_backups::should_skip_backup_path(&clean_path) {
            return Ok(None);
        }

        Ok(self
            .capture_and_insert_turn_backup(chat_id, seq, &path_key, &clean_path)
            .await?
            .map(|(_, _, bytes)| bytes))
    }

    /// Backs up a list of files for a recursive directory operation (`Delete_File` / `Move_File`),
    /// skipping build/cache paths and stopping cleanly if per-operation count or byte budgets are reached.
    pub async fn backup_dir_files_before_modify(
        &self,
        chat_id: &str,
        seq: i64,
        files: &[PathBuf],
    ) -> Result<(), String> {
        let mut backed_count = 0usize;
        let mut backed_bytes = 0u64;

        for file in files {
            if backed_count >= file_backups::MAX_DIR_BACKUP_FILES
                || backed_bytes >= file_backups::MAX_DIR_BACKUP_TOTAL_BYTES
            {
                tracing::warn!(
                    chat_id = %chat_id,
                    seq = seq,
                    backed_count = backed_count,
                    backed_bytes = backed_bytes,
                    total_files = files.len(),
                    "Directory rewind backup budget reached; skipping remaining files"
                );
                break;
            }

            if let Some(bytes) = self
                .backup_file_before_modify_bytes(chat_id, seq, file)
                .await?
            {
                backed_count += 1;
                backed_bytes = backed_bytes.saturating_add(bytes);
            }
        }

        Ok(())
    }

    /// Saves both the turn-level backup (for turn-level rewind) and a per-tool backup
    /// (for tool-level rewind) of `resolved_path` right before `tool_call_id` modifies it.
    pub async fn backup_file_before_tool_modify(
        &self,
        chat_id: &str,
        seq: i64,
        tool_call_id: &str,
        resolved_path: &Path,
    ) -> Result<(), String> {
        let _ = self
            .backup_file_before_tool_modify_bytes(chat_id, seq, tool_call_id, resolved_path)
            .await?;
        Ok(())
    }

    async fn backup_file_before_tool_modify_bytes(
        &self,
        chat_id: &str,
        seq: i64,
        tool_call_id: &str,
        resolved_path: &Path,
    ) -> Result<Option<u64>, String> {
        let (path_key, clean_path) = file_backups::normalize_backup_target(resolved_path);
        if file_backups::should_skip_backup_path(&clean_path) {
            return Ok(None);
        }

        let fresh_turn_backup = self
            .capture_and_insert_turn_backup(chat_id, seq, &path_key, &clean_path)
            .await?;

        let tid = tool_call_id.trim();
        if tid.is_empty() {
            return Ok(fresh_turn_backup.map(|(_, _, bytes)| bytes));
        }

        let lock = self.lock_for_tool_backup_key(chat_id, tid, &path_key);
        let _guard = lock.lock().await;

        let already: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM tool_file_backups WHERE chat_id = ? AND tool_call_id = ? AND path_key = ?",
        )
        .bind(chat_id)
        .bind(tid)
        .bind(&path_key)
        .fetch_optional(&self.db)
        .await
        .map_err(|e| format!("Failed checking tool file backup state: {e}"))?;

        if already.is_some() {
            return Ok(None);
        }

        let backups_root = self.backups_root();
        let (existed, backup_file, bytes, owns_fresh_blob) =
            if let Some((existed, backup_file, bytes)) = fresh_turn_backup {
                // First modification of this path in this turn: reuse the exact `.bin` blob
                // already copied for `turn_file_backups` (half the disk I/O; cleanup refcounts).
                (existed, backup_file, bytes, false)
            } else {
                match file_backups::capture_backup_file(&backups_root, chat_id, &clean_path).await?
                {
                    file_backups::BackupCapture::Captured {
                        existed,
                        backup_file,
                        bytes,
                    } => (existed, backup_file, bytes, true),
                    file_backups::BackupCapture::Skipped => return Ok(None),
                }
            };

        let id = Uuid::new_v4().to_string();
        let file_str = clean_path.to_string_lossy().into_owned();
        let now = Utc::now().to_rfc3339();

        let res = sqlx::query(
            "INSERT OR IGNORE INTO tool_file_backups
                (id, chat_id, turn_seq, tool_call_id, path_key, file_path, existed, backup_file, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(chat_id)
        .bind(seq)
        .bind(tid)
        .bind(&path_key)
        .bind(&file_str)
        .bind(if existed { 1_i64 } else { 0_i64 })
        .bind(&backup_file)
        .bind(&now)
        .execute(&self.db)
        .await
        .map_err(|e| format!("Failed saving tool file backup record: {e}"))?;

        if res.rows_affected() == 0 {
            if owns_fresh_blob {
                if let Some(fname) = backup_file {
                    file_backups::delete_backup_files(&backups_root, chat_id, &[fname]).await;
                }
            }
            return Ok(None);
        }

        Ok(Some(bytes))
    }

    /// Backs up a list of files for a recursive directory operation before `tool_call_id` modifies them,
    /// recording both turn-level and tool-level backups under the per-operation budget.
    pub async fn backup_dir_files_before_tool_modify(
        &self,
        chat_id: &str,
        seq: i64,
        tool_call_id: &str,
        files: &[PathBuf],
    ) -> Result<(), String> {
        let mut backed_count = 0usize;
        let mut backed_bytes = 0u64;

        for file in files {
            if backed_count >= file_backups::MAX_DIR_BACKUP_FILES
                || backed_bytes >= file_backups::MAX_DIR_BACKUP_TOTAL_BYTES
            {
                tracing::warn!(
                    chat_id = %chat_id,
                    seq = seq,
                    tool_call_id = %tool_call_id,
                    backed_count = backed_count,
                    backed_bytes = backed_bytes,
                    total_files = files.len(),
                    "Directory tool rewind backup budget reached; skipping remaining files"
                );
                break;
            }

            if let Some(bytes) = self
                .backup_file_before_tool_modify_bytes(chat_id, seq, tool_call_id, file)
                .await?
            {
                backed_count += 1;
                backed_bytes = backed_bytes.saturating_add(bytes);
            }
        }

        Ok(())
    }

    /// Restores files touched by `chat_id` on `seq >= target_seq` unconditionally to their pre-turn state.
    #[cfg(test)]
    pub async fn restore_for_rewind(&self, chat_id: &str, target_seq: i64) -> Result<(), AppError> {
        self.restore_multi_chat_rewind(&[(chat_id.to_string(), target_seq)])
            .await
    }

    /// Restores files touched across one or more `(chat_id, min_seq)` targets (root chat + rewound/deleted subagents)
    /// ordered globally by creation timestamp so every file returns to its earliest pre-turn state.
    pub async fn restore_multi_chat_rewind(
        &self,
        targets: &[(String, i64)],
    ) -> Result<(), AppError> {
        if targets.is_empty() {
            return Ok(());
        }

        let mut snapshots = Vec::new();
        for (cid, min_seq) in targets {
            let mut rows = sqlx::query_as::<_, TurnSnapshotRow>(
                "SELECT project_id, project_path, before_tree, after_tree, touched_paths_json, created_at
                 FROM turn_snapshots
                 WHERE chat_id = ? AND seq >= ?
                 ORDER BY seq ASC",
            )
            .bind(cid)
            .bind(*min_seq)
            .fetch_all(&self.db)
            .await?;
            snapshots.append(&mut rows);
        }
        snapshots.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        let mut backups_with_ts: Vec<(String, MultiTurnBackupRow)> = Vec::new();
        for (cid, min_seq) in targets {
            let rows = sqlx::query_as::<_, TimedBackupRow>(
                "SELECT chat_id, path_key, file_path, existed, backup_file, created_at
                 FROM turn_file_backups
                 WHERE chat_id = ? AND seq >= ?
                 ORDER BY seq ASC",
            )
            .bind(cid)
            .bind(*min_seq)
            .fetch_all(&self.db)
            .await?;
            for r in rows {
                backups_with_ts.push((
                    r.created_at,
                    MultiTurnBackupRow {
                        chat_id: r.chat_id,
                        path_key: r.path_key,
                        file_path: r.file_path,
                        existed: r.existed,
                        backup_file: r.backup_file,
                    },
                ));
            }
        }
        backups_with_ts.sort_by(|a, b| a.0.cmp(&b.0));

        let fallback_chat = targets.first().map(|(cid, _)| cid.as_str());
        self.apply_snapshot_and_backup_restore(snapshots, backups_with_ts, fallback_chat)
            .await
    }

    /// Restores files for a tool-level rewind of `chat_id`:
    /// - Reverts `tool_snapshots` and `tool_file_backups` matching `removed_tool_ids` on `chat_id`
    /// - Reverts `turn_snapshots` and `turn_file_backups` on `chat_id` for `seq > after_seq`
    /// - Reverts `turn_snapshots` and `turn_file_backups` for all `(cid, min_seq)` in `other_chat_targets`
    ///
    /// All records are ordered globally by `created_at ASC` so every file returns to its earliest pre-modification state.
    pub async fn restore_for_tool_rewind(
        &self,
        chat_id: &str,
        after_seq: i64,
        removed_tool_ids: &[String],
        other_chat_targets: &[(String, i64)],
    ) -> Result<(), AppError> {
        let mut snapshots = Vec::new();
        let mut backups_with_ts: Vec<(String, MultiTurnBackupRow)> = Vec::new();

        // 1. Removed tool calls in the target chat
        if !removed_tool_ids.is_empty() {
            let placeholders = vec!["?"; removed_tool_ids.len()].join(", ");

            let snap_sql = format!(
                "SELECT project_id, project_path, before_tree, after_tree, touched_paths_json, created_at
                 FROM tool_snapshots
                 WHERE chat_id = ? AND tool_call_id IN ({placeholders})
                 ORDER BY created_at ASC"
            );
            let mut snap_q = sqlx::query_as::<_, TurnSnapshotRow>(&snap_sql).bind(chat_id);
            for tid in removed_tool_ids {
                snap_q = snap_q.bind(tid);
            }
            let mut tool_snaps = snap_q.fetch_all(&self.db).await?;
            snapshots.append(&mut tool_snaps);

            let bak_sql = format!(
                "SELECT chat_id, path_key, file_path, existed, backup_file, created_at
                 FROM tool_file_backups
                 WHERE chat_id = ? AND tool_call_id IN ({placeholders})
                 ORDER BY created_at ASC"
            );
            let mut bak_q = sqlx::query_as::<_, TimedBackupRow>(&bak_sql).bind(chat_id);
            for tid in removed_tool_ids {
                bak_q = bak_q.bind(tid);
            }
            for r in bak_q.fetch_all(&self.db).await? {
                backups_with_ts.push((
                    r.created_at,
                    MultiTurnBackupRow {
                        chat_id: r.chat_id,
                        path_key: r.path_key,
                        file_path: r.file_path,
                        existed: r.existed,
                        backup_file: r.backup_file,
                    },
                ));
            }
        }

        // 2. Subsequent turns in the target chat (seq > after_seq)
        let mut later_snaps = sqlx::query_as::<_, TurnSnapshotRow>(
            "SELECT project_id, project_path, before_tree, after_tree, touched_paths_json, created_at
             FROM turn_snapshots
             WHERE chat_id = ? AND seq > ?
             ORDER BY seq ASC",
        )
        .bind(chat_id)
        .bind(after_seq)
        .fetch_all(&self.db)
        .await?;
        snapshots.append(&mut later_snaps);

        let later_backups = sqlx::query_as::<_, TimedBackupRow>(
            "SELECT chat_id, path_key, file_path, existed, backup_file, created_at
             FROM turn_file_backups
             WHERE chat_id = ? AND seq > ?
             ORDER BY seq ASC",
        )
        .bind(chat_id)
        .bind(after_seq)
        .fetch_all(&self.db)
        .await?;
        for r in later_backups {
            backups_with_ts.push((
                r.created_at,
                MultiTurnBackupRow {
                    chat_id: r.chat_id,
                    path_key: r.path_key,
                    file_path: r.file_path,
                    existed: r.existed,
                    backup_file: r.backup_file,
                },
            ));
        }

        // 3. Other chats / subagents affected by the rewind
        for (cid, min_seq) in other_chat_targets {
            let mut rows = sqlx::query_as::<_, TurnSnapshotRow>(
                "SELECT project_id, project_path, before_tree, after_tree, touched_paths_json, created_at
                 FROM turn_snapshots
                 WHERE chat_id = ? AND seq >= ?
                 ORDER BY seq ASC",
            )
            .bind(cid)
            .bind(*min_seq)
            .fetch_all(&self.db)
            .await?;
            snapshots.append(&mut rows);

            let bak_rows = sqlx::query_as::<_, TimedBackupRow>(
                "SELECT chat_id, path_key, file_path, existed, backup_file, created_at
                 FROM turn_file_backups
                 WHERE chat_id = ? AND seq >= ?
                 ORDER BY seq ASC",
            )
            .bind(cid)
            .bind(*min_seq)
            .fetch_all(&self.db)
            .await?;
            for r in bak_rows {
                backups_with_ts.push((
                    r.created_at,
                    MultiTurnBackupRow {
                        chat_id: r.chat_id,
                        path_key: r.path_key,
                        file_path: r.file_path,
                        existed: r.existed,
                        backup_file: r.backup_file,
                    },
                ));
            }
        }

        snapshots.sort_by(|a, b| a.created_at.cmp(&b.created_at));
        backups_with_ts.sort_by(|a, b| a.0.cmp(&b.0));

        self.apply_snapshot_and_backup_restore(snapshots, backups_with_ts, Some(chat_id))
            .await
    }

    async fn apply_snapshot_and_backup_restore(
        &self,
        snapshots: Vec<TurnSnapshotRow>,
        backups_with_ts: Vec<(String, MultiTurnBackupRow)>,
        fallback_stop_root_chat_id: Option<&str>,
    ) -> Result<(), AppError> {
        let mut restored_keys: HashSet<String> = HashSet::new();
        let mut stop_root: Option<PathBuf> = None;

        // Group project snapshots by project_id so each project restores from its earliest before_tree.
        let mut by_project: Vec<(String, PathBuf, String, Vec<String>)> = Vec::new();
        let mut proj_index: HashMap<String, usize> = HashMap::new();

        for snap in snapshots {
            let (Some(pid), Some(proj_str), Some(before_tree)) =
                (snap.project_id, snap.project_path, snap.before_tree)
            else {
                continue;
            };
            let proj_path = PathBuf::from(&proj_str);
            if stop_root.is_none() {
                stop_root = Some(proj_path.clone());
            }
            let touched: Vec<String> =
                serde_json::from_str(&snap.touched_paths_json).unwrap_or_default();

            if let Some(&idx) = proj_index.get(&pid) {
                by_project[idx].3.extend(touched);
            } else {
                proj_index.insert(pid.clone(), by_project.len());
                by_project.push((pid, proj_path, before_tree, touched));
            }
        }

        for (pid, proj_path, target_before_tree, touched) in by_project {
            if touched.is_empty() {
                continue;
            }
            let lock = self.lock_for_project(&pid);
            let _guard = lock.lock().await;
            let shadow_dir = self.shadow_repo_dir(&pid);

            let keys = tokio::task::spawn_blocking(move || {
                git_shadow::restore_paths_from_tree(
                    &shadow_dir,
                    &proj_path,
                    &target_before_tree,
                    &touched,
                )
            })
            .await
            .map_err(|e| AppError::Internal(format!("Snapshot restore task failed: {e}")))?
            .map_err(AppError::Internal)?;

            restored_keys.extend(keys);
        }

        if stop_root.is_none() && !backups_with_ts.is_empty() {
            if let Some(first_cid) = fallback_stop_root_chat_id {
                if let Ok(Some(proj_str)) = sqlx::query_scalar::<_, String>(
                    "SELECT p.path FROM chats c JOIN projects p ON p.id = c.project_id WHERE c.id = ?",
                )
                .bind(first_cid)
                .fetch_optional(&self.db)
                .await
                {
                    let raw_proj = PathBuf::from(proj_str);
                    if let Ok((_, clean_proj)) = tokio::task::spawn_blocking(move || {
                        file_backups::normalize_backup_target(&raw_proj)
                    })
                    .await
                    {
                        stop_root = Some(clean_proj);
                    }
                }
            }
        }

        let backups_root = self.backups_root();
        let mut seen_backup_keys = HashSet::new();
        for (_, backup) in backups_with_ts {
            if !seen_backup_keys.insert(backup.path_key.clone()) {
                continue;
            }
            if restored_keys.contains(&backup.path_key) {
                continue;
            }

            let target = PathBuf::from(&backup.file_path);
            let root_ref = stop_root
                .as_deref()
                .filter(|r| target.starts_with(r));

            file_backups::restore_backup_entry(
                &backups_root,
                &backup.chat_id,
                &target,
                backup.existed != 0,
                backup.backup_file.as_deref(),
                root_ref,
            )
            .await
            .map_err(AppError::Internal)?;
        }

        Ok(())
    }

    /// Lists backup filenames tied to `chat_id` for `seq >= target_seq` (both turn-level and tool-level)
    /// so they can be deleted from disk after DB commit.
    pub async fn collect_backup_files_from_seq(
        &self,
        chat_id: &str,
        target_seq: i64,
    ) -> Result<Vec<String>, AppError> {
        let mut files: Vec<String> = sqlx::query_scalar::<_, Option<String>>(
            "SELECT backup_file FROM turn_file_backups WHERE chat_id = ? AND seq >= ? AND backup_file IS NOT NULL",
        )
        .bind(chat_id)
        .bind(target_seq)
        .fetch_all(&self.db)
        .await?
        .into_iter()
        .flatten()
        .collect();

        let tool_files: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT backup_file FROM tool_file_backups WHERE chat_id = ? AND turn_seq >= ? AND backup_file IS NOT NULL",
        )
        .bind(chat_id)
        .bind(target_seq)
        .fetch_all(&self.db)
        .await?;
        files.extend(tool_files.into_iter().flatten());

        Ok(files)
    }

    /// Collects backup filenames grouped by `chat_id` for a tool-level rewind so callers can delete
    /// the corresponding `.bin` files from `backups/<chat_id>/` after DB commit.
    pub async fn collect_tool_rewind_backup_files(
        &self,
        chat_id: &str,
        after_seq: i64,
        removed_tool_ids: &[String],
        other_chat_targets: &[(String, i64)],
    ) -> Result<Vec<(String, Vec<String>)>, AppError> {
        let mut by_chat: HashMap<String, Vec<String>> = HashMap::new();

        // Target chat: removed tool backups
        if !removed_tool_ids.is_empty() {
            let placeholders = vec!["?"; removed_tool_ids.len()].join(", ");
            let sql = format!(
                "SELECT backup_file FROM tool_file_backups
                 WHERE chat_id = ? AND tool_call_id IN ({placeholders}) AND backup_file IS NOT NULL"
            );
            let mut q = sqlx::query_scalar::<_, Option<String>>(&sql).bind(chat_id);
            for tid in removed_tool_ids {
                q = q.bind(tid);
            }
            let entry = by_chat.entry(chat_id.to_string()).or_default();
            entry.extend(q.fetch_all(&self.db).await?.into_iter().flatten());
        }

        // Target chat: turns strictly after after_seq (both turn_file_backups and tool_file_backups)
        let later_files = self
            .collect_backup_files_from_seq(chat_id, after_seq.saturating_add(1))
            .await?;
        if !later_files.is_empty() {
            by_chat
                .entry(chat_id.to_string())
                .or_default()
                .extend(later_files);
        }

        // Other chats / subagents
        for (cid, min_seq) in other_chat_targets {
            let other_files = self.collect_backup_files_from_seq(cid, *min_seq).await?;
            if !other_files.is_empty() {
                by_chat.entry(cid.clone()).or_default().extend(other_files);
            }
        }

        Ok(by_chat
            .into_iter()
            .filter(|(_, files)| !files.is_empty())
            .collect())
    }

    /// Removes backup blob files across multiple chats after a tool-level or swarm rewind DB commit.
    pub async fn cleanup_backup_files_by_chat(&self, entries: &[(String, Vec<String>)]) {
        for (chat_id, files) in entries {
            self.cleanup_backup_files(chat_id, files).await;
        }
    }

    /// Removes specific backup blob files from disk after rewind DB commit,
    /// skipping any blob still referenced by surviving `turn_file_backups` or `tool_file_backups` rows.
    pub async fn cleanup_backup_files(&self, chat_id: &str, files: &[String]) {
        if files.is_empty() {
            return;
        }
        let still_referenced: HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT backup_file FROM turn_file_backups WHERE chat_id = ? AND backup_file IS NOT NULL
             UNION
             SELECT backup_file FROM tool_file_backups WHERE chat_id = ? AND backup_file IS NOT NULL",
        )
        .bind(chat_id)
        .bind(chat_id)
        .fetch_all(&self.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect();

        let mut seen = HashSet::new();
        let safe_to_delete: Vec<String> = files
            .iter()
            .filter(|f| !still_referenced.contains(f.as_str()) && seen.insert((*f).clone()))
            .cloned()
            .collect();

        if !safe_to_delete.is_empty() {
            file_backups::delete_backup_files(&self.backups_root(), chat_id, &safe_to_delete).await;
        }
    }

    /// Removes all stored per-file backup blobs for a deleted chat.
    pub async fn cleanup_chat_artifacts(&self, chat_id: &str) {
        file_backups::delete_chat_backup_dir(&self.backups_root(), chat_id).await;
    }

    /// Removes the shadow-git repository directory when a project is deleted from Harness2000.
    pub async fn cleanup_project_artifacts(&self, project_id: &str) {
        let lock = self.lock_for_project(project_id);
        let _guard = lock.lock().await;
        let shadow_dir = self.shadow_repo_dir(project_id);
        if shadow_dir.exists() {
            let _ = tokio::task::spawn_blocking(move || {
                git_shadow::remove_dir_all_force(&shadow_dir)
            })
            .await;
        }
    }

    /// Spawns a non-blocking background maintenance pass on backend startup to remove
    /// orphaned snapshot artifacts and repack/prune shadow-git repos with excessive loose objects.
    pub fn spawn_startup_gc(&self) {
        let manager = self.clone();
        tokio::spawn(async move {
            manager.gc_all_artifacts().await;
        });
    }

    /// Reclaims orphaned per-chat backup dirs, orphaned project shadow repos, and excess loose git objects.
    pub async fn gc_all_artifacts(&self) {
        self.prune_orphaned_backup_dirs().await;
        self.gc_shadow_repos(SHADOW_GC_LOOSE_THRESHOLD).await;
    }

    async fn prune_orphaned_backup_dirs(&self) {
        let backups_root = self.backups_root();
        let Ok(mut entries) = tokio::fs::read_dir(&backups_root).await else {
            return;
        };

        let active_chats: HashSet<String> = match sqlx::query_scalar::<_, String>("SELECT id FROM chats")
            .fetch_all(&self.db)
            .await
        {
            Ok(ids) => ids.into_iter().collect(),
            Err(err) => {
                tracing::warn!(error = %err, "Skipping backup dir GC: failed loading chat IDs");
                return;
            }
        };

        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let chat_id = entry.file_name().to_string_lossy().into_owned();
            if !active_chats.contains(&chat_id) {
                tracing::info!(chat_id = %chat_id, "Pruning orphaned snapshot backup directory");
                file_backups::delete_chat_backup_dir(&backups_root, &chat_id).await;
            }
        }
    }

    async fn gc_shadow_repos(&self, loose_threshold: usize) {
        let projects_root = self.snapshots_dir.join(PROJECTS_SUBDIR);
        let Ok(mut entries) = tokio::fs::read_dir(&projects_root).await else {
            return;
        };

        let active_projects: HashSet<String> =
            match sqlx::query_scalar::<_, String>("SELECT id FROM projects")
                .fetch_all(&self.db)
                .await
            {
                Ok(ids) => ids.into_iter().collect(),
                Err(err) => {
                    tracing::warn!(error = %err, "Skipping shadow-git GC: failed loading project IDs");
                    return;
                }
            };

        let mut project_ids = Vec::new();
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(ft) = entry.file_type().await else {
                continue;
            };
            if ft.is_dir() {
                project_ids.push(entry.file_name().to_string_lossy().into_owned());
            }
        }

        for pid in project_ids {
            if !active_projects.contains(&pid) {
                tracing::info!(project_id = %pid, "Pruning orphaned shadow-git directory");
                self.cleanup_project_artifacts(&pid).await;
                continue;
            }

            let lock = self.lock_for_project(&pid);
            let _guard = lock.lock().await;

            let shadow_dir = self.shadow_repo_dir(&pid);
            let check_dir = shadow_dir.clone();
            let loose = tokio::task::spawn_blocking(move || {
                git_shadow::count_loose_objects(&check_dir, loose_threshold)
            })
            .await
            .unwrap_or(0);

            if loose < loose_threshold {
                continue;
            }

            let rows: Vec<(Option<String>, Option<String>)> = match sqlx::query_as(
                "SELECT before_tree, after_tree FROM turn_snapshots WHERE project_id = ?",
            )
            .bind(&pid)
            .fetch_all(&self.db)
            .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    tracing::warn!(project_id = %pid, error = %err, "Failed querying live shadow trees for GC");
                    continue;
                }
            };

            let mut live_trees = Vec::new();
            for (before, after) in rows {
                if let Some(h) = before {
                    live_trees.push(h);
                }
                if let Some(h) = after {
                    live_trees.push(h);
                }
            }

            if let Ok(tool_rows) = sqlx::query_as::<_, (String, Option<String>)>(
                "SELECT before_tree, after_tree FROM tool_snapshots WHERE project_id = ?",
            )
            .bind(&pid)
            .fetch_all(&self.db)
            .await
            {
                for (before, after) in tool_rows {
                    live_trees.push(before);
                    if let Some(h) = after {
                        live_trees.push(h);
                    }
                }
            }

            let gc_dir = shadow_dir.clone();
            match tokio::task::spawn_blocking(move || git_shadow::gc_shadow_repo(&gc_dir, &live_trees)).await {
                Ok(Ok(anchored)) => {
                    tracing::info!(
                        project_id = %pid,
                        anchored_trees = anchored,
                        "Completed shadow-git GC"
                    );
                }
                Ok(Err(err)) => {
                    tracing::warn!(project_id = %pid, error = %err, "Shadow-git GC failed");
                }
                Err(err) => {
                    tracing::warn!(project_id = %pid, error = %err, "Shadow-git GC task panicked");
                }
            }
        }
    }

    async fn load_concurrent_other_chat_paths(
        &self,
        project_id: &str,
        project_path: &Path,
        own_chat_id: &str,
        turn_created_at: &str,
    ) -> HashSet<String> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT touched_paths_json
             FROM turn_snapshots
             WHERE project_id = ? AND chat_id != ? AND updated_at >= ?",
        )
        .bind(project_id)
        .bind(own_chat_id)
        .bind(turn_created_at)
        .fetch_all(&self.db)
        .await
        .unwrap_or_default();

        let mut out = HashSet::new();
        for json_str in rows {
            if let Ok(paths) = serde_json::from_str::<Vec<String>>(&json_str) {
                out.extend(paths);
            }
        }

        let backup_rows: Vec<String> = sqlx::query_scalar(
            "SELECT b.file_path
             FROM turn_file_backups b
             JOIN chats c ON c.id = b.chat_id
             WHERE c.project_id = ? AND b.chat_id != ? AND b.created_at >= ?",
        )
        .bind(project_id)
        .bind(own_chat_id)
        .bind(turn_created_at)
        .fetch_all(&self.db)
        .await
        .unwrap_or_default();

        if !backup_rows.is_empty() {
            let owned_proj = project_path.to_path_buf();
            if let Ok((_, canon_proj)) = tokio::task::spawn_blocking(move || {
                file_backups::normalize_backup_target(&owned_proj)
            })
            .await
            {
                for raw in backup_rows {
                    if let Ok(rel) = Path::new(&raw).strip_prefix(&canon_proj) {
                        let normalized = rel
                            .components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/");
                        if !normalized.is_empty() {
                            out.insert(normalized);
                        }
                    }
                }
            }
        }

        out
    }

    async fn load_own_tool_rel_paths(
        &self,
        chat_id: &str,
        seq: i64,
        project_path: &Path,
    ) -> HashSet<String> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT file_path FROM turn_file_backups WHERE chat_id = ? AND seq = ?",
        )
        .bind(chat_id)
        .bind(seq)
        .fetch_all(&self.db)
        .await
        .unwrap_or_default();

        if rows.is_empty() {
            return HashSet::new();
        }

        let owned_proj = project_path.to_path_buf();
        let Ok((_, canon_proj)) =
            tokio::task::spawn_blocking(move || file_backups::normalize_backup_target(&owned_proj))
                .await
        else {
            return HashSet::new();
        };
        let mut out = HashSet::new();
        for raw in rows {
            if let Ok(rel) = Path::new(&raw).strip_prefix(&canon_proj) {
                let normalized = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                if !normalized.is_empty() {
                    out.insert(normalized);
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;
    use crate::models::ReasoningLevel;

    struct TestEnv {
        root: PathBuf,
        pool: SqlitePool,
        snapshots: SnapshotManager,
    }

    impl TestEnv {
        async fn new() -> Self {
            let root = std::env::temp_dir().join(format!("h2k_snap_test_{}", Uuid::new_v4()));
            std::fs::create_dir_all(&root).expect("create test root");
            let db_path = root.join("test.db");
            let pool = db::init_pool(&db_path).await.expect("init pool");
            let snapshots = SnapshotManager::new(pool.clone(), root.join("snapshots"));
            Self {
                root,
                pool,
                snapshots,
            }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = git_shadow::remove_dir_all_force(&self.root);
        }
    }

    #[tokio::test]
    async fn project_rewind_isolates_other_chats_and_restores_manual_edits() {
        let env = TestEnv::new().await;
        let project_dir = env.root.join("proj");
        std::fs::create_dir_all(&project_dir).expect("create project dir");
        std::fs::write(project_dir.join("a.txt"), "v0\n").expect("write a");
        std::fs::write(project_dir.join("keep.txt"), "stay\n").expect("write keep");

        let proj = db::projects::create_or_get_project(
            &env.pool,
            &project_dir.to_string_lossy(),
            None,
        )
        .await
        .expect("create project");

        let chat1 = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .expect("create chat1");
        let chat2 = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .expect("create chat2");

        // Chat 1 turn 1 edits a.txt and creates chat1_new.txt.
        env.snapshots
            .begin_turn_snapshot(&chat1.id, 1, Some(&proj.id), Some(&project_dir))
            .await;
        env.snapshots
            .backup_file_before_modify(&chat1.id, 1, &project_dir.join("a.txt"))
            .await
            .expect("backup a");
        std::fs::write(project_dir.join("a.txt"), "v1_from_chat1\n").expect("modify a");
        std::fs::write(project_dir.join("chat1_new.txt"), "new_c1\n").expect("create c1");
        env.snapshots
            .finalize_or_refresh_turn_snapshot(&chat1.id, 1)
            .await;

        // Chat 2 turn 1 creates b.txt (different chat in same project).
        env.snapshots
            .begin_turn_snapshot(&chat2.id, 1, Some(&proj.id), Some(&project_dir))
            .await;
        std::fs::write(project_dir.join("b.txt"), "from_chat2\n").expect("create b");
        env.snapshots
            .finalize_or_refresh_turn_snapshot(&chat2.id, 1)
            .await;

        // User manually edits a.txt after Chat 1 finished.
        std::fs::write(project_dir.join("a.txt"), "manual_after_chat1\n").expect("manual edit");

        // Rewind Chat 1 to seq 1: a.txt goes back to v0, chat1_new.txt deleted, b.txt & keep.txt untouched!
        env.snapshots
            .restore_for_rewind(&chat1.id, 1)
            .await
            .expect("restore chat1");

        assert_eq!(
            std::fs::read_to_string(project_dir.join("a.txt")).unwrap(),
            "v0\n"
        );
        assert!(!project_dir.join("chat1_new.txt").exists());
        assert_eq!(
            std::fs::read_to_string(project_dir.join("b.txt")).unwrap(),
            "from_chat2\n"
        );
        assert_eq!(
            std::fs::read_to_string(project_dir.join("keep.txt")).unwrap(),
            "stay\n"
        );
    }

    #[tokio::test]
    async fn layer2_restores_ignored_and_outside_files_without_project() {
        let env = TestEnv::new().await;
        let outside_dir = env.root.join("outside");
        std::fs::create_dir_all(&outside_dir).expect("create outside dir");
        let existing = outside_dir.join("notes.txt");
        let created = outside_dir.join("sub").join("fresh.txt");
        std::fs::write(&existing, "before").expect("write existing");

        let chat = db::chats::create_chat(&env.pool, None, "".to_string(), ReasoningLevel::Off, None)
            .await
            .expect("create chat");

        env.snapshots
            .backup_file_before_modify(&chat.id, 1, &existing)
            .await
            .expect("backup existing");
        std::fs::write(&existing, "turn1_edit").expect("edit existing");

        env.snapshots
            .backup_file_before_modify(&chat.id, 3, &existing)
            .await
            .expect("backup turn3 existing");
        std::fs::write(&existing, "turn3_edit").expect("edit existing turn3");

        env.snapshots
            .backup_file_before_modify(&chat.id, 3, &created)
            .await
            .expect("backup created");
        std::fs::create_dir_all(created.parent().unwrap()).unwrap();
        std::fs::write(&created, "brand_new").expect("write created");

        env.snapshots
            .restore_for_rewind(&chat.id, 1)
            .await
            .expect("restore layer2");

        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "before");
        assert!(!created.exists());
    }

    #[tokio::test]
    async fn project_rewind_handles_crlf_cyrillic_and_deletions() {
        let env = TestEnv::new().await;
        let project_dir = env.root.join("proj_cyr");
        let sub_dir = project_dir.join("папка");
        std::fs::create_dir_all(&sub_dir).expect("create cyrillic dir");

        let lf_file = sub_dir.join("файл_lf.txt");
        let crlf_file = sub_dir.join("файл_crlf.txt");
        let del_target = project_dir.join("will_be_deleted.txt");
        std::fs::write(&lf_file, b"line1\nline2\n").unwrap();
        std::fs::write(&crlf_file, b"one\r\ntwo\r\n").unwrap();
        std::fs::write(&del_target, b"original_content").unwrap();

        let proj = db::projects::create_or_get_project(
            &env.pool,
            &project_dir.to_string_lossy(),
            None,
        )
        .await
        .expect("create project");
        let chat = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .expect("create chat");

        env.snapshots
            .begin_turn_snapshot(&chat.id, 1, Some(&proj.id), Some(&project_dir))
            .await;

        std::fs::write(&lf_file, b"changed\r\n").unwrap();
        std::fs::write(&crlf_file, b"changed\n").unwrap();
        std::fs::remove_file(&del_target).unwrap();
        let nested_new = project_dir.join("new_dir").join("привет.txt");
        std::fs::create_dir_all(nested_new.parent().unwrap()).unwrap();
        std::fs::write(&nested_new, b"new").unwrap();

        env.snapshots
            .finalize_or_refresh_turn_snapshot(&chat.id, 1)
            .await;

        env.snapshots
            .restore_for_rewind(&chat.id, 1)
            .await
            .expect("restore");

        assert_eq!(std::fs::read(&lf_file).unwrap(), b"line1\nline2\n");
        assert_eq!(std::fs::read(&crlf_file).unwrap(), b"one\r\ntwo\r\n");
        assert_eq!(std::fs::read(&del_target).unwrap(), b"original_content");
        assert!(!nested_new.exists());
        assert!(!project_dir.join("new_dir").exists());
    }

    #[tokio::test]
    async fn ensure_turn_snapshot_is_idempotent_and_write_only_rewind_cleans_project_subdirs() {
        let env = TestEnv::new().await;
        let project_dir = env.root.join("proj_lazy");
        std::fs::create_dir_all(&project_dir).expect("create project dir");

        let proj = db::projects::create_or_get_project(
            &env.pool,
            &project_dir.to_string_lossy(),
            None,
        )
        .await
        .expect("create project");
        let chat = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .expect("create chat");

        // 1. ensure_turn_snapshot captures once per (chat_id, seq) and is a no-op on repeat calls.
        std::fs::write(project_dir.join("tracked.txt"), "v0").unwrap();
        env.snapshots
            .ensure_turn_snapshot(&chat.id, 1, Some(&proj.id), Some(&project_dir))
            .await;

        let first_updated_at: String = sqlx::query_scalar(
            "SELECT updated_at FROM turn_snapshots WHERE chat_id = ? AND seq = 1",
        )
        .bind(&chat.id)
        .fetch_one(&env.pool)
        .await
        .expect("snapshot row exists");

        {
            let guard = env.snapshots.captured_turns.lock().unwrap();
            assert!(guard.contains(&(chat.id.clone(), 1)));
        }

        // Repeat call in same turn must be a no-op (updated_at unchanged).
        env.snapshots
            .ensure_turn_snapshot(&chat.id, 1, Some(&proj.id), Some(&project_dir))
            .await;
        let second_updated_at: String = sqlx::query_scalar(
            "SELECT updated_at FROM turn_snapshots WHERE chat_id = ? AND seq = 1",
        )
        .bind(&chat.id)
        .fetch_one(&env.pool)
        .await
        .expect("snapshot row still exists");
        assert_eq!(first_updated_at, second_updated_at);

        // 2. Rewinding a project chat turn that ONLY used backup_file_before_modify
        //    (zero turn_snapshots rows) restores modified files AND removes empty created subdirs.
        let chat_write_only = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .expect("create write-only chat");

        let existing = project_dir.join("existing.txt");
        let nested_new = project_dir.join("nested").join("sub").join("created.txt");
        std::fs::write(&existing, "before").unwrap();

        env.snapshots
            .backup_file_before_modify(&chat_write_only.id, 1, &existing)
            .await
            .expect("backup existing");
        std::fs::write(&existing, "after").unwrap();

        env.snapshots
            .backup_file_before_modify(&chat_write_only.id, 1, &nested_new)
            .await
            .expect("backup nested_new");
        std::fs::create_dir_all(nested_new.parent().unwrap()).unwrap();
        std::fs::write(&nested_new, "brand_new").unwrap();

        let snap_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM turn_snapshots WHERE chat_id = ?",
        )
        .bind(&chat_write_only.id)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        assert_eq!(snap_count, 0);

        env.snapshots
            .restore_for_rewind(&chat_write_only.id, 1)
            .await
            .expect("restore write-only turn");

        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "before");
        assert!(!nested_new.exists());
        assert!(!project_dir.join("nested").join("sub").exists());
        assert!(!project_dir.join("nested").exists());
        assert!(project_dir.exists());
    }

    #[tokio::test]
    async fn backup_skips_build_dirs_artifacts_and_shadow_gc_preserves_live_trees() {
        let env = TestEnv::new().await;
        let project_dir = env.root.join("proj_bloat_guard");
        std::fs::create_dir_all(project_dir.join("backend").join("target_verify").join("debug"))
            .unwrap();
        std::fs::create_dir_all(project_dir.join("backend").join("target-test")).unwrap();
        std::fs::create_dir_all(project_dir.join("src")).unwrap();

        let src_file = project_dir.join("src").join("app.rs");
        let env_file = project_dir.join(".env");
        let pdb_file = project_dir.join("src").join("debug.pdb");
        let target_verify_file = project_dir
            .join("backend")
            .join("target_verify")
            .join("debug")
            .join("artifact.bin");
        let target_dash_file = project_dir
            .join("backend")
            .join("target-test")
            .join("obj.o");

        std::fs::write(&src_file, "fn main() {}\n").unwrap();
        std::fs::write(&env_file, "KEY=1\n").unwrap();
        std::fs::write(&pdb_file, "fake pdb").unwrap();
        std::fs::write(&target_verify_file, "huge artifact").unwrap();
        std::fs::write(&target_dash_file, "huge obj").unwrap();

        let proj = db::projects::create_or_get_project(
            &env.pool,
            &project_dir.to_string_lossy(),
            None,
        )
        .await
        .unwrap();
        let chat = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .unwrap();

        // 1. Layer 2 skips target_verify, target-test, and *.pdb, while keeping src and .env.
        env.snapshots
            .backup_dir_files_before_modify(
                &chat.id,
                1,
                &[
                    src_file.clone(),
                    env_file.clone(),
                    pdb_file.clone(),
                    target_verify_file.clone(),
                    target_dash_file.clone(),
                ],
            )
            .await
            .unwrap();

        let backed_paths: Vec<String> = sqlx::query_scalar(
            "SELECT file_path FROM turn_file_backups WHERE chat_id = ? ORDER BY file_path ASC",
        )
        .bind(&chat.id)
        .fetch_all(&env.pool)
        .await
        .unwrap();
        assert_eq!(backed_paths.len(), 2);
        assert!(backed_paths.iter().any(|p| p.ends_with("app.rs")));
        assert!(backed_paths.iter().any(|p| p.ends_with(".env")));

        // 2. Shadow-git excludes target_verify/, target-test/, and *.pdb even after stale exclude file.
        let shadow_dir = env.snapshots.shadow_repo_dir(&proj.id);
        std::fs::create_dir_all(shadow_dir.join("info")).unwrap();
        std::fs::write(shadow_dir.join("info").join("exclude"), "target/\n").unwrap();

        env.snapshots
            .begin_turn_snapshot(&chat.id, 1, Some(&proj.id), Some(&project_dir))
            .await;
        std::fs::write(&src_file, "fn main() { println!(\"v2\"); }\n").unwrap();
        env.snapshots
            .finalize_or_refresh_turn_snapshot(&chat.id, 1)
            .await;

        let exclude_now = std::fs::read_to_string(shadow_dir.join("info").join("exclude")).unwrap();
        assert!(exclude_now.contains("target_*/"));
        assert!(exclude_now.contains("target-*/"));
        assert!(exclude_now.contains("*.pdb"));

        // 3. Create an unreachable tree from a deleted chat, run GC with threshold 1,
        //    and verify live chat rewind still restores app.rs cleanly.
        let temp_chat = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .unwrap();
        env.snapshots
            .begin_turn_snapshot(&temp_chat.id, 1, Some(&proj.id), Some(&project_dir))
            .await;
        db::chats::delete_chat(&env.pool, &temp_chat.id).await.unwrap();

        env.snapshots.gc_shadow_repos(1).await;

        env.snapshots.restore_for_rewind(&chat.id, 1).await.unwrap();
        assert_eq!(std::fs::read_to_string(&src_file).unwrap(), "fn main() {}\n");
    }

    #[tokio::test]
    async fn tool_rewind_restores_files_to_state_before_second_tool() {
        let env = TestEnv::new().await;
        let project_dir = env.root.join("proj_tool_rewind");
        std::fs::create_dir_all(&project_dir).unwrap();
        let file_a = project_dir.join("a.txt");
        let file_b = project_dir.join("b.txt");
        std::fs::write(&file_a, "initial\n").unwrap();

        let proj = db::projects::create_or_get_project(
            &env.pool,
            &project_dir.to_string_lossy(),
            None,
        )
        .await
        .unwrap();
        let chat = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .unwrap();

        env.snapshots
            .begin_turn_snapshot(&chat.id, 2, Some(&proj.id), Some(&project_dir))
            .await;

        // Tool 1 modifies a.txt -> "after tool 1\n"
        env.snapshots
            .begin_tool_snapshot(&chat.id, 2, "tc_1", Some(&proj.id), Some(&project_dir))
            .await;
        env.snapshots
            .backup_file_before_tool_modify(&chat.id, 2, "tc_1", &file_a)
            .await
            .unwrap();
        std::fs::write(&file_a, "after tool 1\n").unwrap();
        env.snapshots.finalize_tool_snapshot(&chat.id, "tc_1").await;

        // Tool 2 modifies a.txt -> "after tool 2\n" and creates b.txt
        env.snapshots
            .begin_tool_snapshot(&chat.id, 2, "tc_2", Some(&proj.id), Some(&project_dir))
            .await;
        env.snapshots
            .backup_file_before_tool_modify(&chat.id, 2, "tc_2", &file_a)
            .await
            .unwrap();
        env.snapshots
            .backup_file_before_tool_modify(&chat.id, 2, "tc_2", &file_b)
            .await
            .unwrap();
        std::fs::write(&file_a, "after tool 2\n").unwrap();
        std::fs::write(&file_b, "created by tool 2\n").unwrap();
        env.snapshots.finalize_tool_snapshot(&chat.id, "tc_2").await;

        env.snapshots
            .finalize_or_refresh_turn_snapshot(&chat.id, 2)
            .await;

        // Rewind to just before tc_2 (keep turn 2 truncated, after_seq_exclusive = 2)
        let removed_ids = vec!["tc_2".to_string()];
        env.snapshots
            .restore_for_tool_rewind(&chat.id, 2, &removed_ids, &[])
            .await
            .unwrap();
        env.snapshots
            .finalize_or_refresh_turn_snapshot(&chat.id, 2)
            .await;

        assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "after tool 1\n");
        assert!(!file_b.exists());
    }

    #[tokio::test]
    async fn shell_tool_snapshot_and_backup_dedup_preserve_refcounted_rewind() {
        let env = TestEnv::new().await;
        let project_dir = env.root.join("proj_dedup");
        std::fs::create_dir_all(&project_dir).unwrap();
        let file_a = project_dir.join("a.txt");
        let shell_out = project_dir.join("shell.txt");
        std::fs::write(&file_a, "v0\n").unwrap();

        let proj = db::projects::create_or_get_project(
            &env.pool,
            &project_dir.to_string_lossy(),
            None,
        )
        .await
        .unwrap();
        let chat = db::chats::create_chat(
            &env.pool,
            None,
            "".to_string(),
            ReasoningLevel::Off,
            Some(proj.id.clone()),
        )
        .await
        .unwrap();

        // Tool 1: file edit — first modification in turn must deduplicate turn + tool .bin backup
        env.snapshots
            .backup_file_before_tool_modify(&chat.id, 1, "tc_1", &file_a)
            .await
            .unwrap();
        std::fs::write(&file_a, "v1\n").unwrap();

        let turn_bin: Option<String> = sqlx::query_scalar(
            "SELECT backup_file FROM turn_file_backups WHERE chat_id = ? AND seq = ?",
        )
        .bind(&chat.id)
        .bind(1_i64)
        .fetch_one(&env.pool)
        .await
        .unwrap();
        let tool1_bin: Option<String> = sqlx::query_scalar(
            "SELECT backup_file FROM tool_file_backups WHERE chat_id = ? AND tool_call_id = ?",
        )
        .bind(&chat.id)
        .bind("tc_1")
        .fetch_one(&env.pool)
        .await
        .unwrap();
        assert!(turn_bin.is_some());
        assert_eq!(
            turn_bin, tool1_bin,
            "first tool edit in a turn must reuse turn backup .bin without duplicating on disk"
        );
        let shared_bin_path = env
            .snapshots
            .backups_root()
            .join(&chat.id)
            .join(turn_bin.as_ref().unwrap());
        assert!(shared_bin_path.exists());

        // Tool 2: second edit of same file creates its own pre-tool backup (v1)
        env.snapshots
            .backup_file_before_tool_modify(&chat.id, 1, "tc_2", &file_a)
            .await
            .unwrap();
        std::fs::write(&file_a, "v2\n").unwrap();

        // Tool 3: shell tool via combined begin_shell_tool_snapshot creates shell.txt
        env.snapshots
            .begin_shell_tool_snapshot(&chat.id, 1, "tc_3", Some(&proj.id), Some(&project_dir))
            .await;
        std::fs::write(&shell_out, "from_shell\n").unwrap();
        env.snapshots.finalize_tool_snapshot(&chat.id, "tc_3").await;
        env.snapshots
            .finalize_or_refresh_turn_snapshot(&chat.id, 1)
            .await;

        // Tool rewind removing tc_2 and tc_3 restores a.txt -> v1 and deletes shell.txt
        env.snapshots
            .restore_for_tool_rewind(&chat.id, 1, &["tc_2".to_string(), "tc_3".to_string()], &[])
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "v1\n");
        assert!(!shell_out.exists());

        // Tool rewind removing tc_1 deletes tool_file_backups row + runs cleanup_backup_files,
        // but shared .bin MUST stay alive while turn_file_backups still references it!
        let tool1_cleanup_files = env
            .snapshots
            .collect_tool_rewind_backup_files(&chat.id, 1, &["tc_1".to_string()], &[])
            .await
            .unwrap();
        env.snapshots
            .restore_for_tool_rewind(&chat.id, 1, &["tc_1".to_string()], &[])
            .await
            .unwrap();
        sqlx::query("DELETE FROM tool_file_backups WHERE chat_id = ? AND tool_call_id = ?")
            .bind(&chat.id)
            .bind("tc_1")
            .execute(&env.pool)
            .await
            .unwrap();
        env.snapshots
            .cleanup_backup_files_by_chat(&tool1_cleanup_files)
            .await;
        assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "v0\n");
        assert!(
            shared_bin_path.exists(),
            "shared .bin must NOT be unlinked while turn_file_backups still references it"
        );

        // Modify again, then full turn rewind + DB row removal + cleanup_backup_files MUST restore v0 and unlink .bin!
        std::fs::write(&file_a, "v_after_tool_rewind\n").unwrap();
        let turn_cleanup_files = env
            .snapshots
            .collect_backup_files_from_seq(&chat.id, 1)
            .await
            .unwrap();
        env.snapshots
            .restore_for_rewind(&chat.id, 1)
            .await
            .unwrap();
        sqlx::query("DELETE FROM turn_file_backups WHERE chat_id = ? AND seq >= 1")
            .bind(&chat.id)
            .execute(&env.pool)
            .await
            .unwrap();
        sqlx::query("DELETE FROM tool_file_backups WHERE chat_id = ? AND turn_seq >= 1")
            .bind(&chat.id)
            .execute(&env.pool)
            .await
            .unwrap();
        env.snapshots
            .cleanup_backup_files(&chat.id, &turn_cleanup_files)
            .await;
        assert_eq!(std::fs::read_to_string(&file_a).unwrap(), "v0\n");
        assert!(
            !shared_bin_path.exists(),
            "shared .bin must be unlinked once both tool and turn backup rows are removed"
        );
    }
}
