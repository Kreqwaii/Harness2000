use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::Utc;
use sqlx::{Row, SqlitePool};

use crate::db::acquire_write_guard;
use crate::error::AppError;
use crate::models::{ChatSummary, FileChangeDto, GlobalEvent};
use crate::state::AppState;
use crate::tools::job_object::strip_verbatim_prefix;

pub const MAX_DIFF_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_BASELINE_ENTRIES: usize = 512;
pub const MAX_BASELINE_TOTAL_BYTES: usize = 32 * 1024 * 1024;

const BINARY_PROBE_BYTES: usize = 8192;
const MAX_MYERS_D: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileBaseline {
    Missing,
    Binary,
    Text(String),
    TooLarge,
}

impl FileBaseline {
    fn approx_bytes(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Missing | Self::Binary | Self::TooLarge => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FileDeltaCapture {
    pub path: PathBuf,
    pub before: FileBaseline,
    pub after: FileBaseline,
}

type BaselineKey = (String, i64, String);

struct BaselineEntry {
    baseline: FileBaseline,
    approx_bytes: usize,
    inserted_order: u64,
}

#[derive(Default)]
struct BaselineCache {
    entries: HashMap<BaselineKey, BaselineEntry>,
    total_bytes: usize,
    next_order: u64,
}

impl BaselineCache {
    fn evict_if_needed(&mut self, protected_key: &BaselineKey) {
        while self.entries.len() > MAX_BASELINE_ENTRIES
            || (self.total_bytes > MAX_BASELINE_TOTAL_BYTES && self.entries.len() > 1)
        {
            let oldest_key = self
                .entries
                .iter()
                .filter(|(k, _)| *k != protected_key)
                .min_by_key(|(_, entry)| entry.inserted_order)
                .map(|(k, _)| k.clone());

            let Some(key_to_remove) = oldest_key else {
                break;
            };
            if let Some(removed) = self.entries.remove(&key_to_remove) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
        }
    }
}

/// Thread-safe cache storing each file's initial baseline at the start of a turn.
pub struct TurnFileTracker {
    cache: Mutex<BaselineCache>,
}

impl Default for TurnFileTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl TurnFileTracker {
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(BaselineCache::default()),
        }
    }

    pub fn get_or_insert_baseline(
        &self,
        chat_id: &str,
        turn_seq: i64,
        path_key: &str,
        before: FileBaseline,
    ) -> FileBaseline {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key: BaselineKey = (chat_id.to_string(), turn_seq, path_key.to_string());

        if let Some(existing) = cache.entries.get(&key) {
            return existing.baseline.clone();
        }

        let approx_bytes = before.approx_bytes();
        let inserted_order = cache.next_order;
        cache.next_order = cache.next_order.saturating_add(1);
        cache.total_bytes = cache.total_bytes.saturating_add(approx_bytes);
        cache.entries.insert(
            key.clone(),
            BaselineEntry {
                baseline: before.clone(),
                approx_bytes,
                inserted_order,
            },
        );
        cache.evict_if_needed(&key);
        before
    }

    #[cfg(test)]
    pub fn clear_turn(&self, chat_id: &str, turn_seq: i64) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed_bytes = 0usize;
        cache.entries.retain(|(cid, seq, _), entry| {
            let remove = cid == chat_id && *seq == turn_seq;
            if remove {
                removed_bytes = removed_bytes.saturating_add(entry.approx_bytes);
            }
            !remove
        });
        cache.total_bytes = cache.total_bytes.saturating_sub(removed_bytes);
    }

    pub fn clear_from_seq(&self, chat_id: &str, min_seq: i64) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed_bytes = 0usize;
        cache.entries.retain(|(cid, seq, _), entry| {
            let remove = cid == chat_id && *seq >= min_seq;
            if remove {
                removed_bytes = removed_bytes.saturating_add(entry.approx_bytes);
            }
            !remove
        });
        cache.total_bytes = cache.total_bytes.saturating_sub(removed_bytes);
    }

    pub fn clear_chat(&self, chat_id: &str) {
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed_bytes = 0usize;
        cache.entries.retain(|(cid, _, _), entry| {
            let remove = cid == chat_id;
            if remove {
                removed_bytes = removed_bytes.saturating_add(entry.approx_bytes);
            }
            !remove
        });
        cache.total_bytes = cache.total_bytes.saturating_sub(removed_bytes);
    }
}

pub fn normalize_file_path_key(path: &Path) -> String {
    let mut normalized = strip_verbatim_prefix(path).replace('\\', "/");

    while normalized.ends_with('/') {
        if normalized == "/" {
            break;
        }
        let bytes = normalized.as_bytes();
        if bytes.len() == 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            break;
        }
        normalized.pop();
    }

    if cfg!(windows) {
        normalized = normalized.to_lowercase();
    }

    normalized
}

fn decode_utf16_strict(bytes: &[u8], little_endian: bool) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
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

    String::from_utf16(&code_units).ok()
}

pub fn baseline_from_bytes(bytes: &[u8]) -> FileBaseline {
    if bytes.len() > MAX_DIFF_TEXT_BYTES {
        return FileBaseline::TooLarge;
    }

    if bytes.starts_with(&[0xFF, 0xFE]) {
        return match decode_utf16_strict(&bytes[2..], true) {
            Some(text) if text.len() > MAX_DIFF_TEXT_BYTES => FileBaseline::TooLarge,
            Some(text) => FileBaseline::Text(text),
            None => FileBaseline::Binary,
        };
    }

    if bytes.starts_with(&[0xFE, 0xFF]) {
        return match decode_utf16_strict(&bytes[2..], false) {
            Some(text) if text.len() > MAX_DIFF_TEXT_BYTES => FileBaseline::TooLarge,
            Some(text) => FileBaseline::Text(text),
            None => FileBaseline::Binary,
        };
    }

    let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
    if bytes[..probe_len].contains(&0x00) {
        return FileBaseline::Binary;
    }

    let payload = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match std::str::from_utf8(payload) {
        Ok(text) => FileBaseline::Text(text.to_owned()),
        Err(_) => FileBaseline::Binary,
    }
}

pub fn baseline_from_text(text: &str) -> FileBaseline {
    if text.len() > MAX_DIFF_TEXT_BYTES {
        FileBaseline::TooLarge
    } else {
        FileBaseline::Text(text.to_owned())
    }
}

pub async fn read_file_baseline(path: &Path) -> FileBaseline {
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return FileBaseline::Missing,
        Err(_) => return FileBaseline::Missing,
    };

    if meta.is_dir() {
        return FileBaseline::Missing;
    }

    if meta.len() > MAX_DIFF_TEXT_BYTES as u64 {
        return FileBaseline::TooLarge;
    }

    match tokio::fs::read(path).await {
        Ok(bytes) => baseline_from_bytes(&bytes),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => FileBaseline::Missing,
        Err(_) => FileBaseline::Binary,
    }
}

pub fn count_text_lines(text: &str) -> i64 {
    text.lines().count() as i64
}

/// Computes `(added_lines, removed_lines)` between `before` and `after`.
pub fn compute_line_diff(before: &str, after: &str) -> (i64, i64) {
    let before_lines: Vec<&str> = before.lines().collect();
    let after_lines: Vec<&str> = after.lines().collect();

    let mut prefix = 0usize;
    let min_len = before_lines.len().min(after_lines.len());
    while prefix < min_len && before_lines[prefix] == after_lines[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    let rem_before = before_lines.len() - prefix;
    let rem_after = after_lines.len() - prefix;
    let max_suffix = rem_before.min(rem_after);
    while suffix < max_suffix
        && before_lines[before_lines.len() - 1 - suffix]
            == after_lines[after_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let a = &before_lines[prefix..before_lines.len() - suffix];
    let b = &after_lines[prefix..after_lines.len() - suffix];

    let n = a.len();
    let m = b.len();

    if n == 0 {
        return (m as i64, 0);
    }
    if m == 0 {
        return (0, n as i64);
    }

    let max_d = (n + m).min(MAX_MYERS_D);
    let offset = max_d as isize;
    let mut v = vec![0usize; 2 * max_d + 1];

    for d in 0..=max_d {
        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let idx = (k + offset) as usize;
            let mut x = if k == -d_i || (k != d_i && v[idx - 1] < v[idx + 1]) {
                v[idx + 1]
            } else {
                v[idx - 1] + 1
            };
            let mut y = (x as isize - k) as usize;

            while x < n && y < m && a[x] == b[y] {
                x += 1;
                y += 1;
            }

            v[idx] = x;

            if x >= n && y >= m {
                let d_i64 = d as i64;
                let n_i64 = n as i64;
                let m_i64 = m as i64;
                let added = (d_i64 + m_i64 - n_i64) / 2;
                let removed = (d_i64 + n_i64 - m_i64) / 2;
                return (added, removed);
            }

            k += 2;
        }
    }

    // Fast multiset intersection fallback when edit distance exceeds MAX_MYERS_D.
    let mut counts: HashMap<&str, usize> = HashMap::with_capacity(n);
    for &line in a {
        *counts.entry(line).or_insert(0) += 1;
    }
    let mut common = 0usize;
    for &line in b {
        if let Some(count) = counts.get_mut(line) {
            if *count > 0 {
                *count -= 1;
                common += 1;
            }
        }
    }

    let added = (m - common) as i64;
    let removed = (n - common) as i64;
    (added, removed)
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_turn_file_change(
    pool: &SqlitePool,
    chat_id: &str,
    turn_seq: i64,
    path_key: &str,
    file_path: &str,
    change_kind: &str,
    added_lines: i64,
    removed_lines: i64,
    is_binary: bool,
) -> Result<(), AppError> {
    let _write_guard = acquire_write_guard().await;
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        r#"
        INSERT INTO turn_file_changes (
            chat_id, turn_seq, path_key, file_path, change_kind,
            added_lines, removed_lines, is_binary, updated_at
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(chat_id, turn_seq, path_key) DO UPDATE SET
            file_path = excluded.file_path,
            change_kind = excluded.change_kind,
            added_lines = excluded.added_lines,
            removed_lines = excluded.removed_lines,
            is_binary = excluded.is_binary,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(chat_id)
    .bind(turn_seq)
    .bind(path_key)
    .bind(file_path)
    .bind(change_kind)
    .bind(added_lines)
    .bind(removed_lines)
    .bind(i64::from(is_binary))
    .bind(now)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn delete_turn_file_change(
    pool: &SqlitePool,
    chat_id: &str,
    turn_seq: i64,
    path_key: &str,
) -> Result<(), AppError> {
    let _write_guard = acquire_write_guard().await;
    sqlx::query(
        "DELETE FROM turn_file_changes WHERE chat_id = ? AND turn_seq = ? AND path_key = ?",
    )
    .bind(chat_id)
    .bind(turn_seq)
    .bind(path_key)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn list_for_turn(
    pool: &SqlitePool,
    chat_id: &str,
    turn_seq: i64,
) -> Result<Vec<FileChangeDto>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT file_path, change_kind, added_lines, removed_lines, is_binary
        FROM turn_file_changes
        WHERE chat_id = ? AND turn_seq = ?
        ORDER BY updated_at ASC, id ASC
        "#,
    )
    .bind(chat_id)
    .bind(turn_seq)
    .fetch_all(pool)
    .await?;

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        out.push(FileChangeDto {
            path: row.try_get("file_path")?,
            change_kind: row.try_get("change_kind")?,
            added_lines: row.try_get("added_lines")?,
            removed_lines: row.try_get("removed_lines")?,
            is_binary: row.try_get::<i64, _>("is_binary")? != 0,
        });
    }
    Ok(out)
}

pub async fn list_grouped_by_turn(
    pool: &SqlitePool,
    chat_id: &str,
) -> Result<HashMap<i64, Vec<FileChangeDto>>, AppError> {
    let rows = sqlx::query(
        r#"
        SELECT turn_seq, file_path, change_kind, added_lines, removed_lines, is_binary
        FROM turn_file_changes
        WHERE chat_id = ?
        ORDER BY turn_seq ASC, updated_at ASC, id ASC
        "#,
    )
    .bind(chat_id)
    .fetch_all(pool)
    .await?;

    let mut grouped: HashMap<i64, Vec<FileChangeDto>> = HashMap::new();
    for row in rows {
        let turn_seq: i64 = row.try_get("turn_seq")?;
        let dto = FileChangeDto {
            path: row.try_get("file_path")?,
            change_kind: row.try_get("change_kind")?,
            added_lines: row.try_get("added_lines")?,
            removed_lines: row.try_get("removed_lines")?,
            is_binary: row.try_get::<i64, _>("is_binary")? != 0,
        };
        grouped.entry(turn_seq).or_default().push(dto);
    }
    Ok(grouped)
}

fn dedup_preserve_order(paths: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::with_capacity(paths.len());
    let mut unique = Vec::with_capacity(paths.len());
    for path in paths {
        if seen.insert(path.clone()) {
            unique.push(path);
        }
    }
    unique
}

pub async fn delete_from_seq(
    pool: &SqlitePool,
    chat_id: &str,
    min_seq: i64,
) -> Result<Vec<String>, AppError> {
    let _write_guard = acquire_write_guard().await;
    let paths: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT file_path
        FROM turn_file_changes
        WHERE chat_id = ? AND turn_seq >= ?
        ORDER BY updated_at ASC, id ASC
        "#,
    )
    .bind(chat_id)
    .bind(min_seq)
    .fetch_all(pool)
    .await?;

    sqlx::query("DELETE FROM turn_file_changes WHERE chat_id = ? AND turn_seq >= ?")
        .bind(chat_id)
        .bind(min_seq)
        .execute(pool)
        .await?;

    Ok(dedup_preserve_order(paths))
}

pub async fn list_paths_from_seq(
    pool: &SqlitePool,
    chat_id: &str,
    min_seq: i64,
) -> Result<Vec<String>, AppError> {
    let paths: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT file_path
        FROM turn_file_changes
        WHERE chat_id = ? AND turn_seq >= ?
        ORDER BY updated_at ASC, id ASC
        "#,
    )
    .bind(chat_id)
    .bind(min_seq)
    .fetch_all(pool)
    .await?;

    Ok(dedup_preserve_order(paths))
}

pub async fn resolve_owner_turn_target(
    state: &AppState,
    chat: &ChatSummary,
) -> Result<Option<(String, i64)>, AppError> {
    if chat.parent_chat_id.is_none() {
        return Ok(None);
    }

    let mut current = chat.clone();
    let mut visited = HashSet::new();
    visited.insert(current.id.clone());

    for _ in 0..32 {
        let Some(parent_id) = current.parent_chat_id.as_deref() else {
            break;
        };
        if !visited.insert(parent_id.to_string()) {
            return Ok(None);
        }
        current = match crate::db::chats::get_chat(&state.db, parent_id).await {
            Ok(parent) => parent,
            Err(AppError::NotFound(_)) => return Ok(None),
            Err(err) => return Err(err),
        };
    }

    if current.parent_chat_id.is_some() {
        return Ok(None);
    }

    let owner = current;

    if let Some(live) = state.get_live_turn(&owner.id) {
        if let Some(after_seq) = live.after_seq {
            return Ok(Some((owner.id, after_seq)));
        }
    }

    if owner.is_root_chat() {
        let origin_root_seq =
            crate::db::subagents::resolve_current_origin_root_seq(&state.db, chat).await?;
        if let Some(origin_seq) = origin_root_seq {
            let next_real_user_seq: Option<i64> = sqlx::query_scalar(
                r#"
                SELECT MIN(seq)
                FROM messages
                WHERE chat_id = ? AND role = 'user' AND wakeup_source IS NULL AND seq > ?
                "#,
            )
            .bind(&owner.id)
            .bind(origin_seq)
            .fetch_one(&state.db)
            .await?;

            let latest_user_seq: Option<i64> = if let Some(next_seq) = next_real_user_seq {
                sqlx::query_scalar(
                    r#"
                    SELECT MAX(seq)
                    FROM messages
                    WHERE chat_id = ? AND role = 'user' AND seq >= ? AND seq < ?
                    "#,
                )
                .bind(&owner.id)
                .bind(origin_seq)
                .bind(next_seq)
                .fetch_one(&state.db)
                .await?
            } else {
                sqlx::query_scalar(
                    r#"
                    SELECT MAX(seq)
                    FROM messages
                    WHERE chat_id = ? AND role = 'user' AND seq >= ?
                    "#,
                )
                .bind(&owner.id)
                .bind(origin_seq)
                .fetch_one(&state.db)
                .await?
            };

            return Ok(Some((owner.id, latest_user_seq.unwrap_or(origin_seq))));
        }
    } else {
        let max_user_seq: Option<i64> = sqlx::query_scalar(
            "SELECT MAX(seq) FROM messages WHERE chat_id = ? AND role = 'user'",
        )
        .bind(&owner.id)
        .fetch_one(&state.db)
        .await?;

        if let Some(seq) = max_user_seq {
            return Ok(Some((owner.id, seq)));
        }
    }

    Ok(None)
}

enum DeltaOutcome {
    Unchanged,
    Changed {
        change_kind: &'static str,
        added_lines: i64,
        removed_lines: i64,
        is_binary: bool,
    },
}

fn evaluate_delta(before: &FileBaseline, after: &FileBaseline) -> DeltaOutcome {
    match (before, after) {
        (FileBaseline::Missing, FileBaseline::Missing) => DeltaOutcome::Unchanged,
        (FileBaseline::Missing, FileBaseline::Text(after_text)) => DeltaOutcome::Changed {
            change_kind: "created",
            added_lines: count_text_lines(after_text),
            removed_lines: 0,
            is_binary: false,
        },
        (FileBaseline::Missing, FileBaseline::Binary | FileBaseline::TooLarge) => {
            DeltaOutcome::Changed {
                change_kind: "created",
                added_lines: 0,
                removed_lines: 0,
                is_binary: true,
            }
        }
        (FileBaseline::Text(before_text), FileBaseline::Missing) => DeltaOutcome::Changed {
            change_kind: "deleted",
            added_lines: 0,
            removed_lines: count_text_lines(before_text),
            is_binary: false,
        },
        (FileBaseline::Binary | FileBaseline::TooLarge, FileBaseline::Missing) => {
            DeltaOutcome::Changed {
                change_kind: "deleted",
                added_lines: 0,
                removed_lines: 0,
                is_binary: true,
            }
        }
        (FileBaseline::Text(before_text), FileBaseline::Text(after_text)) => {
            if before_text == after_text {
                DeltaOutcome::Unchanged
            } else {
                let (added_lines, removed_lines) = compute_line_diff(before_text, after_text);
                DeltaOutcome::Changed {
                    change_kind: "modified",
                    added_lines,
                    removed_lines,
                    is_binary: false,
                }
            }
        }
        (
            FileBaseline::Text(_) | FileBaseline::Binary | FileBaseline::TooLarge,
            FileBaseline::Binary | FileBaseline::TooLarge,
        )
        | (FileBaseline::Binary | FileBaseline::TooLarge, FileBaseline::Text(_)) => {
            DeltaOutcome::Changed {
                change_kind: "modified",
                added_lines: 0,
                removed_lines: 0,
                is_binary: true,
            }
        }
    }
}

pub async fn record_tool_file_deltas(
    state: &AppState,
    chat: Option<&ChatSummary>,
    chat_id: &str,
    turn_seq: i64,
    deltas: &[FileDeltaCapture],
) {
    if deltas.is_empty() {
        return;
    }

    let mut targets: Vec<(String, i64)> = vec![(chat_id.to_string(), turn_seq)];
    if let Some(chat_summary) = chat {
        match resolve_owner_turn_target(state, chat_summary).await {
            Ok(Some(owner_target)) => {
                if owner_target != targets[0] {
                    targets.push(owner_target);
                }
            }
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(
                    chat_id = %chat_id,
                    turn_seq,
                    "Failed to resolve owner turn target for file deltas: {err}"
                );
            }
        }
    }

    let prepared: Vec<(String, String, &FileDeltaCapture)> = deltas
        .iter()
        .map(|delta| {
            let path_key = normalize_file_path_key(&delta.path);
            let display_path = strip_verbatim_prefix(&delta.path);
            (path_key, display_path, delta)
        })
        .collect();

    let touched_paths = dedup_preserve_order(
        prepared
            .iter()
            .map(|(_, display_path, _)| display_path.clone())
            .collect(),
    );

    for (target_chat_id, target_turn_seq) in targets {
        for (path_key, display_path, delta) in &prepared {
            let initial_before = state.file_changes.get_or_insert_baseline(
                &target_chat_id,
                target_turn_seq,
                path_key,
                delta.before.clone(),
            );

            match evaluate_delta(&initial_before, &delta.after) {
                DeltaOutcome::Unchanged => {
                    if let Err(err) = delete_turn_file_change(
                        &state.db,
                        &target_chat_id,
                        target_turn_seq,
                        path_key,
                    )
                    .await
                    {
                        tracing::warn!(
                            chat_id = %target_chat_id,
                            turn_seq = target_turn_seq,
                            path = %display_path,
                            "Failed to delete reverted turn file change: {err}"
                        );
                    }
                }
                DeltaOutcome::Changed {
                    change_kind,
                    added_lines,
                    removed_lines,
                    is_binary,
                } => {
                    if let Err(err) = upsert_turn_file_change(
                        &state.db,
                        &target_chat_id,
                        target_turn_seq,
                        path_key,
                        display_path,
                        change_kind,
                        added_lines,
                        removed_lines,
                        is_binary,
                    )
                    .await
                    {
                        tracing::warn!(
                            chat_id = %target_chat_id,
                            turn_seq = target_turn_seq,
                            path = %display_path,
                            "Failed to upsert turn file change: {err}"
                        );
                    }
                }
            }
        }

        match list_for_turn(&state.db, &target_chat_id, target_turn_seq).await {
            Ok(file_changes) => {
                state.set_live_turn_file_changes(
                    &target_chat_id,
                    target_turn_seq,
                    file_changes.clone(),
                );
                state.broadcast_event(GlobalEvent::TurnFileChangesUpdated {
                    chat_id: target_chat_id,
                    turn_seq: target_turn_seq,
                    file_changes,
                    touched_paths: touched_paths.clone(),
                });
            }
            Err(err) => {
                tracing::warn!(
                    chat_id = %target_chat_id,
                    turn_seq = target_turn_seq,
                    "Failed to list turn file changes after update: {err}"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_line_diff_basic_cases() {
        assert_eq!(compute_line_diff("", ""), (0, 0));
        assert_eq!(compute_line_diff("a\nb\nc\n", "a\nb\nc\n"), (0, 0));
        assert_eq!(compute_line_diff("", "a\nb\n"), (2, 0));
        assert_eq!(compute_line_diff("a\nb\n", ""), (0, 2));
        assert_eq!(compute_line_diff("a\nb\nc", "a\nX\nc"), (1, 1));
        assert_eq!(compute_line_diff("a\nb\nc", "a\nb\nX\nY\nc"), (2, 0));
        assert_eq!(compute_line_diff("a\nb\nX\nY\nc", "a\nb\nc"), (0, 2));
    }

    #[test]
    fn compute_line_diff_reorder_crlf_and_empty_lines() {
        assert_eq!(compute_line_diff("a\nb\nc", "c\nb\na"), (2, 2));
        assert_eq!(compute_line_diff("a\r\nb\r\nc\r\n", "a\nb\nc\n"), (0, 0));
        assert_eq!(compute_line_diff("a\r\n\r\nb", "a\n\nX\nb"), (1, 0));
        assert_eq!(compute_line_diff("\n\n", "\n"), (0, 1));
    }

    #[test]
    fn compute_line_diff_large_fallback_over_max_myers_d() {
        let mut before = String::new();
        let mut after = String::new();
        for i in 0..1500 {
            before.push_str(&format!("old_line_{i}\n"));
        }
        for i in 0..1500 {
            after.push_str(&format!("new_line_{i}\n"));
        }
        // Edit distance is 3000 > MAX_MYERS_D (2048), exercises multiset fallback.
        assert_eq!(compute_line_diff(&before, &after), (1500, 1500));

        // With 100 shared lines in different order, fallback should detect common lines.
        let mut before_shared = String::new();
        let mut after_shared = String::new();
        for i in 0..100 {
            before_shared.push_str(&format!("shared_{i}\n"));
        }
        for i in 0..1200 {
            before_shared.push_str(&format!("only_before_{i}\n"));
            after_shared.push_str(&format!("only_after_{i}\n"));
        }
        for i in (0..100).rev() {
            after_shared.push_str(&format!("shared_{i}\n"));
        }
        assert_eq!(compute_line_diff(&before_shared, &after_shared), (1200, 1200));
    }

    #[test]
    fn baseline_from_bytes_decodes_encodings_and_limits() {
        assert_eq!(
            baseline_from_bytes(b"hello\nworld"),
            FileBaseline::Text("hello\nworld".to_string())
        );

        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(b"bom text");
        assert_eq!(
            baseline_from_bytes(&utf8_bom),
            FileBaseline::Text("bom text".to_string())
        );

        let mut utf16_le = vec![0xFF, 0xFE];
        for ch in "hi!".encode_utf16() {
            utf16_le.extend_from_slice(&ch.to_le_bytes());
        }
        assert_eq!(
            baseline_from_bytes(&utf16_le),
            FileBaseline::Text("hi!".to_string())
        );

        let mut utf16_be = vec![0xFE, 0xFF];
        for ch in "hi!".encode_utf16() {
            utf16_be.extend_from_slice(&ch.to_be_bytes());
        }
        assert_eq!(
            baseline_from_bytes(&utf16_be),
            FileBaseline::Text("hi!".to_string())
        );

        // Odd-length UTF-16 payload is treated as binary.
        assert_eq!(baseline_from_bytes(&[0xFF, 0xFE, 0x61]), FileBaseline::Binary);

        // NUL byte in probe window is binary.
        assert_eq!(baseline_from_bytes(b"abc\0def"), FileBaseline::Binary);

        // Invalid UTF-8 is binary.
        assert_eq!(baseline_from_bytes(&[0x80, 0xFF, 0xFE]), FileBaseline::Binary);

        // Oversized buffer is TooLarge.
        let huge = vec![b'a'; MAX_DIFF_TEXT_BYTES + 1];
        assert_eq!(baseline_from_bytes(&huge), FileBaseline::TooLarge);
    }

    #[test]
    fn turn_file_tracker_preserves_initial_baseline_clears_and_evicts() {
        let tracker = TurnFileTracker::new();

        let first = tracker.get_or_insert_baseline(
            "chat-1",
            10,
            "c:/repo/a.rs",
            FileBaseline::Text("v1".to_string()),
        );
        assert_eq!(first, FileBaseline::Text("v1".to_string()));

        // Subsequent edits in the same turn keep the original baseline.
        let second = tracker.get_or_insert_baseline(
            "chat-1",
            10,
            "c:/repo/a.rs",
            FileBaseline::Text("v2".to_string()),
        );
        assert_eq!(second, FileBaseline::Text("v1".to_string()));

        tracker.get_or_insert_baseline(
            "chat-1",
            12,
            "c:/repo/b.rs",
            FileBaseline::Text("b1".to_string()),
        );
        tracker.get_or_insert_baseline(
            "chat-1",
            15,
            "c:/repo/c.rs",
            FileBaseline::Text("c1".to_string()),
        );

        // clear_turn only removes turn 10.
        tracker.clear_turn("chat-1", 10);
        let after_clear_turn = tracker.get_or_insert_baseline(
            "chat-1",
            10,
            "c:/repo/a.rs",
            FileBaseline::Text("v3".to_string()),
        );
        assert_eq!(after_clear_turn, FileBaseline::Text("v3".to_string()));
        assert_eq!(
            tracker.get_or_insert_baseline(
                "chat-1",
                12,
                "c:/repo/b.rs",
                FileBaseline::Text("ignored".to_string()),
            ),
            FileBaseline::Text("b1".to_string())
        );

        // clear_from_seq removes >= 12 while keeping 10.
        tracker.clear_from_seq("chat-1", 12);
        assert_eq!(
            tracker.get_or_insert_baseline(
                "chat-1",
                10,
                "c:/repo/a.rs",
                FileBaseline::Text("ignored".to_string()),
            ),
            FileBaseline::Text("v3".to_string())
        );
        assert_eq!(
            tracker.get_or_insert_baseline(
                "chat-1",
                12,
                "c:/repo/b.rs",
                FileBaseline::Text("b2".to_string()),
            ),
            FileBaseline::Text("b2".to_string())
        );

        // Eviction when exceeding MAX_BASELINE_ENTRIES removes the oldest entries.
        let evict_tracker = TurnFileTracker::new();
        for i in 0..(MAX_BASELINE_ENTRIES + 5) {
            evict_tracker.get_or_insert_baseline(
                "chat-evict",
                1,
                &format!("file_{i}"),
                FileBaseline::Text(format!("val_{i}")),
            );
        }
        {
            let guard = evict_tracker.cache.lock().unwrap();
            assert_eq!(guard.entries.len(), MAX_BASELINE_ENTRIES);
            assert!(!guard
                .entries
                .contains_key(&("chat-evict".to_string(), 1, "file_0".to_string())));
            assert!(guard.entries.contains_key(&(
                "chat-evict".to_string(),
                1,
                format!("file_{}", MAX_BASELINE_ENTRIES + 4)
            )));
        }
    }

    #[test]
    fn normalize_file_path_key_strips_verbatim_slashes_and_case() {
        let p = normalize_file_path_key(Path::new(r"\\?\C:\Users\Dev\Project\src\main.rs"));
        if cfg!(windows) {
            assert_eq!(p, "c:/users/dev/project/src/main.rs");
        } else {
            assert_eq!(p, "C:/Users/Dev/Project/src/main.rs");
        }

        let trailing = normalize_file_path_key(Path::new(r"C:\Users\Dev\dir///"));
        if cfg!(windows) {
            assert_eq!(trailing, "c:/users/dev/dir");
        } else {
            assert_eq!(trailing, "C:/Users/Dev/dir");
        }

        let drive_root = normalize_file_path_key(Path::new(r"C:\"));
        if cfg!(windows) {
            assert_eq!(drive_root, "c:/");
        } else {
            assert_eq!(drive_root, "C:/");
        }
    }
}
