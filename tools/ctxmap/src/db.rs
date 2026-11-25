use crate::logger;
use crate::model::{
    FileRecord, ImportRecord, Language, NoteRecord, ParseOutput, SymbolKind, SymbolRecord,
    SCHEMA_VERSION,
};
use chrono::Local;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

const ROOT_MARKERS: &[&str] = &[
    ".git",
    "Cargo.toml",
    "package.json",
    "CMakeLists.txt",
    "pyproject.toml",
    "go.mod",
];

#[derive(Debug, Clone)]
pub struct FileIndexEntry {
    pub path: String,
    pub size_bytes: u64,
    pub mtime_secs: i64,
    pub hash: String,
    pub content: String,
    pub parsed: ParseOutput,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedRepoInfo {
    pub db_path: PathBuf,
    pub repo_root: String,
    pub db_size_bytes: u64,
    pub file_count: usize,
    pub symbol_count: usize,
    pub note_count: usize,
    pub last_sync_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefRecord {
    pub from_file_id: i64,
    pub from_path: String,
    pub from_symbol: Option<String>,
    pub target_name: String,
    pub line: u32,
}

#[derive(Debug, Clone, Default)]
pub struct StatusDbCounts {
    pub files: usize,
    pub total_lines: u64,
    pub symbols: usize,
    pub imports: usize,
    pub resolved_imports: usize,
    pub refs: usize,
    pub lang_counts: Vec<(Language, usize)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsSymbolHit {
    pub symbol_id: i64,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsFileHit {
    pub file_id: i64,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FtsNoteHit {
    pub note_id: i64,
    pub score: f64,
}

pub fn cache_dir() -> PathBuf {
    logger::default_app_data_dir().join("cache")
}

pub fn resolve_repo_root(path: &Path) -> Result<PathBuf, String> {
    let target = if path.as_os_str().is_empty() || path == Path::new(".") {
        std::env::current_dir().map_err(|e| format!("Failed to get current directory: {}", e))?
    } else {
        path.to_path_buf()
    };

    let canon = canonicalize_clean(&target)?;
    let start_dir = if canon.is_file() {
        canon
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| canon.clone())
    } else {
        canon.clone()
    };

    if ROOT_MARKERS.iter().any(|m| start_dir.join(m).exists()) {
        return Ok(start_dir);
    }

    let mut cur = start_dir.parent();
    for _ in 0..6 {
        let Some(dir) = cur else {
            break;
        };
        if dir.join(".git").exists() {
            return Ok(dir.to_path_buf());
        }
        cur = dir.parent();
    }

    Ok(canon)
}

pub fn repo_db_path(repo_root: &Path) -> PathBuf {
    let clean = canonical_or_normalized_path(repo_root);
    let folder = sanitize_folder_name(&clean);
    let key = clean.to_string_lossy();
    let hash = blake3::hash(key.as_bytes()).to_hex();
    let short_hash = &hash.as_str()[..12];
    cache_dir().join(format!("{}_{}.db", folder, short_hash))
}

pub struct CacheDb {
    conn: Connection,
    db_path: PathBuf,
    repo_root: PathBuf,
}

impl CacheDb {
    pub fn open(repo_root: &Path) -> Result<Self, String> {
        let canonical_root = canonical_or_normalized_path(repo_root);
        let db_path = repo_db_path(&canonical_root);

        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Failed to create cache directory '{}': {}",
                    parent.display(),
                    e
                )
            })?;
        }

        let mut conn = Connection::open(&db_path)
            .map_err(|e| format!("Failed to open SQLite cache '{}': {}", db_path.display(), e))?;

        apply_pragmas(&conn)?;
        ensure_schema(&mut conn, &canonical_root)?;

        Ok(Self {
            conn,
            db_path,
            repo_root: canonical_root,
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn set_last_sync(&self) -> Result<(), String> {
        let now = Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string();
        self.conn
            .execute(
                "INSERT INTO meta (key, value) VALUES ('last_sync_at', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![now],
            )
            .map_err(|e| format!("Failed to update last_sync_at: {}", e))?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("Failed to query meta '{}': {}", key, e))
    }

    pub fn load_file_meta_map(&self) -> Result<HashMap<String, (i64, u64, i64, String)>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT path, id, size_bytes, mtime_secs, hash FROM files")
            .map_err(|e| format!("Failed to prepare load_file_meta_map: {}", e))?;

        let rows = stmt
            .query_map([], |row| {
                let path: String = row.get(0)?;
                let id: i64 = row.get(1)?;
                let size_bytes: i64 = row.get(2)?;
                let mtime_secs: i64 = row.get(3)?;
                let hash: String = row.get(4)?;
                Ok((path, (id, size_bytes.max(0) as u64, mtime_secs, hash)))
            })
            .map_err(|e| format!("Failed to query file meta map: {}", e))?;

        let mut map = HashMap::new();
        for row in rows {
            let (path, meta) = row.map_err(|e| format!("Failed to read file meta row: {}", e))?;
            map.insert(path, meta);
        }
        Ok(map)
    }

    pub fn upsert_file_batch(&mut self, batch: &[FileIndexEntry]) -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }

        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("Failed to start upsert transaction: {}", e))?;

        {
            let mut stmt_find_file = tx
                .prepare("SELECT id FROM files WHERE path = ?1")
                .map_err(|e| format!("Failed to prepare find_file: {}", e))?;
            let mut stmt_del_fts_symbols = tx
                .prepare("DELETE FROM fts_symbols WHERE rowid IN (SELECT id FROM symbols WHERE file_id = ?1)")
                .map_err(|e| format!("Failed to prepare del_fts_symbols: {}", e))?;
            let mut stmt_del_fts_files = tx
                .prepare("DELETE FROM fts_files WHERE rowid = ?1")
                .map_err(|e| format!("Failed to prepare del_fts_files: {}", e))?;
            let mut stmt_del_symbols = tx
                .prepare("DELETE FROM symbols WHERE file_id = ?1")
                .map_err(|e| format!("Failed to prepare del_symbols: {}", e))?;
            let mut stmt_del_imports = tx
                .prepare("DELETE FROM imports WHERE from_file_id = ?1")
                .map_err(|e| format!("Failed to prepare del_imports: {}", e))?;
            let mut stmt_del_refs = tx
                .prepare("DELETE FROM refs WHERE from_file_id = ?1")
                .map_err(|e| format!("Failed to prepare del_refs: {}", e))?;
            let mut stmt_del_content = tx
                .prepare("DELETE FROM file_content WHERE file_id = ?1")
                .map_err(|e| format!("Failed to prepare del_content: {}", e))?;

            let mut stmt_upsert_file = tx
                .prepare(
                    "INSERT INTO files (
                        path, language, size_bytes, mtime_secs, hash,
                        line_count, module_doc, is_entry_point, rank
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0.0)
                     ON CONFLICT(path) DO UPDATE SET
                        language = excluded.language,
                        size_bytes = excluded.size_bytes,
                        mtime_secs = excluded.mtime_secs,
                        hash = excluded.hash,
                        line_count = excluded.line_count,
                        module_doc = excluded.module_doc,
                        is_entry_point = excluded.is_entry_point
                     RETURNING id",
                )
                .map_err(|e| format!("Failed to prepare upsert_file: {}", e))?;

            let mut stmt_insert_symbol = tx
                .prepare(
                    "INSERT INTO symbols (
                        file_id, name, qualified_name, kind, parent,
                        signature, doc, start_line, end_line, is_public
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                     RETURNING id",
                )
                .map_err(|e| format!("Failed to prepare insert_symbol: {}", e))?;

            let mut stmt_insert_fts_symbol = tx
                .prepare(
                    "INSERT INTO fts_symbols (rowid, name, qualified_name, signature, doc)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| format!("Failed to prepare insert_fts_symbol: {}", e))?;

            let mut stmt_insert_import = tx
                .prepare(
                    "INSERT INTO imports (from_file_id, raw_target, resolved_file_id, line)
                     VALUES (?1, ?2, NULL, ?3)",
                )
                .map_err(|e| format!("Failed to prepare insert_import: {}", e))?;

            let mut stmt_insert_ref = tx
                .prepare(
                    "INSERT INTO refs (from_file_id, from_symbol, target_name, line)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| format!("Failed to prepare insert_ref: {}", e))?;

            let mut stmt_insert_content = tx
                .prepare("INSERT INTO file_content (file_id, content) VALUES (?1, ?2)")
                .map_err(|e| format!("Failed to prepare insert_content: {}", e))?;

            let mut stmt_insert_fts_file = tx
                .prepare(
                    "INSERT INTO fts_files (rowid, path, module_doc, content)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .map_err(|e| format!("Failed to prepare insert_fts_file: {}", e))?;

            for entry in batch {
                let existing_id: Option<i64> = stmt_find_file
                    .query_row(params![entry.path], |row| row.get(0))
                    .optional()
                    .map_err(|e| format!("Failed to check existing file '{}': {}", entry.path, e))?;

                if let Some(old_id) = existing_id {
                    stmt_del_fts_symbols
                        .execute(params![old_id])
                        .map_err(|e| format!("Failed to delete fts_symbols: {}", e))?;
                    stmt_del_fts_files
                        .execute(params![old_id])
                        .map_err(|e| format!("Failed to delete fts_files: {}", e))?;
                    stmt_del_symbols
                        .execute(params![old_id])
                        .map_err(|e| format!("Failed to delete symbols: {}", e))?;
                    stmt_del_imports
                        .execute(params![old_id])
                        .map_err(|e| format!("Failed to delete imports: {}", e))?;
                    stmt_del_refs
                        .execute(params![old_id])
                        .map_err(|e| format!("Failed to delete refs: {}", e))?;
                    stmt_del_content
                        .execute(params![old_id])
                        .map_err(|e| format!("Failed to delete file_content: {}", e))?;
                }

                let size_i64 = i64::try_from(entry.size_bytes).unwrap_or(i64::MAX);
                let line_count_i64 = i64::from(entry.parsed.line_count);
                let entry_point_i64 = if entry.parsed.is_entry_point { 1i64 } else { 0i64 };

                let file_id: i64 = stmt_upsert_file
                    .query_row(
                        params![
                            entry.path,
                            entry.parsed.language.as_str(),
                            size_i64,
                            entry.mtime_secs,
                            entry.hash,
                            line_count_i64,
                            entry.parsed.module_doc,
                            entry_point_i64
                        ],
                        |row| row.get(0),
                    )
                    .map_err(|e| format!("Failed to upsert file '{}': {}", entry.path, e))?;

                for sym in &entry.parsed.symbols {
                    let is_pub_i64 = if sym.is_public { 1i64 } else { 0i64 };
                    let sym_id: i64 = stmt_insert_symbol
                        .query_row(
                            params![
                                file_id,
                                sym.name,
                                sym.qualified_name,
                                sym.kind.as_str(),
                                sym.parent,
                                sym.signature,
                                sym.doc,
                                i64::from(sym.start_line),
                                i64::from(sym.end_line),
                                is_pub_i64
                            ],
                            |row| row.get(0),
                        )
                        .map_err(|e| {
                            format!("Failed to insert symbol '{}': {}", sym.qualified_name, e)
                        })?;

                    stmt_insert_fts_symbol
                        .execute(params![
                            sym_id,
                            sym.name,
                            sym.qualified_name,
                            sym.signature,
                            sym.doc.as_deref().unwrap_or("")
                        ])
                        .map_err(|e| format!("Failed to insert fts_symbol: {}", e))?;
                }

                for imp in &entry.parsed.imports {
                    stmt_insert_import
                        .execute(params![file_id, imp.raw_target, i64::from(imp.line)])
                        .map_err(|e| format!("Failed to insert import: {}", e))?;
                }

                for r in &entry.parsed.refs {
                    stmt_insert_ref
                        .execute(params![
                            file_id,
                            r.from_symbol,
                            r.target_name,
                            i64::from(r.line)
                        ])
                        .map_err(|e| format!("Failed to insert ref: {}", e))?;
                }

                stmt_insert_content
                    .execute(params![file_id, entry.content])
                    .map_err(|e| format!("Failed to insert file_content: {}", e))?;

                stmt_insert_fts_file
                    .execute(params![
                        file_id,
                        entry.path,
                        entry.parsed.module_doc.as_deref().unwrap_or(""),
                        entry.content
                    ])
                    .map_err(|e| format!("Failed to insert fts_file: {}", e))?;
            }
        }

        tx.commit()
            .map_err(|e| format!("Failed to commit upsert transaction: {}", e))?;
        Ok(())
    }

    pub fn delete_files_by_paths(&mut self, paths: &[String]) -> Result<usize, String> {
        if paths.is_empty() {
            return Ok(0);
        }

        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("Failed to start delete transaction: {}", e))?;

        let mut deleted = 0usize;
        {
            let mut stmt_find = tx
                .prepare("SELECT id FROM files WHERE path = ?1")
                .map_err(|e| format!("Failed to prepare find file for delete: {}", e))?;
            let mut stmt_del_fts_symbols = tx
                .prepare("DELETE FROM fts_symbols WHERE rowid IN (SELECT id FROM symbols WHERE file_id = ?1)")
                .map_err(|e| format!("Failed to prepare delete fts_symbols: {}", e))?;
            let mut stmt_del_fts_files = tx
                .prepare("DELETE FROM fts_files WHERE rowid = ?1")
                .map_err(|e| format!("Failed to prepare delete fts_files: {}", e))?;
            let mut stmt_del_file = tx
                .prepare("DELETE FROM files WHERE id = ?1")
                .map_err(|e| format!("Failed to prepare delete file: {}", e))?;

            for path in paths {
                let file_id: Option<i64> = stmt_find
                    .query_row(params![path], |row| row.get(0))
                    .optional()
                    .map_err(|e| format!("Failed to look up file '{}': {}", path, e))?;

                if let Some(id) = file_id {
                    stmt_del_fts_symbols
                        .execute(params![id])
                        .map_err(|e| format!("Failed to delete fts_symbols: {}", e))?;
                    stmt_del_fts_files
                        .execute(params![id])
                        .map_err(|e| format!("Failed to delete fts_files: {}", e))?;
                    let n = stmt_del_file
                        .execute(params![id])
                        .map_err(|e| format!("Failed to delete file '{}': {}", path, e))?;
                    deleted += n;
                }
            }
        }

        tx.commit()
            .map_err(|e| format!("Failed to commit delete transaction: {}", e))?;
        Ok(deleted)
    }

    pub fn update_resolved_imports(&mut self, updates: &[(i64, Option<i64>)]) -> Result<(), String> {
        if updates.is_empty() {
            return Ok(());
        }

        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("Failed to start update_resolved_imports tx: {}", e))?;
        {
            let mut stmt = tx
                .prepare("UPDATE imports SET resolved_file_id = ?2 WHERE id = ?1")
                .map_err(|e| format!("Failed to prepare update_resolved_imports: {}", e))?;
            for &(import_id, resolved_id) in updates {
                stmt.execute(params![import_id, resolved_id])
                    .map_err(|e| format!("Failed to update import {}: {}", import_id, e))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("Failed to commit update_resolved_imports: {}", e))?;
        Ok(())
    }

    pub fn list_raw_imports(&self) -> Result<Vec<(i64, i64, String, String, u32)>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.id, i.from_file_id, f.path, i.raw_target, i.line
                 FROM imports i
                 JOIN files f ON f.id = i.from_file_id
                 ORDER BY i.from_file_id ASC, i.line ASC, i.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_raw_imports: {}", e))?;

        let rows = stmt
            .query_map([], |row| {
                let id: i64 = row.get(0)?;
                let from_file_id: i64 = row.get(1)?;
                let from_path: String = row.get(2)?;
                let raw_target: String = row.get(3)?;
                let line: i64 = row.get(4)?;
                Ok((
                    id,
                    from_file_id,
                    from_path,
                    raw_target,
                    line.clamp(0, u32::MAX as i64) as u32,
                ))
            })
            .map_err(|e| format!("Failed to query list_raw_imports: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read list_raw_imports row: {}", e))
    }

    pub fn update_file_ranks(&mut self, ranks: &[(i64, f64)]) -> Result<(), String> {
        if ranks.is_empty() {
            return Ok(());
        }

        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("Failed to start update_file_ranks tx: {}", e))?;
        {
            let mut stmt = tx
                .prepare("UPDATE files SET rank = ?2 WHERE id = ?1")
                .map_err(|e| format!("Failed to prepare update_file_ranks: {}", e))?;
            for &(file_id, rank) in ranks {
                stmt.execute(params![file_id, rank])
                    .map_err(|e| format!("Failed to update rank for file {}: {}", file_id, e))?;
            }
        }
        tx.commit()
            .map_err(|e| format!("Failed to commit update_file_ranks: {}", e))?;
        Ok(())
    }

    pub fn list_files(&self) -> Result<Vec<FileRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT id, path, language, size_bytes, mtime_secs, hash,
                        line_count, module_doc, is_entry_point, rank
                 FROM files
                 ORDER BY rank DESC, path ASC",
            )
            .map_err(|e| format!("Failed to prepare list_files: {}", e))?;

        let rows = stmt
            .query_map([], row_to_file_record)
            .map_err(|e| format!("Failed to query list_files: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read file row: {}", e))
    }

    pub fn status_counts(&self) -> Result<StatusDbCounts, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT language, COUNT(*), COALESCE(SUM(line_count), 0) FROM files GROUP BY language")
            .map_err(|e| format!("Failed to prepare status file counts: {}", e))?;

        let rows = stmt
            .query_map([], |row| {
                let lang_str: String = row.get(0)?;
                let cnt: i64 = row.get(1)?;
                let lines: i64 = row.get(2)?;
                Ok((lang_str, cnt, lines))
            })
            .map_err(|e| format!("Failed to query status file counts: {}", e))?;

        let mut files = 0usize;
        let mut total_lines = 0u64;
        let mut lang_map: HashMap<Language, usize> = HashMap::new();
        for row in rows {
            let (lang_str, cnt, lines) =
                row.map_err(|e| format!("Failed to read status file count row: {}", e))?;
            let cnt_u = cnt.max(0) as usize;
            let lines_u = lines.max(0) as u64;
            files += cnt_u;
            total_lines += lines_u;
            *lang_map
                .entry(Language::from_str_name(&lang_str))
                .or_insert(0) += cnt_u;
        }
        let mut lang_counts: Vec<(Language, usize)> = lang_map.into_iter().collect();
        lang_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.as_str().cmp(b.0.as_str())));

        let symbols: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM symbols", [], |row| row.get(0))
            .map_err(|e| format!("Failed to count symbols: {}", e))?;

        let (imports, resolved_imports): (i64, i64) = self
            .conn
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN resolved_file_id IS NOT NULL THEN 1 ELSE 0 END), 0) FROM imports",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(|e| format!("Failed to count imports: {}", e))?;

        let refs: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM refs", [], |row| row.get(0))
            .map_err(|e| format!("Failed to count refs: {}", e))?;

        Ok(StatusDbCounts {
            files,
            total_lines,
            symbols: symbols.max(0) as usize,
            imports: imports.max(0) as usize,
            resolved_imports: resolved_imports.max(0) as usize,
            refs: refs.max(0) as usize,
            lang_counts,
        })
    }

    pub fn get_file_by_id(&self, id: i64) -> Result<Option<FileRecord>, String> {
        self.conn
            .query_row(
                "SELECT id, path, language, size_bytes, mtime_secs, hash,
                        line_count, module_doc, is_entry_point, rank
                 FROM files
                 WHERE id = ?1",
                params![id],
                row_to_file_record,
            )
            .optional()
            .map_err(|e| format!("Failed to get file {}: {}", id, e))
    }

    pub fn get_file_by_path(&self, path: &str) -> Result<Option<FileRecord>, String> {
        if let Some(found) = self
            .conn
            .query_row(
                "SELECT id, path, language, size_bytes, mtime_secs, hash,
                        line_count, module_doc, is_entry_point, rank
                 FROM files
                 WHERE path = ?1",
                params![path],
                row_to_file_record,
            )
            .optional()
            .map_err(|e| format!("Failed to get file '{}': {}", path, e))?
        {
            return Ok(Some(found));
        }

        let normalized = normalize_rel_path(path);
        if normalized != path {
            return self
                .conn
                .query_row(
                    "SELECT id, path, language, size_bytes, mtime_secs, hash,
                            line_count, module_doc, is_entry_point, rank
                     FROM files
                     WHERE path = ?1",
                    params![normalized],
                    row_to_file_record,
                )
                .optional()
                .map_err(|e| format!("Failed to get file '{}': {}", path, e));
        }

        Ok(None)
    }

    pub fn list_symbols(&self) -> Result<Vec<SymbolRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.file_id, f.path, s.name, s.qualified_name, s.kind,
                        s.parent, s.signature, s.doc, s.start_line, s.end_line, s.is_public
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 ORDER BY f.path ASC, s.start_line ASC, s.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_symbols: {}", e))?;

        let rows = stmt
            .query_map([], row_to_symbol_record)
            .map_err(|e| format!("Failed to query list_symbols: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read symbol row: {}", e))
    }

    pub fn list_symbols_for_file(&self, file_id: i64) -> Result<Vec<SymbolRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.file_id, f.path, s.name, s.qualified_name, s.kind,
                        s.parent, s.signature, s.doc, s.start_line, s.end_line, s.is_public
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 WHERE s.file_id = ?1
                 ORDER BY s.start_line ASC, s.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_symbols_for_file: {}", e))?;

        let rows = stmt
            .query_map(params![file_id], row_to_symbol_record)
            .map_err(|e| format!("Failed to query list_symbols_for_file: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read symbol row: {}", e))
    }

    pub fn get_symbol_by_id(&self, id: i64) -> Result<Option<SymbolRecord>, String> {
        self.conn
            .query_row(
                "SELECT s.id, s.file_id, f.path, s.name, s.qualified_name, s.kind,
                        s.parent, s.signature, s.doc, s.start_line, s.end_line, s.is_public
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 WHERE s.id = ?1",
                params![id],
                row_to_symbol_record,
            )
            .optional()
            .map_err(|e| format!("Failed to get symbol {}: {}", id, e))
    }

    pub fn find_symbols_by_name(&self, name: &str) -> Result<Vec<SymbolRecord>, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        let escaped = escape_like(trimmed);
        let suffix_colon = format!("%::{}", escaped);
        let suffix_dot = format!("%.{}", escaped);

        let mut stmt = self
            .conn
            .prepare(
                "SELECT s.id, s.file_id, f.path, s.name, s.qualified_name, s.kind,
                        s.parent, s.signature, s.doc, s.start_line, s.end_line, s.is_public
                 FROM symbols s
                 JOIN files f ON f.id = s.file_id
                 WHERE s.name = ?1 COLLATE NOCASE
                    OR s.qualified_name = ?1 COLLATE NOCASE
                    OR LOWER(s.qualified_name) LIKE LOWER(?2) ESCAPE '\\'
                    OR LOWER(s.qualified_name) LIKE LOWER(?3) ESCAPE '\\'
                 ORDER BY
                    CASE
                        WHEN s.qualified_name = ?1 COLLATE NOCASE THEN 0
                        WHEN s.name = ?1 COLLATE NOCASE THEN 1
                        ELSE 2
                    END ASC,
                    s.is_public DESC,
                    f.rank DESC,
                    f.path ASC,
                    s.start_line ASC",
            )
            .map_err(|e| format!("Failed to prepare find_symbols_by_name: {}", e))?;

        let rows = stmt
            .query_map(
                params![trimmed, suffix_colon, suffix_dot],
                row_to_symbol_record,
            )
            .map_err(|e| format!("Failed to query find_symbols_by_name: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read find_symbols_by_name row: {}", e))
    }

    pub fn list_imports(&self) -> Result<Vec<ImportRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.from_file_id, f1.path, i.raw_target, i.resolved_file_id, f2.path, i.line
                 FROM imports i
                 JOIN files f1 ON f1.id = i.from_file_id
                 LEFT JOIN files f2 ON f2.id = i.resolved_file_id
                 ORDER BY f1.path ASC, i.line ASC, i.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_imports: {}", e))?;

        let rows = stmt
            .query_map([], row_to_import_record)
            .map_err(|e| format!("Failed to query list_imports: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read import row: {}", e))
    }

    pub fn list_imports_from_file(&self, file_id: i64) -> Result<Vec<ImportRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.from_file_id, f1.path, i.raw_target, i.resolved_file_id, f2.path, i.line
                 FROM imports i
                 JOIN files f1 ON f1.id = i.from_file_id
                 LEFT JOIN files f2 ON f2.id = i.resolved_file_id
                 WHERE i.from_file_id = ?1
                 ORDER BY i.line ASC, i.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_imports_from_file: {}", e))?;

        let rows = stmt
            .query_map(params![file_id], row_to_import_record)
            .map_err(|e| format!("Failed to query list_imports_from_file: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read import row: {}", e))
    }

    pub fn list_importers_of_file(&self, file_id: i64) -> Result<Vec<ImportRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.from_file_id, f1.path, i.raw_target, i.resolved_file_id, f2.path, i.line
                 FROM imports i
                 JOIN files f1 ON f1.id = i.from_file_id
                 LEFT JOIN files f2 ON f2.id = i.resolved_file_id
                 WHERE i.resolved_file_id = ?1
                 ORDER BY f1.path ASC, i.line ASC, i.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_importers_of_file: {}", e))?;

        let rows = stmt
            .query_map(params![file_id], row_to_import_record)
            .map_err(|e| format!("Failed to query list_importers_of_file: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read importer row: {}", e))
    }

    pub fn list_refs_for_target(
        &self,
        target_name: &str,
        limit: usize,
    ) -> Result<Vec<RefRecord>, String> {
        let trimmed = target_name.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut stmt_exact = self
            .conn
            .prepare(
                "SELECT r.from_file_id, f.path, r.from_symbol, r.target_name, r.line
                 FROM refs r
                 JOIN files f ON f.id = r.from_file_id
                 WHERE r.target_name = ?1
                 ORDER BY f.rank DESC, f.path ASC, r.line ASC, r.id ASC
                 LIMIT ?2",
            )
            .map_err(|e| format!("Failed to prepare list_refs_for_target: {}", e))?;

        let exact_rows = stmt_exact
            .query_map(params![trimmed, lim], row_to_ref_record)
            .map_err(|e| format!("Failed to query list_refs_for_target: {}", e))?;
        let exact: Vec<RefRecord> = exact_rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read ref row: {}", e))?;
        if !exact.is_empty() {
            return Ok(exact);
        }

        let mut stmt_nocase = self
            .conn
            .prepare(
                "SELECT r.from_file_id, f.path, r.from_symbol, r.target_name, r.line
                 FROM refs r
                 JOIN files f ON f.id = r.from_file_id
                 WHERE r.target_name = ?1 COLLATE NOCASE
                 ORDER BY f.rank DESC, f.path ASC, r.line ASC, r.id ASC
                 LIMIT ?2",
            )
            .map_err(|e| format!("Failed to prepare nocase list_refs_for_target: {}", e))?;

        let nocase_rows = stmt_nocase
            .query_map(params![trimmed, lim], row_to_ref_record)
            .map_err(|e| format!("Failed to query nocase list_refs_for_target: {}", e))?;
        nocase_rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read ref row: {}", e))
    }

    pub fn list_refs_from_file(&self, file_id: i64) -> Result<Vec<RefRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT r.from_file_id, f.path, r.from_symbol, r.target_name, r.line
                 FROM refs r
                 JOIN files f ON f.id = r.from_file_id
                 WHERE r.from_file_id = ?1
                 ORDER BY r.line ASC, r.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_refs_from_file: {}", e))?;

        let rows = stmt
            .query_map(params![file_id], row_to_ref_record)
            .map_err(|e| format!("Failed to query list_refs_from_file: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read ref row: {}", e))
    }

    pub fn list_all_refs(&self) -> Result<Vec<RefRecord>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT r.from_file_id, f.path, r.from_symbol, r.target_name, r.line
                 FROM refs r
                 JOIN files f ON f.id = r.from_file_id
                 ORDER BY f.path ASC, r.line ASC, r.id ASC",
            )
            .map_err(|e| format!("Failed to prepare list_all_refs: {}", e))?;

        let rows = stmt
            .query_map([], row_to_ref_record)
            .map_err(|e| format!("Failed to query list_all_refs: {}", e))?;

        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("Failed to read ref row: {}", e))
    }

    pub fn get_file_content(&self, file_id: i64) -> Result<Option<String>, String> {
        self.conn
            .query_row(
                "SELECT content FROM file_content WHERE file_id = ?1",
                params![file_id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| format!("Failed to get content for file {}: {}", file_id, e))
    }

    pub fn search_fts_symbols(
        &self,
        fts_query: &str,
        limit: usize,
    ) -> Result<Vec<FtsSymbolHit>, String> {
        let q = fts_query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut stmt = self
            .conn
            .prepare(
                "SELECT rowid, bm25(fts_symbols, 6.0, 4.0, 2.0, 1.0) AS raw_score
                 FROM fts_symbols
                 WHERE fts_symbols MATCH ?1
                 ORDER BY raw_score ASC
                 LIMIT ?2",
            )
            .map_err(|e| format!("Failed to prepare search_fts_symbols: {}", e))?;

        let rows = match stmt.query_map(params![q, lim], |row| {
            let symbol_id: i64 = row.get(0)?;
            let raw_score: f64 = row.get(1)?;
            Ok(FtsSymbolHit {
                symbol_id,
                score: normalize_bm25(raw_score),
            })
        }) {
            Ok(r) => r,
            Err(e) if is_fts_syntax_error(&e) => return Ok(Vec::new()),
            Err(e) => return Err(format!("Failed to search fts_symbols: {}", e)),
        };

        let mut hits = Vec::new();
        for row in rows {
            match row {
                Ok(hit) => hits.push(hit),
                Err(e) if is_fts_syntax_error(&e) => return Ok(Vec::new()),
                Err(e) => return Err(format!("Failed to read fts_symbols hit: {}", e)),
            }
        }
        Ok(hits)
    }

    pub fn search_fts_files(
        &self,
        fts_query: &str,
        limit: usize,
    ) -> Result<Vec<FtsFileHit>, String> {
        let q = fts_query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut stmt = self
            .conn
            .prepare(
                "SELECT rowid, bm25(fts_files, 5.0, 2.5, 1.0) AS raw_score
                 FROM fts_files
                 WHERE fts_files MATCH ?1
                 ORDER BY raw_score ASC
                 LIMIT ?2",
            )
            .map_err(|e| format!("Failed to prepare search_fts_files: {}", e))?;

        let rows = match stmt.query_map(params![q, lim], |row| {
            let file_id: i64 = row.get(0)?;
            let raw_score: f64 = row.get(1)?;
            Ok(FtsFileHit {
                file_id,
                score: normalize_bm25(raw_score),
            })
        }) {
            Ok(r) => r,
            Err(e) if is_fts_syntax_error(&e) => return Ok(Vec::new()),
            Err(e) => return Err(format!("Failed to search fts_files: {}", e)),
        };

        let mut hits = Vec::new();
        for row in rows {
            match row {
                Ok(hit) => hits.push(hit),
                Err(e) if is_fts_syntax_error(&e) => return Ok(Vec::new()),
                Err(e) => return Err(format!("Failed to read fts_files hit: {}", e)),
            }
        }
        Ok(hits)
    }

    pub fn search_fts_notes(
        &self,
        fts_query: &str,
        limit: usize,
    ) -> Result<Vec<FtsNoteHit>, String> {
        let q = fts_query.trim();
        if q.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);

        let mut stmt = self
            .conn
            .prepare(
                "SELECT rowid, bm25(fts_notes, 3.0, 1.0, 2.0) AS raw_score
                 FROM fts_notes
                 WHERE fts_notes MATCH ?1
                 ORDER BY raw_score ASC
                 LIMIT ?2",
            )
            .map_err(|e| format!("Failed to prepare search_fts_notes: {}", e))?;

        let rows = match stmt.query_map(params![q, lim], |row| {
            let note_id: i64 = row.get(0)?;
            let raw_score: f64 = row.get(1)?;
            Ok(FtsNoteHit {
                note_id,
                score: normalize_bm25(raw_score),
            })
        }) {
            Ok(r) => r,
            Err(e) if is_fts_syntax_error(&e) => return Ok(Vec::new()),
            Err(e) => return Err(format!("Failed to search fts_notes: {}", e)),
        };

        let mut hits = Vec::new();
        for row in rows {
            match row {
                Ok(hit) => hits.push(hit),
                Err(e) if is_fts_syntax_error(&e) => return Ok(Vec::new()),
                Err(e) => return Err(format!("Failed to read fts_notes hit: {}", e)),
            }
        }
        Ok(hits)
    }

    pub fn add_note(&mut self, target: &str, kind: &str, body: &str) -> Result<i64, String> {
        let created_at = Local::now().format("%Y-%m-%dT%H:%M:%S%:z").to_string();
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("Failed to start add_note tx: {}", e))?;

        let note_id: i64 = tx
            .query_row(
                "INSERT INTO notes (target, kind, body, created_at)
                 VALUES (?1, ?2, ?3, ?4)
                 RETURNING id",
                params![target, kind, body, created_at],
                |row| row.get(0),
            )
            .map_err(|e| format!("Failed to insert note: {}", e))?;

        tx.execute(
            "INSERT INTO fts_notes (rowid, target, kind, body) VALUES (?1, ?2, ?3, ?4)",
            params![note_id, target, kind, body],
        )
        .map_err(|e| format!("Failed to insert fts_note: {}", e))?;

        tx.commit()
            .map_err(|e| format!("Failed to commit add_note tx: {}", e))?;
        Ok(note_id)
    }

    pub fn list_notes(&self, target_filter: Option<&str>) -> Result<Vec<NoteRecord>, String> {
        let raw_rows: Vec<(i64, String, String, String, String)> =
            match target_filter.map(str::trim).filter(|s| !s.is_empty()) {
                Some(filter) => {
                    let norm = normalize_rel_path(filter);
                    let file_prefixed = format!("file:{}", norm);
                    let sym_prefixed = format!("symbol:{}", filter);
                    let mut stmt = self
                        .conn
                        .prepare(
                            "SELECT id, target, kind, body, created_at
                             FROM notes
                             WHERE target = ?1 OR target = ?2 OR target = ?3 OR target = ?4
                             ORDER BY id DESC",
                        )
                        .map_err(|e| format!("Failed to prepare filtered list_notes: {}", e))?;
                    let rows = stmt
                        .query_map(
                            params![filter, norm, file_prefixed, sym_prefixed],
                            |row| {
                                Ok((
                                    row.get(0)?,
                                    row.get(1)?,
                                    row.get(2)?,
                                    row.get(3)?,
                                    row.get(4)?,
                                ))
                            },
                        )
                        .map_err(|e| format!("Failed to query filtered list_notes: {}", e))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| format!("Failed to read note row: {}", e))?
                }
                None => {
                    let mut stmt = self
                        .conn
                        .prepare(
                            "SELECT id, target, kind, body, created_at
                             FROM notes
                             ORDER BY id DESC",
                        )
                        .map_err(|e| format!("Failed to prepare list_notes: {}", e))?;
                    let rows = stmt
                        .query_map([], |row| {
                            Ok((
                                row.get(0)?,
                                row.get(1)?,
                                row.get(2)?,
                                row.get(3)?,
                                row.get(4)?,
                            ))
                        })
                        .map_err(|e| format!("Failed to query list_notes: {}", e))?;
                    rows.collect::<Result<Vec<_>, _>>()
                        .map_err(|e| format!("Failed to read note row: {}", e))?
                }
            };

        let mut notes = Vec::with_capacity(raw_rows.len());
        for (id, target, kind, body, created_at) in raw_rows {
            let stale = self.is_note_target_stale(&target)?;
            notes.push(NoteRecord {
                id,
                target,
                kind,
                body,
                created_at,
                stale,
            });
        }
        Ok(notes)
    }

    pub fn remove_note(&mut self, id: i64) -> Result<bool, String> {
        let tx = self
            .conn
            .transaction()
            .map_err(|e| format!("Failed to start remove_note tx: {}", e))?;

        tx.execute("DELETE FROM fts_notes WHERE rowid = ?1", params![id])
            .map_err(|e| format!("Failed to delete fts_note {}: {}", id, e))?;

        let affected = tx
            .execute("DELETE FROM notes WHERE id = ?1", params![id])
            .map_err(|e| format!("Failed to delete note {}: {}", id, e))?;

        tx.commit()
            .map_err(|e| format!("Failed to commit remove_note tx: {}", e))?;
        Ok(affected > 0)
    }

    pub fn list_cached_repos() -> Result<Vec<CachedRepoInfo>, String> {
        let dir = cache_dir();
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("Failed to read cache directory '{}': {}", dir.display(), e))?;

        let mut repos = Vec::new();
        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("db") || !path.is_file() {
                continue;
            }

            let db_size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            match inspect_cached_db(&path, db_size_bytes) {
                Ok(Some(info)) => repos.push(info),
                Ok(None) => {}
                Err(err) => {
                    logger::log_warn(&format!(
                        "Skipping unreadable cache DB '{}': {}",
                        path.display(),
                        err
                    ));
                }
            }
        }

        repos.sort_by(|a, b| {
            b.last_sync_at
                .cmp(&a.last_sync_at)
                .then_with(|| a.repo_root.cmp(&b.repo_root))
        });
        Ok(repos)
    }

    pub fn remove_repo_cache(repo_root: &Path) -> Result<bool, String> {
        let primary = repo_db_path(repo_root);
        if remove_db_and_companions(&primary)? {
            return Ok(true);
        }

        let target_norm = canonical_or_normalized_path(repo_root)
            .to_string_lossy()
            .to_string();
        if let Ok(cached) = Self::list_cached_repos() {
            for info in cached {
                let matches = if cfg!(windows) {
                    info.repo_root.eq_ignore_ascii_case(&target_norm)
                } else {
                    info.repo_root == target_norm
                };
                if matches && remove_db_and_companions(&info.db_path)? {
                    return Ok(true);
                }
            }
        }

        Ok(false)
    }

    pub fn clean_all_caches() -> Result<usize, String> {
        let dir = cache_dir();
        if !dir.exists() {
            return Ok(0);
        }

        let entries = fs::read_dir(&dir)
            .map_err(|e| format!("Failed to read cache directory '{}': {}", dir.display(), e))?;

        let mut db_paths = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("db") && path.is_file() {
                db_paths.push(path);
            }
        }

        let mut removed = 0usize;
        for db_path in db_paths {
            if remove_db_and_companions(&db_path)? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn is_note_target_stale(&self, target: &str) -> Result<bool, String> {
        let t = target.trim();
        if t.is_empty() {
            return Ok(true);
        }
        if t == "repo" {
            return Ok(false);
        }
        if let Some(file_target) = t.strip_prefix("file:") {
            let p = file_target.trim();
            if p.is_empty() {
                return Ok(true);
            }
            return Ok(self.get_file_by_path(p)?.is_none());
        }
        if let Some(sym_target) = t.strip_prefix("symbol:") {
            let s = sym_target.trim();
            if s.is_empty() {
                return Ok(true);
            }
            return Ok(self.find_symbols_by_name(s)?.is_empty());
        }

        let file_exists = self.get_file_by_path(t)?.is_some();
        if file_exists {
            return Ok(false);
        }
        let sym_exists = !self.find_symbols_by_name(t)?.is_empty();
        Ok(!sym_exists)
    }
}

fn apply_pragmas(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )
    .map_err(|e| format!("Failed to apply SQLite pragmas: {}", e))
}

fn ensure_schema(conn: &mut Connection, repo_root: &Path) -> Result<(), String> {
    let meta_exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("Failed to check meta table existence: {}", e))?;

    let current_version: Option<i64> = if meta_exists {
        conn.query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read schema_version: {}", e))?
        .and_then(|v| v.parse::<i64>().ok())
    } else {
        None
    };

    if current_version != Some(SCHEMA_VERSION) {
        let preserved_notes = if check_notes_compatible(conn) {
            read_raw_notes(conn)?
        } else {
            Vec::new()
        };

        let tx = conn
            .transaction()
            .map_err(|e| format!("Failed to start schema rebuild tx: {}", e))?;

        tx.execute_batch(
            "DROP TABLE IF EXISTS fts_symbols;
             DROP TABLE IF EXISTS fts_files;
             DROP TABLE IF EXISTS fts_notes;
             DROP TABLE IF EXISTS refs;
             DROP TABLE IF EXISTS imports;
             DROP TABLE IF EXISTS symbols;
             DROP TABLE IF EXISTS file_content;
             DROP TABLE IF EXISTS files;
             DROP TABLE IF EXISTS notes;
             DROP TABLE IF EXISTS meta;",
        )
        .map_err(|e| format!("Failed to drop old schema tables: {}", e))?;

        tx.execute_batch(SCHEMA_DDL)
            .map_err(|e| format!("Failed to create schema tables: {}", e))?;

        for (id, target, kind, body, created_at) in &preserved_notes {
            tx.execute(
                "INSERT INTO notes (id, target, kind, body, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, target, kind, body, created_at],
            )
            .map_err(|e| format!("Failed to restore note {}: {}", id, e))?;

            tx.execute(
                "INSERT INTO fts_notes (rowid, target, kind, body)
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, target, kind, body],
            )
            .map_err(|e| format!("Failed to restore fts_note {}: {}", id, e))?;
        }

        tx.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SCHEMA_VERSION.to_string()],
        )
        .map_err(|e| format!("Failed to set schema_version: {}", e))?;

        tx.commit()
            .map_err(|e| format!("Failed to commit schema creation: {}", e))?;
    } else {
        conn.execute_batch(SCHEMA_DDL)
            .map_err(|e| format!("Failed to verify schema tables: {}", e))?;
    }

    let root_str = repo_root.to_string_lossy().to_string();
    conn.execute(
        "INSERT INTO meta (key, value) VALUES ('repo_root', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![root_str],
    )
    .map_err(|e| format!("Failed to update repo_root metadata: {}", e))?;

    Ok(())
}

const SCHEMA_DDL: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    path TEXT NOT NULL UNIQUE,
    language TEXT NOT NULL,
    size_bytes INTEGER NOT NULL,
    mtime_secs INTEGER NOT NULL,
    hash TEXT NOT NULL,
    line_count INTEGER NOT NULL,
    module_doc TEXT,
    is_entry_point INTEGER NOT NULL DEFAULT 0,
    rank REAL NOT NULL DEFAULT 0.0
);
CREATE INDEX IF NOT EXISTS idx_files_path ON files(path);

CREATE TABLE IF NOT EXISTS file_content (
    file_id INTEGER PRIMARY KEY REFERENCES files(id) ON DELETE CASCADE,
    content TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS symbols (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    qualified_name TEXT NOT NULL,
    kind TEXT NOT NULL,
    parent TEXT,
    signature TEXT NOT NULL,
    doc TEXT,
    start_line INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    is_public INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_symbols_file_id ON symbols(file_id);
CREATE INDEX IF NOT EXISTS idx_symbols_name_nocase ON symbols(name COLLATE NOCASE);
CREATE INDEX IF NOT EXISTS idx_symbols_qname_nocase ON symbols(qualified_name COLLATE NOCASE);

CREATE TABLE IF NOT EXISTS imports (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    from_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    raw_target TEXT NOT NULL,
    resolved_file_id INTEGER REFERENCES files(id) ON DELETE SET NULL,
    line INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_imports_from_file ON imports(from_file_id);
CREATE INDEX IF NOT EXISTS idx_imports_resolved_file ON imports(resolved_file_id);

CREATE TABLE IF NOT EXISTS refs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    from_file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    from_symbol TEXT,
    target_name TEXT NOT NULL,
    line INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_refs_from_file ON refs(from_file_id);
CREATE INDEX IF NOT EXISTS idx_refs_target_name ON refs(target_name);
CREATE INDEX IF NOT EXISTS idx_refs_target_nocase ON refs(target_name COLLATE NOCASE);

CREATE TABLE IF NOT EXISTS notes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    target TEXT NOT NULL,
    kind TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_notes_target ON notes(target);

CREATE VIRTUAL TABLE IF NOT EXISTS fts_symbols USING fts5(
    name,
    qualified_name,
    signature,
    doc,
    tokenize='unicode61'
);

CREATE VIRTUAL TABLE IF NOT EXISTS fts_files USING fts5(
    path,
    module_doc,
    content,
    tokenize='unicode61'
);

CREATE VIRTUAL TABLE IF NOT EXISTS fts_notes USING fts5(
    target,
    kind,
    body,
    tokenize='unicode61'
);
";

fn check_notes_compatible(conn: &Connection) -> bool {
    let exists: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='notes')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !exists {
        return false;
    }

    let Ok(mut stmt) = conn.prepare("PRAGMA table_info(notes)") else {
        return false;
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(1)) else {
        return false;
    };
    let cols: Vec<String> = rows.flatten().collect();
    ["id", "target", "kind", "body", "created_at"]
        .iter()
        .all(|needed| cols.iter().any(|c| c == needed))
}

fn read_raw_notes(conn: &Connection) -> Result<Vec<(i64, String, String, String, String)>, String> {
    let mut stmt = conn
        .prepare("SELECT id, target, kind, body, created_at FROM notes ORDER BY id ASC")
        .map_err(|e| format!("Failed to prepare read_raw_notes: {}", e))?;

    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .map_err(|e| format!("Failed to query read_raw_notes: {}", e))?;

    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Failed to read preserved note row: {}", e))
}

fn row_to_file_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileRecord> {
    let lang_str: String = row.get(2)?;
    let size_i64: i64 = row.get(3)?;
    let line_count_i64: i64 = row.get(6)?;
    let entry_i64: i64 = row.get(8)?;
    Ok(FileRecord {
        id: row.get(0)?,
        path: row.get(1)?,
        language: Language::from_str_name(&lang_str),
        size_bytes: size_i64.max(0) as u64,
        mtime_secs: row.get(4)?,
        hash: row.get(5)?,
        line_count: line_count_i64.clamp(0, u32::MAX as i64) as u32,
        module_doc: row.get(7)?,
        is_entry_point: entry_i64 != 0,
        rank: row.get(9)?,
    })
}

fn row_to_symbol_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SymbolRecord> {
    let kind_str: String = row.get(5)?;
    let start_i64: i64 = row.get(9)?;
    let end_i64: i64 = row.get(10)?;
    let pub_i64: i64 = row.get(11)?;
    Ok(SymbolRecord {
        id: row.get(0)?,
        file_id: row.get(1)?,
        file_path: row.get(2)?,
        name: row.get(3)?,
        qualified_name: row.get(4)?,
        kind: SymbolKind::from_str_name(&kind_str),
        parent: row.get(6)?,
        signature: row.get(7)?,
        doc: row.get(8)?,
        start_line: start_i64.clamp(0, u32::MAX as i64) as u32,
        end_line: end_i64.clamp(0, u32::MAX as i64) as u32,
        is_public: pub_i64 != 0,
    })
}

fn row_to_import_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<ImportRecord> {
    let line_i64: i64 = row.get(5)?;
    Ok(ImportRecord {
        from_file_id: row.get(0)?,
        from_path: row.get(1)?,
        raw_target: row.get(2)?,
        resolved_file_id: row.get(3)?,
        resolved_path: row.get(4)?,
        line: line_i64.clamp(0, u32::MAX as i64) as u32,
    })
}

fn row_to_ref_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<RefRecord> {
    let line_i64: i64 = row.get(4)?;
    Ok(RefRecord {
        from_file_id: row.get(0)?,
        from_path: row.get(1)?,
        from_symbol: row.get(2)?,
        target_name: row.get(3)?,
        line: line_i64.clamp(0, u32::MAX as i64) as u32,
    })
}

fn normalize_bm25(raw: f64) -> f64 {
    if raw < 0.0 {
        -raw
    } else {
        raw
    }
}

fn is_fts_syntax_error(err: &rusqlite::Error) -> bool {
    if let Some(ffi_err) = err.sqlite_error() {
        return ffi_err.code == rusqlite::ErrorCode::Unknown || ffi_err.extended_code == 1;
    }
    false
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn normalize_rel_path(path: &str) -> String {
    let slash = path.replace('\\', "/");
    slash.strip_prefix("./").unwrap_or(&slash).to_string()
}

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{}", rest))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

fn canonicalize_clean(path: &Path) -> Result<PathBuf, String> {
    let canon = fs::canonicalize(path)
        .map_err(|e| format!("Failed to canonicalize '{}': {}", path.display(), e))?;
    Ok(strip_windows_verbatim(canon))
}

fn canonical_or_normalized_path(path: &Path) -> PathBuf {
    let candidate = if path.as_os_str().is_empty() || path == Path::new(".") {
        std::env::current_dir().unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };

    if let Ok(canon) = fs::canonicalize(&candidate) {
        return strip_windows_verbatim(canon);
    }

    let abs = if candidate.is_absolute() {
        strip_windows_verbatim(candidate)
    } else if let Ok(cwd) = std::env::current_dir() {
        strip_windows_verbatim(cwd).join(candidate)
    } else {
        candidate
    };

    normalize_lexically(&abs)
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

fn sanitize_folder_name(path: &Path) -> String {
    let raw = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("repo");

    let mut sanitized = String::with_capacity(raw.len());
    let mut prev_underscore = false;
    for ch in raw.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            ch
        } else {
            '_'
        };
        if mapped == '_' {
            if !prev_underscore {
                sanitized.push('_');
            }
            prev_underscore = true;
        } else {
            sanitized.push(mapped);
            prev_underscore = false;
        }
    }

    let trimmed = sanitized.trim_matches('_');
    let base = if trimmed.is_empty() { "repo" } else { trimmed };
    if base.len() > 48 {
        let clipped = base[..48].trim_end_matches('_');
        if clipped.is_empty() {
            "repo".to_string()
        } else {
            clipped.to_string()
        }
    } else {
        base.to_string()
    }
}

fn inspect_cached_db(db_path: &Path, db_size_bytes: u64) -> Result<Option<CachedRepoInfo>, String> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(|e| format!("Failed to open '{}': {}", db_path.display(), e))?;
    let _ = conn.execute_batch("PRAGMA busy_timeout = 1000;");

    let has_tables: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='files')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='symbols')
                AND EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='notes')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| format!("Failed to inspect tables: {}", e))?;

    if !has_tables {
        return Ok(None);
    }

    let repo_root: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'repo_root'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read repo_root: {}", e))?
        .unwrap_or_default();

    let last_sync_at: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'last_sync_at'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| format!("Failed to read last_sync_at: {}", e))?
        .unwrap_or_default();

    let file_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM files", [], |row| row.get(0))
        .map_err(|e| format!("Failed to count files: {}", e))?;
    let symbol_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM symbols", [], |row| row.get(0))
        .map_err(|e| format!("Failed to count symbols: {}", e))?;
    let note_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))
        .map_err(|e| format!("Failed to count notes: {}", e))?;

    Ok(Some(CachedRepoInfo {
        db_path: db_path.to_path_buf(),
        repo_root,
        db_size_bytes,
        file_count: file_count.max(0) as usize,
        symbol_count: symbol_count.max(0) as usize,
        note_count: note_count.max(0) as usize,
        last_sync_at,
    }))
}

fn companion_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = OsString::from(db_path.as_os_str());
    os.push(suffix);
    PathBuf::from(os)
}

fn remove_db_and_companions(db_path: &Path) -> Result<bool, String> {
    let mut removed_any = false;
    for path in [
        db_path.to_path_buf(),
        companion_path(db_path, "-wal"),
        companion_path(db_path, "-shm"),
        companion_path(db_path, "-journal"),
    ] {
        if path.exists() {
            fs::remove_file(&path)
                .map_err(|e| format!("Failed to remove '{}': {}", path.display(), e))?;
            removed_any = true;
        }
    }
    Ok(removed_any)
}
