use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde_json::Value;

use crate::{
    attachments::{estimate_data_url_bytes, AttachmentStore, PreparedImage},
    llm::client::{MAX_ACTIVE_MEDIA_BYTES, MAX_VIEW_MEDIA_RAW_BYTES},
    models::MessageImageDto,
    tools::job_object::{resolve_tool_path, strip_verbatim_prefix},
};

const MAX_VIEW_IMAGE_BYTES: u64 = MAX_VIEW_MEDIA_RAW_BYTES;
const VIDEO_TARGET_BUDGET_BYTES: f64 = 13_500_000.0;
const VIDEO_CACHE_MAX_AGE_SECS: u64 = 24 * 60 * 60;
const VIDEO_CACHE_MAX_FILES: usize = 30;
const FFPROBE_TIMEOUT_SECS: u64 = 15;
const FFMPEG_TIMEOUT_SECS: u64 = 120;
const FALLBACK_DURATION_SECS: f64 = 120.0;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

fn is_video_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "mp4" | "webm" | "mov"))
        .unwrap_or(false)
}

fn target_audio_kbps(duration_secs: f64) -> u32 {
    if duration_secs.is_finite() && duration_secs > 600.0 {
        48
    } else {
        64
    }
}

fn compute_target_video_kbps(duration_secs: f64) -> (u32, u32) {
    let safe_duration = if duration_secs.is_finite() && duration_secs > 0.0 {
        duration_secs
    } else {
        FALLBACK_DURATION_SECS
    };
    let target_bits = VIDEO_TARGET_BUDGET_BYTES * 8.0;
    let audio_kbps = target_audio_kbps(safe_duration) as f64;
    let video_kbps = ((target_bits / safe_duration) / 1000.0 - audio_kbps)
        .clamp(120.0, 2400.0)
        .round() as u32;
    let max_width = if video_kbps < 350 {
        640
    } else if video_kbps < 900 {
        854
    } else {
        1280
    };
    (video_kbps, max_width)
}

fn video_cache_key(canonical_path: &str, file_size: u64, modified_unix_secs: u64) -> String {
    const FNV_OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const FNV_PRIME: u128 = 0x0000000001000000000000000000013B;

    let mut hash = FNV_OFFSET_BASIS;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= b as u128;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    };
    feed(canonical_path.as_bytes());
    feed(&[0xFF]);
    feed(&file_size.to_le_bytes());
    feed(&modified_unix_secs.to_le_bytes());

    format!("{hash:032x}")
}

fn metadata_modified_unix_secs(meta: &std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn cleanup_video_cache(cache_dir: &Path) {
    let mut entries = match tokio::fs::read_dir(cache_dir).await {
        Ok(rd) => rd,
        Err(_) => return,
    };

    let now = std::time::SystemTime::now();
    let mut kept: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();

    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let age_secs = now
            .duration_since(modified)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if age_secs > VIDEO_CACHE_MAX_AGE_SECS {
            let _ = tokio::fs::remove_file(&path).await;
        } else {
            kept.push((path, modified));
        }
    }

    if kept.len() > VIDEO_CACHE_MAX_FILES {
        kept.sort_by_key(|(_, modified)| *modified);
        let to_remove = kept.len() - VIDEO_CACHE_MAX_FILES;
        for (path, _) in kept.into_iter().take(to_remove) {
            let _ = tokio::fs::remove_file(&path).await;
        }
    }
}

async fn probe_video_duration_secs(src_display_path: &str) -> f64 {
    let mut cmd = tokio::process::Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        src_display_path,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(FFPROBE_TIMEOUT_SECS),
        cmd.output(),
    )
    .await
    {
        Ok(Ok(out)) if out.status.success() => out,
        _ => return FALLBACK_DURATION_SECS,
    };

    let text = String::from_utf8_lossy(&output.stdout);
    match text.trim().parse::<f64>() {
        Ok(secs) if secs.is_finite() && secs > 0.0 => secs,
        _ => FALLBACK_DURATION_SECS,
    }
}

async fn compress_video_for_view_media(
    src_path: &Path,
    src_display_path: &str,
    src_meta: &std::fs::Metadata,
) -> Result<PathBuf, String> {
    let cache_dir = std::env::temp_dir().join("h2k_media_cache");
    tokio::fs::create_dir_all(&cache_dir)
        .await
        .map_err(|e| format!("failed to create media cache dir: {e}"))?;

    cleanup_video_cache(&cache_dir).await;

    let canonical_str = tokio::fs::canonicalize(src_path)
        .await
        .map(|p| strip_verbatim_prefix(&p))
        .unwrap_or_else(|_| src_display_path.to_string());
    let modified_secs = metadata_modified_unix_secs(src_meta);
    let key = video_cache_key(&canonical_str, src_meta.len(), modified_secs);

    let final_path = cache_dir.join(format!("{key}.mp4"));
    if let Ok(cached_meta) = tokio::fs::metadata(&final_path).await {
        if cached_meta.is_file()
            && cached_meta.len() > 0
            && cached_meta.len() <= MAX_VIEW_IMAGE_BYTES
            && estimate_data_url_bytes("video/mp4", cached_meta.len() as usize)
                <= MAX_ACTIVE_MEDIA_BYTES
        {
            return Ok(final_path);
        }
    }

    let duration_secs = probe_video_duration_secs(src_display_path).await;
    let (video_kbps, max_width) = compute_target_video_kbps(duration_secs);
    let audio_kbps = target_audio_kbps(duration_secs);

    let tmp_path = cache_dir.join(format!("{key}.tmp.mp4"));
    let tmp_display = strip_verbatim_prefix(&tmp_path);

    let vf_arg = format!("scale='min({max_width},iw)':-2");
    let bv_arg = format!("{video_kbps}k");
    let bufsize_arg = format!("{}k", video_kbps.saturating_mul(2));
    let ba_arg = format!("{audio_kbps}k");

    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args([
        "-y",
        "-i",
        src_display_path,
        "-vf",
        &vf_arg,
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-b:v",
        &bv_arg,
        "-maxrate",
        &bv_arg,
        "-bufsize",
        &bufsize_arg,
        "-c:a",
        "aac",
        "-b:a",
        &ba_arg,
        "-movflags",
        "+faststart",
        &tmp_display,
    ])
    .stdin(std::process::Stdio::null())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::piped())
    .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(FFMPEG_TIMEOUT_SECS),
        cmd.output(),
    )
    .await
    {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("failed to run ffmpeg: {e}"));
        }
        Err(_) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!("ffmpeg timed out after {FFMPEG_TIMEOUT_SECS}s"));
        }
    };

    if !output.status.success() {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let tail = stderr
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("unknown ffmpeg error")
            .trim();
        return Err(format!(
            "ffmpeg exited with status {}: {tail}",
            output.status
        ));
    }

    let tmp_meta = match tokio::fs::metadata(&tmp_path).await {
        Ok(m) if m.is_file() && m.len() > 0 => m,
        Ok(_) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err("ffmpeg produced an empty output file".to_string());
        }
        Err(e) => {
            return Err(format!("failed to inspect compressed output: {e}"));
        }
    };

    if tmp_meta.len() > MAX_VIEW_IMAGE_BYTES
        || estimate_data_url_bytes("video/mp4", tmp_meta.len() as usize) > MAX_ACTIVE_MEDIA_BYTES
    {
        let out_mib = (tmp_meta.len() as f64) / (1024.0 * 1024.0);
        let _ = tokio::fs::remove_file(&tmp_path).await;
        return Err(format!(
            "compressed output is still too large ({out_mib:.2} MiB)"
        ));
    }

    if let Err(e) = tokio::fs::rename(&tmp_path, &final_path).await {
        let _ = tokio::fs::remove_file(&final_path).await;
        if let Err(e2) = tokio::fs::rename(&tmp_path, &final_path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            return Err(format!(
                "failed to finalize cached video ({e}; retry: {e2})"
            ));
        }
    }

    Ok(final_path)
}

fn format_view_media_size_error(display_path: &str, byte_len: u64) -> String {
    let size_mib = (byte_len as f64) / (1024.0 * 1024.0);
    let raw_limit_mib = MAX_VIEW_IMAGE_BYTES / (1024 * 1024);
    let b64_limit_mib = MAX_ACTIVE_MEDIA_BYTES / (1024 * 1024);
    format!(
        "Cannot view '{display_path}': media size ({byte_len} bytes, {size_mib:.2} MiB) exceeds the {raw_limit_mib} MiB raw ({b64_limit_mib} MiB base64) inline limit. Compress or downscale the file (e.g. ffmpeg lower resolution/bitrate), trim a shorter clip, or extract key frames under {raw_limit_mib} MiB before calling View_Media."
    )
}

/// Attachment payload and inline data URL produced by a successful `View_Image` / `View_Media` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolImageAttachment {
    pub prepared: PreparedImage,
    pub dto: MessageImageDto,
    pub data_url: String,
    pub source_path: Option<String>,
}

/// Complete outcome returned by `exec_view_media` / `exec_view_image` to the tool dispatcher and stream loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewImageOutcome {
    pub output: String,
    pub attachment: ToolImageAttachment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MediaFormatInfo {
    mime_type: &'static str,
    ext: &'static str,
    dimensions: Option<(u32, u32)>,
}

/// Backwards-compatible alias for `exec_view_media`.
#[cfg(test)]
pub async fn exec_view_image(
    cwd: &Path,
    args: &Value,
    chat_id: &str,
    attachments: Option<&AttachmentStore>,
) -> Result<ViewImageOutcome, String> {
    exec_view_media(cwd, args, chat_id, attachments).await
}

/// Reads an image, PDF, audio, or video file, prepares it as a chat attachment,
/// writes it to disk when an `AttachmentStore` is provided, and returns its metadata and data URL.
pub async fn exec_view_media(
    cwd: &Path,
    args: &Value,
    chat_id: &str,
    attachments: Option<&AttachmentStore>,
) -> Result<ViewImageOutcome, String> {
    let raw_path = match args.get("path") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("Invalid 'path': expected a string".to_string()),
        None => return Err("Missing required 'path' argument".to_string()),
    };
    if raw_path.trim().is_empty() {
        return Err("Missing or empty 'path' argument".to_string());
    }

    let resolved = resolve_tool_path(cwd, &raw_path);
    let display_path = strip_verbatim_prefix(&resolved);

    let meta = tokio::fs::metadata(&resolved)
        .await
        .map_err(|e| format!("Cannot access '{display_path}': {e}"))?;
    if meta.is_dir() {
        return Err(format!("Cannot view '{display_path}': path is a directory"));
    }
    if meta.len() == 0 {
        return Err(format!("Cannot view '{display_path}': media file is empty"));
    }
    let original_size = meta.len();
    let is_video_ext = is_video_extension(&resolved);
    let mut compressed_from_bytes: Option<u64> = None;
    let mut read_path = resolved.clone();

    if original_size > MAX_VIEW_IMAGE_BYTES {
        if is_video_ext {
            match compress_video_for_view_media(&resolved, &display_path, &meta).await {
                Ok(cached_path) => {
                    read_path = cached_path;
                    compressed_from_bytes = Some(original_size);
                }
                Err(reason) => {
                    return Err(format!(
                        "{} Auto-compression failed: {reason}",
                        format_view_media_size_error(&display_path, original_size)
                    ));
                }
            }
        } else {
            return Err(format_view_media_size_error(&display_path, original_size));
        }
    }

    let mut bytes = tokio::fs::read(&read_path)
        .await
        .map_err(|e| format!("Failed to read '{display_path}': {e}"))?;
    if bytes.is_empty() {
        return Err(format!("Cannot view '{display_path}': media file is empty"));
    }
    if (bytes.len() as u64) > MAX_VIEW_IMAGE_BYTES {
        return Err(format_view_media_size_error(
            &display_path,
            bytes.len() as u64,
        ));
    }

    let mut info = detect_media_format(&bytes, &read_path).ok_or_else(|| {
        format!(
            "Unsupported media format for '{display_path}': supported formats are PNG, JPEG, WEBP, GIF, PDF, WAV, MP3, OGG, FLAC, M4A, MP4, WEBM, and MOV"
        )
    })?;

    if estimate_data_url_bytes(info.mime_type, bytes.len()) > MAX_ACTIVE_MEDIA_BYTES {
        if is_video_ext && compressed_from_bytes.is_none() {
            match compress_video_for_view_media(&resolved, &display_path, &meta).await {
                Ok(cached_path) => {
                    let compressed_bytes = tokio::fs::read(&cached_path)
                        .await
                        .map_err(|e| format!("Failed to read compressed '{display_path}': {e}"))?;
                    if compressed_bytes.is_empty() {
                        return Err(format!(
                            "{} Auto-compression failed: compressed output is empty",
                            format_view_media_size_error(&display_path, original_size)
                        ));
                    }
                    let compressed_info =
                        detect_media_format(&compressed_bytes, &cached_path).ok_or_else(|| {
                            format!(
                                "{} Auto-compression failed: unsupported compressed output format",
                                format_view_media_size_error(&display_path, original_size)
                            )
                        })?;
                    if (compressed_bytes.len() as u64) > MAX_VIEW_IMAGE_BYTES
                        || estimate_data_url_bytes(
                            compressed_info.mime_type,
                            compressed_bytes.len(),
                        ) > MAX_ACTIVE_MEDIA_BYTES
                    {
                        return Err(format!(
                            "{} Auto-compression failed: compressed output still exceeds inline limit",
                            format_view_media_size_error(&display_path, original_size)
                        ));
                    }
                    bytes = compressed_bytes;
                    info = compressed_info;
                    compressed_from_bytes = Some(original_size);
                }
                Err(reason) => {
                    return Err(format!(
                        "{} Auto-compression failed: {reason}",
                        format_view_media_size_error(&display_path, original_size)
                    ));
                }
            }
        } else {
            return Err(format_view_media_size_error(
                &display_path,
                bytes.len() as u64,
            ));
        }
    }

    let byte_len = bytes.len();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    let data_url = format!("data:{};base64,{b64}", info.mime_type);

    let leaf_name = resolved
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("media");
    let prepared = AttachmentStore::create_disk_prepared_image(
        chat_id,
        leaf_name,
        info.mime_type,
        info.ext,
        bytes,
    )
    .map_err(|err| err.to_string())?;

    if let Some(store) = attachments {
        store
            .write_prepared_images(std::slice::from_ref(&prepared))
            .await
            .map_err(|err| err.to_string())?;
        store.register_pending_images(std::slice::from_ref(&prepared));
    }

    let dto = MessageImageDto {
        id: prepared.id.clone(),
        filename: prepared.filename.clone(),
        mime_type: prepared.mime_type.clone(),
        url: AttachmentStore::attachment_url(&prepared.id),
    };

    let output = if info.mime_type.starts_with("image/") {
        let dim_text = match info.dimensions {
            Some((w, h)) => format!("{w}x{h}, "),
            None => String::new(),
        };
        format!(
            "Loaded image: {display_path} ({}, {dim_text}{byte_len} bytes). Visual content is attached below.",
            info.mime_type
        )
    } else {
        let compression_note = match compressed_from_bytes {
            Some(orig_bytes) => {
                let orig_mib = (orig_bytes as f64) / (1024.0 * 1024.0);
                let comp_mib = (byte_len as f64) / (1024.0 * 1024.0);
                format!(" [Auto-compressed from {orig_mib:.1} MiB to {comp_mib:.1} MiB via ffmpeg]")
            }
            None => String::new(),
        };
        format!(
            "Loaded media: {display_path} ({}, {byte_len} bytes).{compression_note} Media content is attached below.",
            info.mime_type
        )
    };

    Ok(ViewImageOutcome {
        output,
        attachment: ToolImageAttachment {
            prepared,
            dto,
            data_url,
            source_path: Some(display_path),
        },
    })
}

fn detect_media_format(bytes: &[u8], path: &Path) -> Option<MediaFormatInfo> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some(MediaFormatInfo {
            mime_type: "image/png",
            ext: "png",
            dimensions: parse_png_dimensions(bytes),
        });
    }

    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some(MediaFormatInfo {
            mime_type: "image/gif",
            ext: "gif",
            dimensions: parse_gif_dimensions(bytes),
        });
    }

    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(MediaFormatInfo {
            mime_type: "image/webp",
            ext: "webp",
            dimensions: parse_webp_dimensions(bytes),
        });
    }

    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some(MediaFormatInfo {
            mime_type: "image/jpeg",
            ext: "jpg",
            dimensions: parse_jpeg_dimensions(bytes),
        });
    }

    let pdf_scan_len = bytes.len().min(1024);
    if bytes[..pdf_scan_len].windows(5).any(|w| w == b"%PDF-") {
        return Some(MediaFormatInfo {
            mime_type: "application/pdf",
            ext: "pdf",
            dimensions: None,
        });
    }

    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some(MediaFormatInfo {
            mime_type: "audio/wav",
            ext: "wav",
            dimensions: None,
        });
    }

    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        return Some(MediaFormatInfo {
            mime_type: "audio/ogg",
            ext: "ogg",
            dimensions: None,
        });
    }

    if bytes.len() >= 4 && &bytes[..4] == b"fLaC" {
        return Some(MediaFormatInfo {
            mime_type: "audio/flac",
            ext: "flac",
            dimensions: None,
        });
    }

    if bytes.len() >= 4 && bytes[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some(MediaFormatInfo {
            mime_type: "video/webm",
            ext: "webm",
            dimensions: None,
        });
    }

    let ext_lower = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let is_id3 = bytes.len() >= 3 && &bytes[..3] == b"ID3";
    let is_raw_mp3 = ext_lower == "mp3"
        && bytes.len() >= 2
        && bytes[0] == 0xFF
        && (bytes[1] & 0xE0) == 0xE0
        && (bytes[1] & 0x18) != 0x08
        && (bytes[1] & 0x06) != 0x00;
    if is_id3 || is_raw_mp3 {
        return Some(MediaFormatInfo {
            mime_type: "audio/mpeg",
            ext: "mp3",
            dimensions: None,
        });
    }

    let is_ftyp = bytes.len() >= 12 && &bytes[4..8] == b"ftyp";
    let is_qt_atom = ext_lower == "mov"
        && bytes.len() >= 8
        && matches!(&bytes[4..8], b"moov" | b"mdat" | b"wide" | b"free");
    if is_ftyp || is_qt_atom {
        let brand = if bytes.len() >= 12 {
            &bytes[8..12]
        } else {
            &[][..]
        };
        if (is_ftyp && (brand == b"M4A " || brand == b"M4B ")) || ext_lower == "m4a" {
            return Some(MediaFormatInfo {
                mime_type: "audio/mp4",
                ext: "m4a",
                dimensions: None,
            });
        }
        if (is_ftyp && brand == b"qt  ") || ext_lower == "mov" {
            return Some(MediaFormatInfo {
                mime_type: "video/quicktime",
                ext: "mov",
                dimensions: None,
            });
        }
        return Some(MediaFormatInfo {
            mime_type: "video/mp4",
            ext: "mp4",
            dimensions: None,
        });
    }

    None
}

fn parse_png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    (width > 0 && height > 0).then_some((width, height))
}

fn parse_gif_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 10 {
        return None;
    }
    let width = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let height = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    (width > 0 && height > 0).then_some((width, height))
}

fn parse_webp_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 20 {
        return None;
    }
    match &bytes[12..16] {
        b"VP8X" if bytes.len() >= 30 => {
            let width = 1 + (bytes[24] as u32 | ((bytes[25] as u32) << 8) | ((bytes[26] as u32) << 16));
            let height = 1 + (bytes[27] as u32 | ((bytes[28] as u32) << 8) | ((bytes[29] as u32) << 16));
            Some((width, height))
        }
        b"VP8L" if bytes.len() >= 25 && bytes[20] == 0x2F => {
            let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            let width = (bits & 0x3FFF) + 1;
            let height = ((bits >> 14) & 0x3FFF) + 1;
            Some((width, height))
        }
        b"VP8 " if bytes.len() >= 30 && &bytes[23..26] == b"\x9d\x01\x2a" => {
            let width = (u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF) as u32;
            let height = (u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF) as u32;
            (width > 0 && height > 0).then_some((width, height))
        }
        _ => None,
    }
}

fn parse_jpeg_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let mut pos = 2;
    while pos < bytes.len() {
        while pos < bytes.len() && bytes[pos] != 0xFF {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == 0xFF {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }

        let marker = bytes[pos];
        pos += 1;

        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        if pos + 2 > bytes.len() {
            break;
        }

        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            break;
        }

        let is_sof = matches!(
            marker,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
        );
        if is_sof && seg_len >= 7 {
            let height = u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]) as u32;
            let width = u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
            return (width > 0 && height > 0).then_some((width, height));
        }

        pos += seg_len;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;
    use uuid::Uuid;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("h2k_img_tool_{}", Uuid::new_v4()));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[tokio::test]
    async fn view_image_loads_supported_formats_and_parses_dimensions() {
        let dir = TempDir::new();

        // 1x1 PNG (standard 68-byte test pixel)
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==")
            .unwrap();
        let png_path = dir.path.join("shot.png");
        tokio::fs::write(&png_path, &png_bytes).await.unwrap();

        let png_res = exec_view_image(&dir.path, &json!({ "path": "shot.png" }), "chat-1", None)
            .await
            .expect("load png");
        assert!(png_res.output.contains("image/png"));
        assert!(png_res.output.contains("1x1"));
        assert!(png_res.attachment.data_url.starts_with("data:image/png;base64,"));
        assert_eq!(png_res.attachment.prepared.bytes, png_bytes);
        assert_eq!(png_res.attachment.dto.filename, "shot.png");

        // 1x1 GIF
        let gif_bytes = base64::engine::general_purpose::STANDARD
            .decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")
            .unwrap();
        tokio::fs::write(dir.path.join("anim.gif"), &gif_bytes)
            .await
            .unwrap();
        let gif_res = exec_view_image(&dir.path, &json!({ "path": "anim.gif" }), "chat-1", None)
            .await
            .expect("load gif");
        assert!(gif_res.output.contains("image/gif"));
        assert!(gif_res.output.contains("1x1"));
        assert!(gif_res.attachment.data_url.starts_with("data:image/gif;base64,"));

        // Synthetic WEBP VP8X header (320x240)
        let mut webp_bytes = Vec::new();
        webp_bytes.extend_from_slice(b"RIFF");
        webp_bytes.extend_from_slice(&22u32.to_le_bytes());
        webp_bytes.extend_from_slice(b"WEBP");
        webp_bytes.extend_from_slice(b"VP8X");
        webp_bytes.extend_from_slice(&10u32.to_le_bytes());
        webp_bytes.extend_from_slice(&[0u8; 4]);
        let w_minus_1 = 319u32;
        let h_minus_1 = 239u32;
        webp_bytes.extend_from_slice(&[
            (w_minus_1 & 0xFF) as u8,
            ((w_minus_1 >> 8) & 0xFF) as u8,
            ((w_minus_1 >> 16) & 0xFF) as u8,
            (h_minus_1 & 0xFF) as u8,
            ((h_minus_1 >> 8) & 0xFF) as u8,
            ((h_minus_1 >> 16) & 0xFF) as u8,
        ]);
        tokio::fs::write(dir.path.join("pic.webp"), &webp_bytes)
            .await
            .unwrap();
        let webp_res = exec_view_image(&dir.path, &json!({ "path": "pic.webp" }), "chat-1", None)
            .await
            .expect("load webp");
        assert!(webp_res.output.contains("image/webp"));
        assert!(webp_res.output.contains("320x240"));

        // Minimal JPEG with SOF0 (640x480)
        let jpeg_bytes = vec![
            0xFF, 0xD8, // SOI
            0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, // APP0
            0xFF, 0xC0, 0x00, 0x0B, 0x08, // SOF0 len=11, precision=8
            0x01, 0xE0, // height = 480
            0x02, 0x80, // width = 640
            0x01, 0x01, 0x11, 0x00, // component
            0xFF, 0xD9, // EOI
        ];
        tokio::fs::write(dir.path.join("photo.jpeg"), &jpeg_bytes)
            .await
            .unwrap();
        let jpg_res = exec_view_image(&dir.path, &json!({ "path": "photo.jpeg" }), "chat-1", None)
            .await
            .expect("load jpeg");
        assert!(jpg_res.output.contains("image/jpeg"));
        assert!(jpg_res.output.contains("640x480"));
    }

    #[tokio::test]
    async fn view_image_rejects_unsupported_missing_dir_and_empty_files() {
        let dir = TempDir::new();

        let missing = exec_view_image(&dir.path, &json!({ "path": "nope.png" }), "chat-1", None)
            .await
            .unwrap_err();
        assert!(missing.contains("Cannot access"));

        let is_dir = exec_view_image(&dir.path, &json!({ "path": "." }), "chat-1", None)
            .await
            .unwrap_err();
        assert!(is_dir.contains("path is a directory"));

        tokio::fs::write(dir.path.join("empty.png"), b"").await.unwrap();
        let empty = exec_view_image(&dir.path, &json!({ "path": "empty.png" }), "chat-1", None)
            .await
            .unwrap_err();
        assert!(empty.contains("empty"));

        tokio::fs::write(dir.path.join("fake.png"), b"not really a png")
            .await
            .unwrap();
        let bad = exec_view_image(&dir.path, &json!({ "path": "fake.png" }), "chat-1", None)
            .await
            .unwrap_err();
        assert!(bad.contains("Unsupported"));

        tokio::fs::write(dir.path.join("bmp.bmp"), b"BM\x00\x00\x00\x00")
            .await
            .unwrap();
        let bmp_err = exec_view_image(&dir.path, &json!({ "path": "bmp.bmp" }), "chat-1", None)
            .await
            .unwrap_err();
        assert!(bmp_err.contains("Unsupported"));
    }

    #[tokio::test]
    async fn view_media_loads_pdf_audio_and_video_formats() {
        let dir = TempDir::new();

        // PDF (with leading offset within first 1024 bytes)
        let mut pdf_bytes = vec![b' '; 16];
        pdf_bytes.extend_from_slice(b"%PDF-1.7\n%test");
        tokio::fs::write(dir.path.join("doc.pdf"), &pdf_bytes)
            .await
            .unwrap();
        let pdf_res = exec_view_media(&dir.path, &json!({ "path": "doc.pdf" }), "chat-1", None)
            .await
            .expect("load pdf");
        assert!(pdf_res.output.contains("Loaded media:"));
        assert!(pdf_res.output.contains("application/pdf"));
        assert!(pdf_res
            .attachment
            .data_url
            .starts_with("data:application/pdf;base64,"));
        assert_eq!(pdf_res.attachment.prepared.mime_type, "application/pdf");
        assert!(pdf_res.attachment.prepared.storage_rel_path.ends_with(".pdf"));

        // WAV (RIFF....WAVE)
        let mut wav_bytes = Vec::new();
        wav_bytes.extend_from_slice(b"RIFF");
        wav_bytes.extend_from_slice(&36u32.to_le_bytes());
        wav_bytes.extend_from_slice(b"WAVEfmt ");
        tokio::fs::write(dir.path.join("sound.wav"), &wav_bytes)
            .await
            .unwrap();
        let wav_res = exec_view_media(&dir.path, &json!({ "path": "sound.wav" }), "chat-1", None)
            .await
            .expect("load wav");
        assert!(wav_res.output.contains("Loaded media:"));
        assert!(wav_res.output.contains("audio/wav"));
        assert!(wav_res
            .attachment
            .data_url
            .starts_with("data:audio/wav;base64,"));

        // MP3 (ID3 tag + raw MPEG frame sync with .mp3 extension)
        tokio::fs::write(dir.path.join("tagged.mp3"), b"ID3\x03\x00\x00\x00\x00\x00\x00")
            .await
            .unwrap();
        let mp3_id3 = exec_view_media(&dir.path, &json!({ "path": "tagged.mp3" }), "chat-1", None)
            .await
            .expect("load id3 mp3");
        assert!(mp3_id3.output.contains("audio/mpeg"));

        tokio::fs::write(dir.path.join("raw.mp3"), [0xFF, 0xFB, 0x90, 0x00])
            .await
            .unwrap();
        let mp3_raw = exec_view_media(&dir.path, &json!({ "path": "raw.mp3" }), "chat-1", None)
            .await
            .expect("load raw mp3");
        assert!(mp3_raw.output.contains("audio/mpeg"));
        assert!(mp3_raw
            .attachment
            .data_url
            .starts_with("data:audio/mpeg;base64,"));

        // OGG & FLAC
        tokio::fs::write(dir.path.join("voice.ogg"), b"OggS\x00\x02")
            .await
            .unwrap();
        let ogg_res = exec_view_media(&dir.path, &json!({ "path": "voice.ogg" }), "chat-1", None)
            .await
            .expect("load ogg");
        assert!(ogg_res.output.contains("audio/ogg"));

        tokio::fs::write(dir.path.join("track.flac"), b"fLaC\x00\x00\x00\x22")
            .await
            .unwrap();
        let flac_res = exec_view_media(&dir.path, &json!({ "path": "track.flac" }), "chat-1", None)
            .await
            .expect("load flac");
        assert!(flac_res.output.contains("audio/flac"));

        // WEBM (EBML header)
        tokio::fs::write(dir.path.join("clip.webm"), [0x1A, 0x45, 0xDF, 0xA3, 0x9F])
            .await
            .unwrap();
        let webm_res = exec_view_media(&dir.path, &json!({ "path": "clip.webm" }), "chat-1", None)
            .await
            .expect("load webm");
        assert!(webm_res.output.contains("video/webm"));
        assert!(webm_res
            .attachment
            .data_url
            .starts_with("data:video/webm;base64,"));

        // ISO BMFF: MP4, M4A, MOV
        tokio::fs::write(dir.path.join("video.mp4"), b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00")
            .await
            .unwrap();
        let mp4_res = exec_view_media(&dir.path, &json!({ "path": "video.mp4" }), "chat-1", None)
            .await
            .expect("load mp4");
        assert!(mp4_res.output.contains("video/mp4"));
        assert!(mp4_res
            .attachment
            .data_url
            .starts_with("data:video/mp4;base64,"));

        tokio::fs::write(dir.path.join("audio.m4a"), b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00")
            .await
            .unwrap();
        let m4a_res = exec_view_media(&dir.path, &json!({ "path": "audio.m4a" }), "chat-1", None)
            .await
            .expect("load m4a");
        assert!(m4a_res.output.contains("audio/mp4"));
        assert!(m4a_res.attachment.prepared.storage_rel_path.ends_with(".m4a"));

        tokio::fs::write(dir.path.join("capture.mov"), b"\x00\x00\x00\x14ftypqt  \x00\x00\x00\x00")
            .await
            .unwrap();
        let mov_res = exec_view_media(&dir.path, &json!({ "path": "capture.mov" }), "chat-1", None)
            .await
            .expect("load mov");
        assert!(mov_res.output.contains("video/quicktime"));
        assert!(mov_res.attachment.prepared.storage_rel_path.ends_with(".mov"));

        tokio::fs::write(dir.path.join("atom.mov"), b"\x00\x00\x00\x10moov\x00\x00\x00\x08")
            .await
            .unwrap();
        let mov_atom_res = exec_view_media(&dir.path, &json!({ "path": "atom.mov" }), "chat-1", None)
            .await
            .expect("load mov atom");
        assert!(mov_atom_res.output.contains("video/quicktime"));
    }

    #[tokio::test]
    async fn view_image_writes_and_serves_pending_attachment_then_cleans_up() {
        let dir = TempDir::new();
        let db_path = dir.path.join("test.db");
        let att_dir = dir.path.join("attachments");
        let pool = crate::db::init_pool(&db_path).await.unwrap();
        let chat = crate::db::chats::create_chat(
            &pool,
            None,
            "gpt-4o".to_string(),
            crate::models::ReasoningLevel::Off,
            None,
        )
        .await
        .unwrap();

        let store = AttachmentStore::new(pool.clone(), att_dir.clone());
        let png_bytes = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==")
            .unwrap();
        let img_file = dir.path.join("live.png");
        tokio::fs::write(&img_file, &png_bytes).await.unwrap();

        let outcome = exec_view_image(&dir.path, &json!({ "path": "live.png" }), &chat.id, Some(&store))
            .await
            .expect("view image");

        let (mime, fname, served) = store
            .load_attachment_bytes_by_id(&outcome.attachment.dto.id)
            .await
            .expect("pending attachment should be servable immediately");
        assert_eq!(mime, "image/png");
        assert_eq!(fname, "live.png");
        assert_eq!(served, png_bytes);

        store
            .cleanup_pending_and_files(std::slice::from_ref(&outcome.attachment.prepared))
            .await;
        assert!(store
            .load_attachment_bytes_by_id(&outcome.attachment.dto.id)
            .await
            .is_err());

        pool.close().await;
    }

    #[tokio::test]
    async fn view_media_rejects_oversized_file_over_18mib_with_compression_hint() {
        let dir = TempDir::new();

        // > 18 MiB raw rejected immediately on metadata before reading into memory.
        let huge_path = dir.path.join("huge.mp4");
        let file = std::fs::File::create(&huge_path).unwrap();
        file.set_len(MAX_VIEW_IMAGE_BYTES + 1).unwrap();
        drop(file);

        let err = exec_view_media(&dir.path, &json!({ "path": "huge.mp4" }), "chat-1", None)
            .await
            .unwrap_err();
        assert!(err.contains("18 MiB raw"));
        assert!(err.contains("24 MiB base64"));
        assert!(err.to_lowercase().contains("compress"));
        assert!(err.to_lowercase().contains("frame"));

        // Exact 18 MiB raw whose data:<mime>;base64, prefix pushes total over 24 MiB is also rejected
        // so View_Media can never accept a file that prune_old_media_attachments would immediately drop.
        let edge_path = dir.path.join("edge_18m.mp4");
        let mut edge_bytes = vec![0u8; MAX_VIEW_IMAGE_BYTES as usize];
        let mp4_hdr = b"\x00\x00\x00\x18ftypisom\x00\x00\x02\x00";
        edge_bytes[..mp4_hdr.len()].copy_from_slice(mp4_hdr);
        tokio::fs::write(&edge_path, &edge_bytes).await.unwrap();

        let edge_err =
            exec_view_media(&dir.path, &json!({ "path": "edge_18m.mp4" }), "chat-1", None)
                .await
                .unwrap_err();
        assert!(edge_err.contains("18 MiB raw"));
        assert!(edge_err.contains("24 MiB base64"));
    }

    #[test]
    fn compute_target_video_kbps_scales_bitrate_and_resolution_by_duration() {
        // Short clip (10s): clamps to max 2400 kbps, 720p (1280)
        assert_eq!(compute_target_video_kbps(10.0), (2400, 1280));

        // 100s clip: (13_500_000 * 8 / 100) / 1000 - 64 = 1080 - 64 = 1016 kbps >= 900 -> 1280
        assert_eq!(compute_target_video_kbps(100.0), (1016, 1280));

        // 200s clip: (108_000_000 / 200) / 1000 - 64 = 540 - 64 = 476 kbps (350..900) -> 854
        assert_eq!(compute_target_video_kbps(200.0), (476, 854));

        // 400s clip: (108_000_000 / 400) / 1000 - 64 = 270 - 64 = 206 kbps < 350 -> 640
        assert_eq!(compute_target_video_kbps(400.0), (206, 640));

        // Very long clip (>600s, audio=48 kbps): clamps to min 120 kbps, 640
        assert_eq!(compute_target_video_kbps(3600.0), (120, 640));
        assert_eq!(target_audio_kbps(600.0), 64);
        assert_eq!(target_audio_kbps(601.0), 48);

        // Invalid/zero/NaN duration falls back to 120s: (108_000_000 / 120) / 1000 - 64 = 836 -> 854
        assert_eq!(compute_target_video_kbps(0.0), (836, 854));
        assert_eq!(compute_target_video_kbps(-5.0), (836, 854));
        assert_eq!(compute_target_video_kbps(f64::NAN), (836, 854));
    }

    #[test]
    fn is_video_extension_detects_supported_video_extensions_case_insensitively() {
        assert!(is_video_extension(Path::new("clip.mp4")));
        assert!(is_video_extension(Path::new("CLIP.MP4")));
        assert!(is_video_extension(Path::new("recording.webm")));
        assert!(is_video_extension(Path::new("capture.MOV")));
        assert!(!is_video_extension(Path::new("photo.png")));
        assert!(!is_video_extension(Path::new("audio.m4a")));
        assert!(!is_video_extension(Path::new("doc.pdf")));
        assert!(!is_video_extension(Path::new("noext")));
    }

    #[test]
    fn video_cache_key_is_deterministic_and_sensitive_to_inputs() {
        let k1 = video_cache_key(r"C:\videos\demo.mp4", 25_000_000, 1_700_000_000);
        let k2 = video_cache_key(r"C:\videos\demo.mp4", 25_000_000, 1_700_000_000);
        assert_eq!(k1, k2);
        assert_eq!(k1.len(), 32);

        let diff_path = video_cache_key(r"C:\videos\demo2.mp4", 25_000_000, 1_700_000_000);
        let diff_size = video_cache_key(r"C:\videos\demo.mp4", 25_000_001, 1_700_000_000);
        let diff_mtime = video_cache_key(r"C:\videos\demo.mp4", 25_000_000, 1_700_000_001);
        assert_ne!(k1, diff_path);
        assert_ne!(k1, diff_size);
        assert_ne!(k1, diff_mtime);
    }
}
