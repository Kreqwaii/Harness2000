use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use ignore::WalkBuilder;
use rayon::prelude::*;

use crate::db::{CacheDb, FileIndexEntry};
use crate::logger;
use crate::model::{self, SyncStats};
use crate::parser;

const UPSERT_CHUNK_SIZE: usize = 250;
const PARSE_BATCH_SIZE: usize = 1000;
const BINARY_SNIFF_BYTES: usize = 8192;

struct DiskFile {
    rel_path: String,
    abs_path: PathBuf,
    size_bytes: u64,
    mtime_secs: i64,
}

struct CandidateFile {
    disk: DiskFile,
    prev_hash: Option<String>,
}

enum CandidateOutcome {
    Upsert {
        entry: FileIndexEntry,
        is_new: bool,
        hash_changed: bool,
    },
    Skipped {
        rel_path: String,
        was_in_db: bool,
    },
}

pub fn sync_repo(db: &mut CacheDb, force_rebuild: bool) -> Result<SyncStats, String> {
    let started = Instant::now();
    let root = db.repo_root().to_path_buf();

    if !root.exists() {
        return Err(format!("Repository root does not exist: {}", root.display()));
    }

    let mut disk_files: Vec<DiskFile> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut skipped = 0usize;

    let walker = WalkBuilder::new(&root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .follow_links(false)
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                let name = entry.file_name().to_string_lossy();
                return !is_noise_dir(&name);
            }
            true
        })
        .build();

    for result in walker {
        let entry = match result {
            Ok(e) => e,
            Err(err) => {
                logger::log_warn(&format!("Walk error in '{}': {}", root.display(), err));
                skipped += 1;
                continue;
            }
        };

        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }

        let file_name = entry.file_name().to_string_lossy();
        if is_noise_file(&file_name) {
            skipped += 1;
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(err) => {
                logger::log_warn(&format!(
                    "Skipping '{}' (metadata error: {})",
                    entry.path().display(),
                    err
                ));
                skipped += 1;
                continue;
            }
        };

        let size_bytes = meta.len();
        if size_bytes == 0 || size_bytes > model::MAX_FILE_BYTES {
            skipped += 1;
            continue;
        }

        let Some(rel_path) = rel_path_from_root(&root, entry.path()) else {
            skipped += 1;
            continue;
        };

        if !seen_paths.insert(rel_path.clone()) {
            continue;
        }

        let mtime_secs = metadata_mtime_secs(&meta);
        disk_files.push(DiskFile {
            rel_path,
            abs_path: entry.into_path(),
            size_bytes,
            mtime_secs,
        });
    }

    let existing_meta = db.load_file_meta_map()?;

    let removed_paths: Vec<String> = existing_meta
        .keys()
        .filter(|path| !seen_paths.contains(path.as_str()))
        .cloned()
        .collect();
    let mut removed = db.delete_files_by_paths(&removed_paths)?;

    let mut unchanged = 0usize;
    let mut candidates: Vec<CandidateFile> = Vec::new();

    for disk in disk_files {
        if let Some((_, old_size, old_mtime, old_hash)) = existing_meta.get(&disk.rel_path) {
            if !force_rebuild && *old_size == disk.size_bytes && *old_mtime == disk.mtime_secs {
                unchanged += 1;
                continue;
            }
            candidates.push(CandidateFile {
                disk,
                prev_hash: Some(old_hash.clone()),
            });
        } else {
            candidates.push(CandidateFile {
                disk,
                prev_hash: None,
            });
        }
    }

    candidates.sort_by(|a, b| a.disk.rel_path.cmp(&b.disk.rel_path));

    let mut added = 0usize;
    let mut modified = 0usize;
    let mut upserted_any = false;
    let mut late_removed_paths: Vec<String> = Vec::new();

    for batch in candidates.chunks(PARSE_BATCH_SIZE) {
        let outcomes: Vec<CandidateOutcome> = batch.par_iter().map(process_candidate).collect();

        let mut to_upsert: Vec<FileIndexEntry> = Vec::with_capacity(outcomes.len());
        for outcome in outcomes {
            match outcome {
                CandidateOutcome::Upsert {
                    entry,
                    is_new,
                    hash_changed,
                } => {
                    if is_new {
                        added += 1;
                    } else if hash_changed {
                        modified += 1;
                    } else {
                        unchanged += 1;
                    }
                    to_upsert.push(entry);
                }
                CandidateOutcome::Skipped {
                    rel_path,
                    was_in_db,
                } => {
                    skipped += 1;
                    if was_in_db {
                        late_removed_paths.push(rel_path);
                    }
                }
            }
        }

        if !to_upsert.is_empty() {
            upserted_any = true;
            for chunk in to_upsert.chunks(UPSERT_CHUNK_SIZE) {
                db.upsert_file_batch(chunk)?;
            }
        }
    }

    if !late_removed_paths.is_empty() {
        removed += db.delete_files_by_paths(&late_removed_paths)?;
    }

    if added > 0 || modified > 0 || removed > 0 || force_rebuild || upserted_any {
        crate::graph::rebuild_graph_metrics(db)?;
    }

    db.set_last_sync()?;

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let stats = SyncStats {
        total_files: unchanged + added + modified,
        added,
        modified,
        removed,
        unchanged,
        skipped,
        duration_ms,
    };

    logger::log_info(&format!(
        "Synced '{}' in {} ms: total={} added={} modified={} removed={} unchanged={} skipped={} (force={})",
        root.display(),
        stats.duration_ms,
        stats.total_files,
        stats.added,
        stats.modified,
        stats.removed,
        stats.unchanged,
        stats.skipped,
        force_rebuild,
    ));

    Ok(stats)
}

fn process_candidate(cand: &CandidateFile) -> CandidateOutcome {
    let bytes = match fs::read(&cand.disk.abs_path) {
        Ok(b) => b,
        Err(err) => {
            logger::log_warn(&format!(
                "Skipping '{}' (read error: {})",
                cand.disk.rel_path, err
            ));
            return CandidateOutcome::Skipped {
                rel_path: cand.disk.rel_path.clone(),
                was_in_db: cand.prev_hash.is_some(),
            };
        }
    };

    let actual_size = bytes.len() as u64;
    if actual_size == 0 || actual_size > model::MAX_FILE_BYTES || is_binary_bytes(&bytes) {
        return CandidateOutcome::Skipped {
            rel_path: cand.disk.rel_path.clone(),
            was_in_db: cand.prev_hash.is_some(),
        };
    }

    let hash = blake3::hash(&bytes).to_hex().to_string();
    let is_new = cand.prev_hash.is_none();
    let hash_changed = cand.prev_hash.as_deref().is_some_and(|old| old != hash);

    let content = String::from_utf8_lossy(&bytes).into_owned();
    let parsed = parser::parse_file(&cand.disk.rel_path, &content);

    let entry = FileIndexEntry {
        path: cand.disk.rel_path.clone(),
        size_bytes: actual_size,
        mtime_secs: cand.disk.mtime_secs,
        hash,
        content,
        parsed,
    };

    CandidateOutcome::Upsert {
        entry,
        is_new,
        hash_changed,
    }
}

fn is_binary_bytes(bytes: &[u8]) -> bool {
    let sniff_len = bytes.len().min(BINARY_SNIFF_BYTES);
    bytes[..sniff_len].contains(&0u8)
}

fn is_noise_dir(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        ".git"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | "out"
            | "obj"
            | "bin"
            | ".next"
            | ".nuxt"
            | ".svelte-kit"
            | "__pycache__"
            | ".venv"
            | "venv"
            | ".pytest_cache"
            | ".mypy_cache"
            | ".ruff_cache"
            | ".cargo"
            | "vendor"
            | ".idea"
            | ".vscode"
            | "coverage"
            | ".turbo"
            | ".cache"
            | "pods"
            | "deriveddata"
    ) || lower.starts_with("target_")
}

fn is_noise_file(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "cargo.lock"
            | "package-lock.json"
            | "pnpm-lock.yaml"
            | "yarn.lock"
            | "bun.lock"
            | "bun.lockb"
            | "poetry.lock"
            | "composer.lock"
            | "gemfile.lock"
            | "applogs.txt"
            | "testlogs.txt"
    ) {
        return true;
    }

    if lower.ends_with(".min.js") || lower.ends_with(".min.css") {
        return true;
    }

    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };

    matches!(
        ext,
        "map"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "ico"
            | "svg"
            | "bmp"
            | "pdf"
            | "zip"
            | "tar"
            | "gz"
            | "7z"
            | "rar"
            | "exe"
            | "dll"
            | "pdb"
            | "so"
            | "dylib"
            | "a"
            | "lib"
            | "o"
            | "obj"
            | "wasm"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "mp3"
            | "mp4"
            | "wav"
            | "ogg"
            | "webm"
            | "mov"
            | "avi"
            | "db"
            | "db-wal"
            | "db-shm"
            | "sqlite"
            | "sqlite3"
            | "bin"
            | "dat"
            | "pyc"
            | "class"
            | "jar"
            | "nupkg"
    )
}

fn strip_windows_verbatim(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn rel_path_from_root(root: &Path, entry_path: &Path) -> Option<String> {
    let rel = if let Ok(p) = entry_path.strip_prefix(root) {
        p.to_path_buf()
    } else {
        let clean_entry = strip_windows_verbatim(entry_path);
        let clean_root = strip_windows_verbatim(root);
        clean_entry.strip_prefix(&clean_root).ok()?.to_path_buf()
    };

    let raw = rel.to_string_lossy().replace('\\', "/");
    let mut s = raw.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    let trimmed = s.trim_start_matches('/');
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn metadata_mtime_secs(meta: &fs::Metadata) -> i64 {
    match meta.modified() {
        Ok(modified) => match modified.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
            Err(e) => {
                let secs = e.duration().as_secs();
                -(i64::try_from(secs).unwrap_or(i64::MAX))
            }
        },
        Err(_) => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_noise_dirs_and_files() {
        assert!(is_noise_dir(".git"));
        assert!(is_noise_dir("node_modules"));
        assert!(is_noise_dir("Pods"));
        assert!(is_noise_dir("DerivedData"));
        assert!(is_noise_dir("target_stage"));
        assert!(!is_noise_dir("src"));

        assert!(is_noise_file("Cargo.lock"));
        assert!(is_noise_file("bundle.min.js"));
        assert!(is_noise_file("styles.min.css"));
        assert!(is_noise_file("cache.db-wal"));
        assert!(is_noise_file("TestLogs.txt"));
        assert!(!is_noise_file("main.rs"));
    }

    #[test]
    fn detects_binary_nul_bytes_within_sniff_window() {
        assert!(!is_binary_bytes(b"fn main() { println!(\"hello\"); }\n"));
        assert!(is_binary_bytes(b"abc\x00def"));

        let mut large = vec![b'a'; BINARY_SNIFF_BYTES + 16];
        large[BINARY_SNIFF_BYTES + 5] = 0;
        assert!(!is_binary_bytes(&large));
    }
}
