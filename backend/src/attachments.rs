use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
};

use base64::Engine as _;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::{
    error::AppError,
    models::{RestoredImageDto, SendMessageImageRequest},
    tools::job_object::strip_verbatim_prefix,
};

/// Maximum allowed decoded size for a single attachment (50 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;
/// Maximum allowed combined decoded size across all attachments in a single message (100 MiB).
pub const MAX_TOTAL_ATTACHMENTS_BYTES: usize = 100 * 1024 * 1024;

/// Decoded and validated incoming image ready to persist to disk and SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedImage {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub storage_rel_path: String,
    pub bytes: Vec<u8>,
}

#[derive(sqlx::FromRow)]
struct AttachmentServingRow {
    mime_type: String,
    filename: String,
    storage_rel_path: String,
}

#[derive(sqlx::FromRow)]
struct ChatAttachmentDataRow {
    id: String,
    mime_type: String,
    storage_rel_path: String,
}

/// Lightweight SQL-only metadata for a stored attachment (resolved path + exact base64 data-URL size).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentMediaMeta {
    pub disk_path: String,
    pub estimated_data_url_bytes: usize,
}

/// Exact byte length of `data:{mime_type};base64,{b64}` for a raw payload of `raw_bytes`.
pub fn estimate_data_url_bytes(mime_type: &str, raw_bytes: usize) -> usize {
    let b64_len = raw_bytes.div_ceil(3).saturating_mul(4);
    "data:".len() + mime_type.len() + ";base64,".len() + b64_len
}

#[derive(sqlx::FromRow)]
struct ChatAttachmentMetaRow {
    id: String,
    mime_type: String,
    storage_rel_path: String,
    byte_size: i64,
}

#[derive(Clone)]
struct PendingAttachment {
    mime_type: String,
    filename: String,
    storage_rel_path: String,
}

/// Manages image attachment files on disk under `attachments_dir` alongside SQLite metadata.
#[derive(Clone)]
pub struct AttachmentStore {
    db: SqlitePool,
    attachments_dir: PathBuf,
    pending: Arc<Mutex<HashMap<String, PendingAttachment>>>,
}

impl AttachmentStore {
    /// Creates a new attachment store backed by `db` and storing binary files under `attachments_dir`.
    pub fn new(db: SqlitePool, attachments_dir: PathBuf) -> Self {
        Self {
            db,
            attachments_dir,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Returns the public HTTP path used to fetch an attachment by ID.
    pub fn attachment_url(id: &str) -> String {
        format!("/api/attachments/{id}")
    }

    /// Resolves a stored attachment relative path to a clean absolute filesystem path.
    pub fn resolve_disk_path(&self, storage_rel_path: &str) -> Result<String, AppError> {
        let full_path = resolve_safe_rel_path(&self.attachments_dir, storage_rel_path)?;
        Ok(strip_verbatim_prefix(&full_path))
    }

    /// Creates a validated `PreparedImage` for an image already read from disk.
    pub fn create_disk_prepared_image(
        chat_id: &str,
        raw_filename: &str,
        mime_type: &str,
        ext: &str,
        bytes: Vec<u8>,
    ) -> Result<PreparedImage, AppError> {
        validate_single_segment(chat_id, "chat_id")?;
        let id = Uuid::new_v4().to_string();
        let filename = sanitize_filename(raw_filename, ext, 0);
        let storage_rel_path = format!("{chat_id}/{id}.{ext}");
        Ok(PreparedImage {
            id,
            filename,
            mime_type: mime_type.to_string(),
            storage_rel_path,
            bytes,
        })
    }

    /// Parses and decodes a `data:image/<png|jpeg|jpg|webp|gif>;base64,...` URL into a `PreparedImage`.
    pub fn prepare_data_url_image(
        chat_id: &str,
        data_url: &str,
        index: usize,
    ) -> Result<PreparedImage, AppError> {
        prepare_data_url_image(chat_id, data_url, index)
    }

    /// Decodes a `data:image/...;base64,...` URL, writes it to disk, registers it as pending,
    /// and returns `(PreparedImage, "/api/attachments/<id>")`.
    pub async fn save_data_url_image(
        &self,
        chat_id: &str,
        data_url: &str,
        index: usize,
    ) -> Result<(PreparedImage, String), AppError> {
        validate_single_segment(chat_id, "chat_id")?;
        let chat_id_owned = chat_id.to_string();
        let data_url_owned = data_url.to_string();
        let prepared = tokio::task::spawn_blocking(move || {
            prepare_data_url_image(&chat_id_owned, &data_url_owned, index)
        })
        .await
        .map_err(|err| AppError::Internal(format!("Generated image decode task panicked: {err}")))??;

        self.write_prepared_images(std::slice::from_ref(&prepared))
            .await?;
        self.register_pending_images(std::slice::from_ref(&prepared));
        let url = Self::attachment_url(&prepared.id);
        Ok((prepared, url))
    }

    /// Registers in-flight tool attachments so `/api/attachments/:id` serves them before the turn finishes.
    pub fn register_pending_images(&self, prepared: &[PreparedImage]) {
        if prepared.is_empty() {
            return;
        }
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for item in prepared {
            guard.insert(
                item.id.clone(),
                PendingAttachment {
                    mime_type: item.mime_type.clone(),
                    filename: item.filename.clone(),
                    storage_rel_path: item.storage_rel_path.clone(),
                },
            );
        }
    }

    /// Removes pending entries once attachments are committed to SQLite or discarded.
    pub fn clear_pending_images(&self, prepared: &[PreparedImage]) {
        if prepared.is_empty() {
            return;
        }
        let mut guard = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for item in prepared {
            guard.remove(&item.id);
        }
    }

    /// Clears pending entries and removes their disk files (used when an in-flight turn aborts).
    pub async fn cleanup_pending_and_files(&self, prepared: &[PreparedImage]) {
        if prepared.is_empty() {
            return;
        }
        self.clear_pending_images(prepared);
        self.delete_prepared_files(prepared).await;
    }

    fn get_pending_attachment(&self, attachment_id: &str) -> Option<AttachmentServingRow> {
        let guard = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.get(attachment_id).map(|p| AttachmentServingRow {
            mime_type: p.mime_type.clone(),
            filename: p.filename.clone(),
            storage_rel_path: p.storage_rel_path.clone(),
        })
    }

    /// Validates, normalizes, and base64-decodes incoming request images off the async executor.
    pub async fn prepare_incoming_images(
        chat_id: &str,
        incoming: &[SendMessageImageRequest],
    ) -> Result<Vec<PreparedImage>, AppError> {
        if incoming.is_empty() {
            return Ok(Vec::new());
        }

        validate_single_segment(chat_id, "chat_id")?;
        let chat_id_owned = chat_id.to_string();
        let items = incoming.to_vec();

        tokio::task::spawn_blocking(move || prepare_incoming_images_sync(&chat_id_owned, &items))
            .await
            .map_err(|err| AppError::Internal(format!("Image decode task panicked: {err}")))?
    }

    /// Writes prepared image blobs to disk, rolling back already-written files if any write fails.
    pub async fn write_prepared_images(&self, prepared: &[PreparedImage]) -> Result<(), AppError> {
        if prepared.is_empty() {
            return Ok(());
        }

        let root = self.attachments_dir.clone();
        let items: Vec<(String, Vec<u8>)> = prepared
            .iter()
            .map(|item| (item.storage_rel_path.clone(), item.bytes.clone()))
            .collect();

        tokio::task::spawn_blocking(move || write_prepared_images_sync(&root, &items))
            .await
            .map_err(|err| AppError::Internal(format!("Image write task panicked: {err}")))?
    }

    /// Deletes disk files for prepared images (used to roll back if DB insertion fails).
    pub async fn delete_prepared_files(&self, prepared: &[PreparedImage]) {
        if prepared.is_empty() {
            return;
        }
        let rel_paths: Vec<String> = prepared
            .iter()
            .map(|p| p.storage_rel_path.clone())
            .collect();
        self.delete_rel_paths(&rel_paths).await;
    }

    /// Loads `(mime_type, filename, bytes)` for an attachment ID for HTTP serving.
    pub async fn load_attachment_bytes_by_id(
        &self,
        attachment_id: &str,
    ) -> Result<(String, String, Vec<u8>), AppError> {
        let db_row = sqlx::query_as::<_, AttachmentServingRow>(
            "SELECT mime_type, filename, storage_rel_path FROM message_attachments WHERE id = ?",
        )
        .bind(attachment_id)
        .fetch_optional(&self.db)
        .await?;

        let row = match db_row {
            Some(found) => found,
            None => self.get_pending_attachment(attachment_id).ok_or_else(|| {
                AppError::NotFound(format!("Attachment '{attachment_id}' not found"))
            })?,
        };

        let full_path = resolve_safe_rel_path(&self.attachments_dir, &row.storage_rel_path)?;
        let bytes = tokio::fs::read(&full_path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AppError::NotFound(format!("Attachment file for '{attachment_id}' not found"))
            } else {
                AppError::Internal(format!("Failed to read attachment '{attachment_id}': {err}"))
            }
        })?;

        Ok((row.mime_type, row.filename, bytes))
    }

    /// Loads filesystem paths and exact estimated base64 `data:` URL byte sizes for all
    /// attachments in `chat_id` keyed by attachment ID (SQL-only, zero file I/O).
    pub async fn load_chat_attachment_meta(
        &self,
        chat_id: &str,
    ) -> Result<HashMap<String, AttachmentMediaMeta>, AppError> {
        let rows = sqlx::query_as::<_, ChatAttachmentMetaRow>(
            "SELECT id, mime_type, storage_rel_path, byte_size
             FROM message_attachments
             WHERE chat_id = ?
             ORDER BY message_seq ASC, sort_order ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.db)
        .await?;

        let mut out = HashMap::with_capacity(rows.len());
        for row in rows {
            if let Ok(disk_path) = self.resolve_disk_path(&row.storage_rel_path) {
                let raw_bytes = usize::try_from(row.byte_size).unwrap_or(0);
                let estimated_data_url_bytes = estimate_data_url_bytes(&row.mime_type, raw_bytes);
                out.insert(
                    row.id,
                    AttachmentMediaMeta {
                        disk_path,
                        estimated_data_url_bytes,
                    },
                );
            } else {
                tracing::warn!(
                    attachment_id = %row.id,
                    rel_path = %row.storage_rel_path,
                    "Skipping attachment with unsafe relative path"
                );
            }
        }
        Ok(out)
    }

    /// Loads only the requested attachment IDs for `chat_id` encoded as `data:<mime>;base64,...` URLs.
    pub async fn load_chat_image_data_urls_for_ids(
        &self,
        chat_id: &str,
        allowed_ids: &HashSet<String>,
    ) -> Result<HashMap<String, String>, AppError> {
        if allowed_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let rows = sqlx::query_as::<_, ChatAttachmentDataRow>(
            "SELECT id, mime_type, storage_rel_path
             FROM message_attachments
             WHERE chat_id = ?
             ORDER BY message_seq ASC, sort_order ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.db)
        .await?;

        let filtered: Vec<ChatAttachmentDataRow> = rows
            .into_iter()
            .filter(|row| allowed_ids.contains(&row.id))
            .collect();
        if filtered.is_empty() {
            return Ok(HashMap::new());
        }

        self.encode_attachment_rows(filtered).await
    }

    /// Loads all attachments for `chat_id` encoded as `data:<mime>;base64,...` URLs keyed by attachment ID.
    pub async fn load_chat_image_data_urls(
        &self,
        chat_id: &str,
    ) -> Result<HashMap<String, String>, AppError> {
        let rows = sqlx::query_as::<_, ChatAttachmentDataRow>(
            "SELECT id, mime_type, storage_rel_path
             FROM message_attachments
             WHERE chat_id = ?
             ORDER BY message_seq ASC, sort_order ASC",
        )
        .bind(chat_id)
        .fetch_all(&self.db)
        .await?;

        if rows.is_empty() {
            return Ok(HashMap::new());
        }

        self.encode_attachment_rows(rows).await
    }

    async fn encode_attachment_rows(
        &self,
        rows: Vec<ChatAttachmentDataRow>,
    ) -> Result<HashMap<String, String>, AppError> {
        let root = self.attachments_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = HashMap::with_capacity(rows.len());
            for row in rows {
                let Ok(path) = resolve_safe_rel_path(&root, &row.storage_rel_path) else {
                    tracing::warn!(
                        attachment_id = %row.id,
                        rel_path = %row.storage_rel_path,
                        "Skipping attachment with unsafe relative path"
                    );
                    continue;
                };
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                        out.insert(row.id, format!("data:{};base64,{b64}", row.mime_type));
                    }
                    Err(err) => {
                        tracing::warn!(
                            attachment_id = %row.id,
                            path = %path.display(),
                            error = %err,
                            "Skipping missing or unreadable attachment file"
                        );
                    }
                }
            }
            out
        })
        .await
        .map_err(|err| AppError::Internal(format!("Image encode task panicked: {err}")))
    }

    /// Encodes target message attachments as `RestoredImageDto` items before deleting disk files on rewind.
    pub async fn load_restored_images(
        &self,
        entries: Vec<(String, String, String)>,
    ) -> Vec<RestoredImageDto> {
        if entries.is_empty() {
            return Vec::new();
        }

        let root = self.attachments_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut restored = Vec::with_capacity(entries.len());
            for (filename, mime_type, rel_path) in entries {
                let Ok(path) = resolve_safe_rel_path(&root, &rel_path) else {
                    tracing::warn!(rel_path = %rel_path, "Skipping unsafe attachment path on rewind");
                    continue;
                };
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        restored.push(RestoredImageDto {
                            filename,
                            mime_type,
                            data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
                        });
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "Skipping missing attachment file on rewind"
                        );
                    }
                }
            }
            restored
        })
        .await
        .unwrap_or_default()
    }

    /// Best-effort deletion of attachment files by relative storage path (and empty parent chat folder).
    pub async fn delete_rel_paths(&self, rel_paths: &[String]) {
        if rel_paths.is_empty() {
            return;
        }
        let root = self.attachments_dir.clone();
        let paths = rel_paths.to_vec();
        let _ = tokio::task::spawn_blocking(move || {
            for rel in paths {
                let Ok(full) = resolve_safe_rel_path(&root, &rel) else {
                    continue;
                };
                if let Err(err) = std::fs::remove_file(&full) {
                    if err.kind() != std::io::ErrorKind::NotFound {
                        tracing::warn!(
                            path = %full.display(),
                            error = %err,
                            "Failed to delete attachment file"
                        );
                    }
                }
                if let Some(parent) = full.parent() {
                    if parent != root {
                        let _ = std::fs::remove_dir(parent);
                    }
                }
            }
        })
        .await;
    }

    /// Removes the entire attachment subdirectory for a deleted chat.
    pub async fn cleanup_chat_dir(&self, chat_id: &str) {
        if validate_single_segment(chat_id, "chat_id").is_err() {
            return;
        }
        let chat_dir = self.attachments_dir.join(chat_id);
        let _ = tokio::task::spawn_blocking(move || {
            if chat_dir.exists() {
                if let Err(err) = std::fs::remove_dir_all(&chat_dir) {
                    tracing::warn!(
                        path = %chat_dir.display(),
                        error = %err,
                        "Failed to remove chat attachments directory"
                    );
                }
            }
        })
        .await;
    }
}

fn prepare_incoming_images_sync(
    chat_id: &str,
    incoming: &[SendMessageImageRequest],
) -> Result<Vec<PreparedImage>, AppError> {
    validate_single_segment(chat_id, "chat_id")?;
    let mut prepared = Vec::with_capacity(incoming.len());
    let mut total_bytes: usize = 0;

    for (idx, item) in incoming.iter().enumerate() {
        let (mime_type, ext) = normalize_image_mime(&item.mime_type)?;
        let bytes = decode_image_base64(&item.data_base64, idx)?;
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_TOTAL_ATTACHMENTS_BYTES {
            return Err(AppError::BadRequest(format!(
                "Total attachment size exceeds {MAX_TOTAL_ATTACHMENTS_BYTES}-byte limit"
            )));
        }
        let filename = sanitize_filename(&item.filename, ext, idx);
        let id = Uuid::new_v4().to_string();
        let storage_rel_path = format!("{chat_id}/{id}.{ext}");

        prepared.push(PreparedImage {
            id,
            filename,
            mime_type: mime_type.to_string(),
            storage_rel_path,
            bytes,
        });
    }

    Ok(prepared)
}

/// Validates and normalizes incoming attachment payloads into `(filename, data:<mime>;base64,<b64>)`
/// tuples without writing anything to disk (used by ephemeral endpoints such as Prompter Mode).
pub fn prepare_ephemeral_media_data_urls(
    incoming: &[SendMessageImageRequest],
) -> Result<Vec<(String, String)>, AppError> {
    if incoming.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(incoming.len());
    let mut total_bytes: usize = 0;

    for (idx, item) in incoming.iter().enumerate() {
        let (mime_type, ext) = normalize_image_mime(&item.mime_type)?;
        let bytes = decode_image_base64(&item.data_base64, idx)?;
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_TOTAL_ATTACHMENTS_BYTES {
            return Err(AppError::BadRequest(format!(
                "Total attachment size exceeds {MAX_TOTAL_ATTACHMENTS_BYTES}-byte limit"
            )));
        }
        let filename = sanitize_filename(&item.filename, ext, idx);
        let clean_b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let data_url = format!("data:{mime_type};base64,{clean_b64}");
        out.push((filename, data_url));
    }

    Ok(out)
}

/// Parses a `data:image/<png|jpeg|jpg|webp|gif>;base64,<b64>` data URL into a `PreparedImage`.
pub fn prepare_data_url_image(
    chat_id: &str,
    data_url: &str,
    index: usize,
) -> Result<PreparedImage, AppError> {
    validate_single_segment(chat_id, "chat_id")?;
    let trimmed = data_url.trim();
    if trimmed.len() < 5 || !trimmed[..5].eq_ignore_ascii_case("data:") {
        return Err(AppError::BadRequest(format!(
            "Generated image #{} must start with 'data:'",
            index + 1
        )));
    }

    let rest = &trimmed[5..];
    let lower_rest = rest.to_ascii_lowercase();
    let Some(marker_pos) = lower_rest.find(";base64,") else {
        return Err(AppError::BadRequest(format!(
            "Generated image #{} has malformed data URL (expected ';base64,')",
            index + 1
        )));
    };

    let raw_mime = &rest[..marker_pos];
    let b64_payload = &rest[marker_pos + ";base64,".len()..];
    let (mime_type, ext) = normalize_generated_image_mime(raw_mime)?;
    let bytes = decode_image_base64(b64_payload, index)?;
    let id = Uuid::new_v4().to_string();
    let filename = format!("generated_{}.{ext}", index + 1);
    let storage_rel_path = format!("{chat_id}/{id}.{ext}");

    Ok(PreparedImage {
        id,
        filename,
        mime_type: mime_type.to_string(),
        storage_rel_path,
        bytes,
    })
}

fn normalize_generated_image_mime(raw: &str) -> Result<(&'static str, &'static str), AppError> {
    let base = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Ok(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Ok(("image/jpeg", "jpg")),
        "image/webp" => Ok(("image/webp", "webp")),
        "image/gif" => Ok(("image/gif", "gif")),
        _ => Err(AppError::BadRequest(format!(
            "Unsupported generated image MIME type '{}'; expected PNG, JPEG, WEBP, or GIF",
            raw.trim()
        ))),
    }
}

fn write_prepared_images_sync(
    root: &Path,
    items: &[(String, Vec<u8>)],
) -> Result<(), AppError> {
    let mut written: Vec<PathBuf> = Vec::with_capacity(items.len());

    for (rel_path, bytes) in items {
        let full_path = resolve_safe_rel_path(root, rel_path)?;
        if let Some(parent) = full_path.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                rollback_written_files(&written);
                return Err(AppError::Internal(format!(
                    "Failed to create attachments directory: {err}"
                )));
            }
        }
        if let Err(err) = std::fs::write(&full_path, bytes) {
            rollback_written_files(&written);
            return Err(AppError::Internal(format!(
                "Failed to write attachment file: {err}"
            )));
        }
        written.push(full_path);
    }

    Ok(())
}

fn rollback_written_files(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}

fn normalize_image_mime(raw: &str) -> Result<(&'static str, &'static str), AppError> {
    let base = raw.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    match base.as_str() {
        "image/png" => Ok(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Ok(("image/jpeg", "jpg")),
        "image/webp" => Ok(("image/webp", "webp")),
        "image/gif" => Ok(("image/gif", "gif")),
        "application/pdf" => Ok(("application/pdf", "pdf")),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Ok(("audio/wav", "wav")),
        "audio/mpeg" | "audio/mp3" => Ok(("audio/mpeg", "mp3")),
        "audio/ogg" => Ok(("audio/ogg", "ogg")),
        "audio/flac" | "audio/x-flac" => Ok(("audio/flac", "flac")),
        "audio/mp4" | "audio/x-m4a" | "audio/m4a" => Ok(("audio/mp4", "m4a")),
        "video/mp4" | "video/x-m4v" => Ok(("video/mp4", "mp4")),
        "video/webm" => Ok(("video/webm", "webm")),
        "video/quicktime" | "video/mov" => Ok(("video/quicktime", "mov")),
        _ => Err(AppError::BadRequest(format!(
            "Unsupported attachment MIME type '{}'; supported types are PNG, JPEG, WEBP, GIF, PDF, WAV, MP3, OGG, FLAC, M4A, MP4, WEBM, and MOV",
            raw.trim()
        ))),
    }
}

fn decode_image_base64(raw: &str, idx: usize) -> Result<Vec<u8>, AppError> {
    let trimmed = raw.trim();
    let payload = match trimmed.strip_prefix("data:") {
        Some(rest) => rest
            .split_once(";base64,")
            .map(|(_, data)| data)
            .ok_or_else(|| {
                AppError::BadRequest(format!(
                    "Attachment #{} has malformed data URL (expected ';base64,')",
                    idx + 1
                ))
            })?,
        None => trimmed,
    };

    let clean: String = payload.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return Err(AppError::BadRequest(format!(
            "Attachment #{} data cannot be empty",
            idx + 1
        )));
    }

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .map_err(|err| {
            AppError::BadRequest(format!(
                "Attachment #{} contains invalid base64: {err}",
                idx + 1
            ))
        })?;

    if bytes.is_empty() {
        return Err(AppError::BadRequest(format!(
            "Attachment #{} decoded to zero bytes",
            idx + 1
        )));
    }

    if bytes.len() > MAX_ATTACHMENT_BYTES {
        return Err(AppError::BadRequest(format!(
            "Attachment #{} size ({} bytes) exceeds {MAX_ATTACHMENT_BYTES}-byte limit",
            idx + 1,
            bytes.len()
        )));
    }

    Ok(bytes)
}

fn sanitize_filename(raw: &str, ext: &str, idx: usize) -> String {
    let leaf = raw
        .trim()
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    let cleaned: String = leaf
        .chars()
        .filter(|c| !c.is_control() && *c != '"' && *c != '\0')
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        format!("image_{}.{ext}", idx + 1)
    } else {
        cleaned
    }
}

fn validate_single_segment(segment: &str, label: &str) -> Result<(), AppError> {
    let mut comps = Path::new(segment).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(AppError::BadRequest(format!("Invalid {label}"))),
    }
}

fn resolve_safe_rel_path(root: &Path, rel: &str) -> Result<PathBuf, AppError> {
    let mut out = root.to_path_buf();
    let mut has_segment = false;

    for seg in rel.split(['/', '\\']) {
        if seg.is_empty() {
            continue;
        }
        let mut comps = Path::new(seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(part)), None) => {
                out.push(part);
                has_segment = true;
            }
            _ => {
                return Err(AppError::Internal(format!(
                    "Unsafe attachment path '{rel}'"
                )));
            }
        }
    }

    if !has_segment {
        return Err(AppError::Internal("Empty attachment path".to_string()));
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mime_and_decode_base64_handle_variants() {
        let reqs = vec![
            SendMessageImageRequest {
                filename: "C:\\Users\\test\\pic.jpg".to_string(),
                mime_type: "IMAGE/JPG".to_string(),
                data_base64: "data:image/jpeg;base64,SGVs bG8=".to_string(),
            },
            SendMessageImageRequest {
                filename: "   ".to_string(),
                mime_type: "image/png".to_string(),
                data_base64: "AQID".to_string(),
            },
        ];

        let prepared = prepare_incoming_images_sync("chat-1", &reqs).expect("prepare");
        assert_eq!(prepared.len(), 2);
        assert_eq!(prepared[0].filename, "pic.jpg");
        assert_eq!(prepared[0].mime_type, "image/jpeg");
        assert_eq!(prepared[0].bytes, b"Hello");
        assert!(prepared[0].storage_rel_path.starts_with("chat-1/"));
        assert!(prepared[0].storage_rel_path.ends_with(".jpg"));

        assert_eq!(prepared[1].filename, "image_2.png");
        assert_eq!(prepared[1].mime_type, "image/png");
        assert_eq!(prepared[1].bytes, vec![1, 2, 3]);
    }

    #[test]
    fn normalize_mime_supports_pdf_audio_and_video_attachments() {
        let reqs = vec![
            SendMessageImageRequest {
                filename: "report.pdf".to_string(),
                mime_type: "application/pdf".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"%PDF-1.4"),
            },
            SendMessageImageRequest {
                filename: "clip.wav".to_string(),
                mime_type: "audio/x-wav".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"RIFF1234WAVE"),
            },
            SendMessageImageRequest {
                filename: "song.mp3".to_string(),
                mime_type: "audio/mp3".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"ID3mp3"),
            },
            SendMessageImageRequest {
                filename: "movie.mp4".to_string(),
                mime_type: "video/mp4".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"\x00\x00\x00\x18ftypisom"),
            },
            SendMessageImageRequest {
                filename: "voice.ogg".to_string(),
                mime_type: "audio/ogg".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"OggS"),
            },
            SendMessageImageRequest {
                filename: "lossless.flac".to_string(),
                mime_type: "audio/x-flac".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"fLaC"),
            },
            SendMessageImageRequest {
                filename: "memo.m4a".to_string(),
                mime_type: "audio/x-m4a".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"m4a-data"),
            },
            SendMessageImageRequest {
                filename: "stream.webm".to_string(),
                mime_type: "video/webm".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"\x1A\x45\xDF\xA3"),
            },
            SendMessageImageRequest {
                filename: "screen.mov".to_string(),
                mime_type: "video/quicktime".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"qt-data"),
            },
            SendMessageImageRequest {
                filename: "clip.m4v".to_string(),
                mime_type: "video/x-m4v".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"m4v-data"),
            },
            SendMessageImageRequest {
                filename: "clip2.mov".to_string(),
                mime_type: "video/mov; codecs=\"avc1\"".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"mov2-data"),
            },
        ];

        let prepared = prepare_incoming_images_sync("chat-media", &reqs).expect("prepare media");
        assert_eq!(prepared.len(), 11);

        let expected = [
            ("application/pdf", ".pdf", b"%PDF-1.4".as_slice()),
            ("audio/wav", ".wav", b"RIFF1234WAVE".as_slice()),
            ("audio/mpeg", ".mp3", b"ID3mp3".as_slice()),
            ("video/mp4", ".mp4", b"\x00\x00\x00\x18ftypisom".as_slice()),
            ("audio/ogg", ".ogg", b"OggS".as_slice()),
            ("audio/flac", ".flac", b"fLaC".as_slice()),
            ("audio/mp4", ".m4a", b"m4a-data".as_slice()),
            ("video/webm", ".webm", b"\x1A\x45\xDF\xA3".as_slice()),
            ("video/quicktime", ".mov", b"qt-data".as_slice()),
            ("video/mp4", ".mp4", b"m4v-data".as_slice()),
            ("video/quicktime", ".mov", b"mov2-data".as_slice()),
        ];

        for (item, (mime, ext, raw_bytes)) in prepared.iter().zip(expected.iter()) {
            assert_eq!(item.mime_type, *mime);
            assert!(item.storage_rel_path.starts_with("chat-media/"));
            assert!(item.storage_rel_path.ends_with(ext));
            assert_eq!(item.bytes.as_slice(), *raw_bytes);
        }

        assert_eq!(MAX_ATTACHMENT_BYTES, 50 * 1024 * 1024);
        assert_eq!(MAX_TOTAL_ATTACHMENTS_BYTES, 100 * 1024 * 1024);
    }

    #[test]
    fn rejects_unsupported_mime_and_path_traversal() {
        let bad_mime = vec![SendMessageImageRequest {
            filename: "x.svg".to_string(),
            mime_type: "image/svg+xml".to_string(),
            data_base64: "PHN2Zz4=".to_string(),
        }];
        assert!(matches!(
            prepare_incoming_images_sync("chat-1", &bad_mime),
            Err(AppError::BadRequest(_))
        ));

        assert!(matches!(
            prepare_incoming_images_sync("../escape", &[]),
            Err(AppError::BadRequest(_))
        ));
        assert!(resolve_safe_rel_path(Path::new("/tmp/att"), "../secret.png").is_err());
        assert!(resolve_safe_rel_path(Path::new("/tmp/att"), "chat-1/../../secret.png").is_err());
        assert!(resolve_safe_rel_path(Path::new("/tmp/att"), "chat-1/ok.png").is_ok());
    }

    #[tokio::test]
    async fn write_load_and_cleanup_attachment_files() {
        let root = std::env::temp_dir().join(format!("h2k_att_test_{}", Uuid::new_v4()));
        let db_path = root.join("test.db");
        let att_dir = root.join("attachments");
        let pool = crate::db::init_pool(&db_path).await.expect("init pool");

        let chat = crate::db::chats::create_chat(
            &pool,
            None,
            "gpt-4o".to_string(),
            crate::models::ReasoningLevel::Off,
            None,
        )
        .await
        .expect("create chat");

        let store = AttachmentStore::new(pool.clone(), att_dir.clone());
        let prepared = AttachmentStore::prepare_incoming_images(
            &chat.id,
            &[SendMessageImageRequest {
                filename: "screen.png".to_string(),
                mime_type: "image/png".to_string(),
                data_base64: base64::engine::general_purpose::STANDARD.encode(b"png-bytes"),
            }],
        )
        .await
        .expect("prepare");

        store
            .write_prepared_images(&prepared)
            .await
            .expect("write");

        let saved = crate::db::chats::insert_user_message_with_attachments(
            &pool,
            &chat.id,
            "",
            None,
            &prepared,
        )
        .await
        .expect("insert msg");

        assert_eq!(saved.images.len(), 1);
        let att_id = &saved.images[0].id;
        assert_eq!(saved.images[0].url, format!("/api/attachments/{att_id}"));

        let (mime, fname, bytes) = store
            .load_attachment_bytes_by_id(att_id)
            .await
            .expect("load bytes");
        assert_eq!(mime, "image/png");
        assert_eq!(fname, "screen.png");
        assert_eq!(bytes, b"png-bytes");

        let data_urls = store
            .load_chat_image_data_urls(&chat.id)
            .await
            .expect("load data urls");
        assert_eq!(
            data_urls.get(att_id).map(String::as_str),
            Some("data:image/png;base64,cG5nLWJ5dGVz")
        );

        let meta = store
            .load_chat_attachment_meta(&chat.id)
            .await
            .expect("load meta");
        let entry = meta.get(att_id).expect("resolved meta");
        assert!(entry.disk_path.ends_with(&format!("{att_id}.png")));
        assert!(Path::new(&entry.disk_path).exists());
        assert_eq!(
            entry.estimated_data_url_bytes,
            "data:image/png;base64,cG5nLWJ5dGVz".len()
        );
        assert_eq!(estimate_data_url_bytes("video/mp4", 12_774_797), 17_033_086);
        assert_eq!(estimate_data_url_bytes("audio/wav", 0), "data:audio/wav;base64,".len());
        assert_eq!(estimate_data_url_bytes("audio/wav", 1), "data:audio/wav;base64,".len() + 4);
        assert_eq!(estimate_data_url_bytes("audio/wav", 3), "data:audio/wav;base64,".len() + 4);
        assert_eq!(estimate_data_url_bytes("audio/wav", 4), "data:audio/wav;base64,".len() + 8);

        let subset = store
            .load_chat_image_data_urls_for_ids(&chat.id, &HashSet::from(["nonexistent".to_string()]))
            .await
            .expect("load empty subset");
        assert!(subset.is_empty());

        let exact = store
            .load_chat_image_data_urls_for_ids(&chat.id, &HashSet::from([att_id.clone()]))
            .await
            .expect("load exact subset");
        assert_eq!(exact.len(), 1);
        assert_eq!(
            exact.get(att_id).map(String::as_str),
            Some("data:image/png;base64,cG5nLWJ5dGVz")
        );

        store.cleanup_chat_dir(&chat.id).await;
        assert!(!att_dir.join(&chat.id).exists());

        pool.close().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prepare_data_url_image_parses_supported_types_and_rejects_invalid() {
        let b64 = base64::engine::general_purpose::STANDARD.encode(b"fake-img");
        for (mime, expected_mime, expected_ext) in [
            ("image/png", "image/png", "png"),
            ("image/jpeg", "image/jpeg", "jpg"),
            ("image/jpg", "image/jpeg", "jpg"),
            ("image/webp", "image/webp", "webp"),
            ("image/gif", "image/gif", "gif"),
        ] {
            let url = format!("data:{mime};base64,{b64}");
            let prepared = prepare_data_url_image("chat-gen", &url, 2).expect("should parse");
            assert_eq!(prepared.mime_type, expected_mime);
            assert_eq!(prepared.filename, format!("generated_3.{expected_ext}"));
            assert!(prepared
                .storage_rel_path
                .starts_with(&format!("chat-gen/{}", prepared.id)));
            assert!(prepared
                .storage_rel_path
                .ends_with(&format!(".{expected_ext}")));
            assert_eq!(prepared.bytes, b"fake-img");
        }

        // Reject non-image data URL
        let pdf_url = format!("data:application/pdf;base64,{b64}");
        assert!(matches!(
            prepare_data_url_image("chat-gen", &pdf_url, 0),
            Err(AppError::BadRequest(_))
        ));

        // Reject missing base64 marker
        assert!(matches!(
            prepare_data_url_image("chat-gen", "data:image/png,abc", 0),
            Err(AppError::BadRequest(_))
        ));
    }
}
