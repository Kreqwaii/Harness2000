use std::{
    ffi::OsString,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use uuid::Uuid;

use crate::tools::job_object::strip_verbatim_prefix;

use super::git_shadow::{normalize_cmp_path, remove_dir_all_force, remove_empty_parent_dirs};

/// Maximum single-file size eligible for raw rewind backups (16 MiB).
pub const MAX_BACKUP_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum number of files backed up during a single recursive directory `Delete_File`/`Move_File`.
pub const MAX_DIR_BACKUP_FILES: usize = 500;
/// Maximum total bytes backed up during a single recursive directory `Delete_File`/`Move_File` (64 MiB).
pub const MAX_DIR_BACKUP_TOTAL_BYTES: u64 = 64 * 1024 * 1024;

const SKIPPED_DIR_NAMES: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
    ".turbo",
];

const SKIPPED_FILE_SUFFIXES: &[&str] = &[
    ".pdb",
    ".rlib",
    ".rmeta",
    ".ilk",
    ".obj",
    ".db-wal",
    ".db-shm",
    ".gguf",
];

/// Outcome of attempting to capture a raw pre-modification backup blob.
pub enum BackupCapture {
    Captured {
        existed: bool,
        backup_file: Option<String>,
        bytes: u64,
    },
    Skipped,
}

/// Returns true for build/cache directories and heavy binary artifacts that should never bloat rewind backups.
pub fn should_skip_backup_path(path: &Path) -> bool {
    for comp in path.components() {
        let Component::Normal(seg) = comp else {
            continue;
        };
        let lower = seg.to_string_lossy().to_ascii_lowercase();
        if SKIPPED_DIR_NAMES.contains(&lower.as_str())
            || lower.starts_with("target_")
            || lower.starts_with("target-")
            || lower.ends_with("_snapshots")
            || lower.ends_with("_attachments")
        {
            return true;
        }
    }

    if let Some(name) = path.file_name() {
        let lower = name.to_string_lossy().to_ascii_lowercase();
        if SKIPPED_FILE_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix)) {
            return true;
        }
    }

    false
}

/// Returns `(path_key, canonical_display_path)` resolving symlinks on the longest existing prefix.
pub fn normalize_backup_target(path: &Path) -> (String, PathBuf) {
    let resolved = canonicalize_longest_prefix(path);
    let clean_str = strip_verbatim_prefix(&resolved);
    let clean_path = PathBuf::from(&clean_str);
    let key = normalize_cmp_path(&clean_path);
    (key, clean_path)
}

/// Copies an existing file's bytes into `backups_dir/<chat_id>/<uuid>.bin`, skipping oversized files.
pub async fn capture_backup_file(
    backups_root: &Path,
    chat_id: &str,
    target_path: &Path,
) -> Result<BackupCapture, String> {
    let meta = match tokio::fs::symlink_metadata(target_path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Ok(BackupCapture::Captured {
                existed: false,
                backup_file: None,
                bytes: 0,
            });
        }
        Err(err) => {
            return Err(format!(
                "Failed to inspect '{}' before backup: {err}",
                target_path.display()
            ));
        }
    };

    if meta.file_type().is_dir() {
        return Err(format!(
            "Cannot back up '{}': path is a directory",
            target_path.display()
        ));
    }

    let bytes = meta.len();
    if bytes > MAX_BACKUP_FILE_BYTES {
        tracing::debug!(
            chat_id = %chat_id,
            path = %target_path.display(),
            bytes = bytes,
            limit = MAX_BACKUP_FILE_BYTES,
            "Skipping rewind backup for oversized file"
        );
        return Ok(BackupCapture::Skipped);
    }

    let chat_dir = backups_root.join(chat_id);
    tokio::fs::create_dir_all(&chat_dir).await.map_err(|e| {
        format!("Failed to create backup directory '{}': {e}", chat_dir.display())
    })?;

    let filename = format!("{}.bin", Uuid::new_v4());
    let dest = chat_dir.join(&filename);
    tokio::fs::copy(target_path, &dest).await.map_err(|e| {
        format!(
            "Failed to copy '{}' to backup '{}': {e}",
            target_path.display(),
            dest.display()
        )
    })?;

    Ok(BackupCapture::Captured {
        existed: true,
        backup_file: Some(filename),
        bytes,
    })
}

/// Restores a single file from its backup entry (or deletes it if `existed == false`).
pub async fn restore_backup_entry(
    backups_root: &Path,
    chat_id: &str,
    file_path: &Path,
    existed: bool,
    backup_file: Option<&str>,
    stop_root: Option<&Path>,
) -> Result<(), String> {
    if !existed {
        match tokio::fs::symlink_metadata(file_path).await {
            Ok(meta) => {
                if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                    let owned = file_path.to_path_buf();
                    tokio::task::spawn_blocking(move || remove_dir_all_force(&owned))
                        .await
                        .map_err(|e| format!("Backup cleanup join error: {e}"))??;
                } else {
                    clear_readonly(file_path, &meta).await;
                    if let Err(err) = tokio::fs::remove_file(file_path).await {
                        if err.kind() != ErrorKind::NotFound {
                            return Err(format!(
                                "Failed to remove '{}' during rewind: {err}",
                                file_path.display()
                            ));
                        }
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(format!(
                    "Failed to inspect '{}' during rewind: {err}",
                    file_path.display()
                ));
            }
        }

        if let Some(root) = stop_root {
            let owned_path = file_path.to_path_buf();
            let owned_root = root.to_path_buf();
            let _ = tokio::task::spawn_blocking(move || {
                remove_empty_parent_dirs(&owned_path, &owned_root);
            })
            .await;
        }
        return Ok(());
    }

    let filename = backup_file.ok_or_else(|| {
        format!(
            "Missing backup payload for existing file '{}'",
            file_path.display()
        )
    })?;
    let src = backups_root.join(chat_id).join(filename);
    let bytes = match tokio::fs::read(&src).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            tracing::warn!(
                chat_id = %chat_id,
                backup = %src.display(),
                target = %file_path.display(),
                "Backup blob missing on disk during rewind; skipping file restore"
            );
            return Ok(());
        }
        Err(err) => {
            return Err(format!(
                "Failed to read backup file '{}' for '{}': {err}",
                src.display(),
                file_path.display()
            ));
        }
    };

    if let Ok(meta) = tokio::fs::symlink_metadata(file_path).await {
        if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
            let owned = file_path.to_path_buf();
            tokio::task::spawn_blocking(move || remove_dir_all_force(&owned))
                .await
                .map_err(|e| format!("Backup dir replace join error: {e}"))??;
        } else {
            clear_readonly(file_path, &meta).await;
        }
    }

    let parent = file_path
        .parent()
        .ok_or_else(|| format!("Invalid restore path '{}'", file_path.display()))?;
    if !parent.as_os_str().is_empty() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            format!(
                "Failed to create parent dirs for '{}': {e}",
                file_path.display()
            )
        })?;
    }

    let temp_path = parent.join(format!(".harness_restore_{}", Uuid::new_v4()));
    if let Err(err) = tokio::fs::write(&temp_path, &bytes).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(format!(
            "Failed writing temp restore file for '{}': {err}",
            file_path.display()
        ));
    }

    if let Err(err) = tokio::fs::rename(&temp_path, file_path).await {
        let _ = tokio::fs::remove_file(&temp_path).await;
        return Err(format!(
            "Failed restoring '{}': {err}",
            file_path.display()
        ));
    }

    Ok(())
}

/// Removes specific backup blob files after a successful rewind transaction.
pub async fn delete_backup_files(backups_root: &Path, chat_id: &str, files: &[String]) {
    let chat_dir = backups_root.join(chat_id);
    for name in files {
        let _ = tokio::fs::remove_file(chat_dir.join(name)).await;
    }
}

/// Removes the entire per-chat backup blob directory when a chat is deleted.
pub async fn delete_chat_backup_dir(backups_root: &Path, chat_id: &str) {
    let chat_dir = backups_root.join(chat_id);
    if !chat_dir.exists() {
        return;
    }
    let _ = tokio::task::spawn_blocking(move || remove_dir_all_force(&chat_dir)).await;
}

fn canonicalize_longest_prefix(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }

    let mut suffix: Vec<OsString> = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        cur = parent;
    }

    path.to_path_buf()
}

#[allow(clippy::permissions_set_readonly_false)]
async fn clear_readonly(path: &Path, meta: &std::fs::Metadata) {
    if meta.permissions().readonly() {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = tokio::fs::set_permissions(path, perms).await;
    }
}
