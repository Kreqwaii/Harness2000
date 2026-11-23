use std::{
    collections::HashSet,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::ServeFile;
use url::Url;

use crate::{
    db,
    error::AppError,
    models::FileReadResponse,
    state::AppState,
    tools::job_object::{default_workspace_dir, resolve_tool_path, strip_verbatim_prefix},
};

const MAX_VIEWER_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_PREVIEW_REWRITE_BYTES: u64 = 10 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8192;
const PREVIEW_API_PREFIX: &str = "/api/files/preview/";

#[derive(Debug, Deserialize)]
pub struct ReadFileQuery {
    pub path: String,
    pub chat_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PreviewFileQuery {
    pub root: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct RevealFileRequest {
    pub path: String,
    pub chat_id: Option<String>,
}

/// Reads a local file for the side file viewer (`GET /api/files/read?path=...&chat_id=...`).
pub async fn read_file_for_viewer(
    State(state): State<AppState>,
    Query(query): Query<ReadFileQuery>,
) -> Result<Json<FileReadResponse>, AppError> {
    let cleaned_path = parse_viewer_path(&query.path)?;
    let base_dir = resolve_base_dir(&state, query.chat_id.as_deref()).await;
    let resolved = resolve_tool_path(&base_dir, &cleaned_path);

    Ok(Json(read_viewer_file_from_disk(&resolved).await))
}

/// Opens Windows Explorer at the file (selected) or folder (`POST /api/files/reveal`).
pub async fn reveal_file_in_explorer(
    State(state): State<AppState>,
    Json(req): Json<RevealFileRequest>,
) -> Result<Json<serde_json::Value>, AppError> {
    let cleaned_path = parse_viewer_path(&req.path)?;
    let base_dir = resolve_base_dir(&state, req.chat_id.as_deref()).await;
    let resolved = resolve_tool_path(&base_dir, &cleaned_path);
    let (target_path, select_item) = resolve_reveal_target(&resolved).await?;

    let target_for_log = target_path.clone();
    tokio::task::spawn_blocking(move || super::reveal_path_in_explorer(&target_path, select_item))
        .await
        .map_err(|err| AppError::Internal(format!("Reveal file task failed: {err}")))?
        .map_err(|err| {
            tracing::error!(
                path = %target_for_log.display(),
                error = %err,
                "Failed to reveal path in Explorer"
            );
            AppError::Internal(err)
        })?;

    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn resolve_reveal_target(resolved: &Path) -> Result<(PathBuf, bool), AppError> {
    if let Ok(meta) = tokio::fs::metadata(resolved).await {
        return Ok((resolved.to_path_buf(), !meta.is_dir()));
    }

    if let Some(parent) = resolved.parent() {
        if let Ok(meta) = tokio::fs::metadata(parent).await {
            if meta.is_dir() {
                return Ok((parent.to_path_buf(), false));
            }
        }
    }

    Err(AppError::NotFound(format!(
        "Path does not exist: {}",
        resolved.display()
    )))
}

async fn resolve_base_dir(state: &AppState, chat_id: Option<&str>) -> PathBuf {
    if let Some(chat_id) = chat_id.map(str::trim).filter(|id| !id.is_empty()) {
        if let Ok(chat) = db::chats::get_chat(&state.db, chat_id).await {
            if let Some(project_id) = chat.project_id.as_deref() {
                if let Ok(project) = db::projects::get_project(&state.db, project_id).await {
                    let trimmed = project.path.trim();
                    if !trimmed.is_empty() {
                        return PathBuf::from(trimmed);
                    }
                }
            }
        }
    }

    default_workspace_dir()
}

/// Normalizes a viewer path query parameter (supports `file://` URIs, UTF-8 percent-encoding,
/// Windows `/C:/...` URI prefixes, and trailing `#L10` / `#L10-L25` line fragments).
pub(crate) fn parse_viewer_path(raw: &str) -> Result<String, AppError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(AppError::BadRequest("path is required".into()));
    }

    let without_fragment = strip_line_fragment(trimmed);

    let normalized = if let Some(rest) = strip_file_scheme(without_fragment) {
        let rest = strip_localhost_authority(rest);
        let decoded = percent_decode_utf8(rest);
        strip_windows_uri_leading_slash(&decoded).to_string()
    } else {
        without_fragment.to_string()
    };

    let final_path = normalized.trim();
    if final_path.is_empty() {
        return Err(AppError::BadRequest("path is required".into()));
    }

    Ok(final_path.to_string())
}

fn strip_file_scheme(s: &str) -> Option<&str> {
    if s.len() >= 7 && s[..7].eq_ignore_ascii_case("file://") {
        Some(&s[7..])
    } else {
        None
    }
}

fn strip_localhost_authority(s: &str) -> &str {
    if s.len() >= 10 && s[..10].eq_ignore_ascii_case("localhost/") {
        &s[9..]
    } else {
        s
    }
}

fn strip_windows_uri_leading_slash(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        &s[1..]
    } else {
        s
    }
}

fn strip_line_fragment(s: &str) -> &str {
    let Some(hash_idx) = s.rfind('#') else {
        return s;
    };
    let frag = &s[hash_idx + 1..];
    if is_line_fragment(frag) {
        &s[..hash_idx]
    } else {
        s
    }
}

fn is_line_fragment(frag: &str) -> bool {
    let Some(rest) = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')) else {
        return false;
    };
    if let Some((start, end)) = rest.split_once('-') {
        let end = end.strip_prefix('L').or_else(|| end.strip_prefix('l')).unwrap_or(end);
        !start.is_empty()
            && start.bytes().all(|b| b.is_ascii_digit())
            && !end.is_empty()
            && end.bytes().all(|b| b.is_ascii_digit())
    } else {
        !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())
    }
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }

    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Detects syntax highlighting language ID and whether the file should be rendered as Markdown.
pub(crate) fn detect_language(path: &Path) -> (&'static str, bool) {
    if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
        let lower_name = name.to_ascii_lowercase();
        match lower_name.as_str() {
            "dockerfile" => return ("dockerfile", false),
            "makefile" => return ("makefile", false),
            "cmakelists.txt" => return ("cmake", false),
            ".env" => return ("ini", false),
            _ => {}
        }
        if lower_name.starts_with(".env.") {
            return ("ini", false);
        }
    }

    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return ("plaintext", false);
    };

    match ext.to_ascii_lowercase().as_str() {
        "md" | "markdown" | "mdx" => ("markdown", true),
        "txt" | "log" | "text" => ("plaintext", false),
        "rs" => ("rust", false),
        "ts" => ("typescript", false),
        "tsx" => ("tsx", false),
        "js" | "mjs" | "cjs" => ("javascript", false),
        "jsx" => ("jsx", false),
        "py" | "pyw" => ("python", false),
        "json" | "jsonc" => ("json", false),
        "css" | "scss" | "less" => ("css", false),
        "html" | "htm" | "svg" | "xml" => ("xml", false),
        "sql" => ("sql", false),
        "sh" | "bash" | "zsh" => ("bash", false),
        "ps1" | "psm1" | "psd1" => ("powershell", false),
        "bat" | "cmd" => ("dos", false),
        "yaml" | "yml" => ("yaml", false),
        "toml" | "ini" | "cfg" | "conf" | "env" => ("ini", false),
        "c" | "h" => ("c", false),
        "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => ("cpp", false),
        "cs" => ("csharp", false),
        "go" => ("go", false),
        "java" => ("java", false),
        "kt" | "kts" => ("kotlin", false),
        "swift" => ("swift", false),
        "lua" | "luau" => ("lua", false),
        "php" => ("php", false),
        "rb" => ("ruby", false),
        "diff" | "patch" => ("diff", false),
        "dockerfile" => ("dockerfile", false),
        _ => ("plaintext", false),
    }
}

async fn read_viewer_file_from_disk(resolved: &Path) -> FileReadResponse {
    let display_path = strip_verbatim_prefix(resolved);
    let display_p = Path::new(&display_path);
    let file_name = display_p
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| display_path.clone());
    let directory = display_p
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (language, is_markdown) = detect_language(display_p);
    let is_html = is_html_file(display_p);

    let make = |status: &str,
                content: Option<String>,
                size_bytes: u64,
                line_count: usize,
                error: Option<String>| FileReadResponse {
        path: display_path.clone(),
        file_name: file_name.clone(),
        directory: directory.clone(),
        status: status.to_string(),
        content,
        size_bytes,
        line_count,
        language: language.to_string(),
        is_markdown,
        is_html,
        error,
    };

    let meta = match tokio::fs::metadata(resolved).await {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return make("deleted", None, 0, 0, None);
        }
        Err(e) => {
            return make("error", None, 0, 0, Some(e.to_string()));
        }
    };

    if meta.is_dir() {
        return make("directory", None, 0, 0, None);
    }

    if meta.len() > MAX_VIEWER_FILE_BYTES {
        return make("too_large", None, meta.len(), 0, None);
    }

    let bytes = match tokio::fs::read(resolved).await {
        Ok(b) => b,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return make("deleted", None, 0, 0, None);
        }
        Err(e) => {
            return make("error", None, 0, 0, Some(e.to_string()));
        }
    };

    let size_bytes = bytes.len() as u64;
    if size_bytes > MAX_VIEWER_FILE_BYTES {
        return make("too_large", None, size_bytes, 0, None);
    }

    match decode_viewer_bytes(&bytes) {
        Some(text) => {
            let line_count = text.lines().count();
            make("ok", Some(text), size_bytes, line_count, None)
        }
        None => make("binary", None, size_bytes, 0, None),
    }
}

fn decode_viewer_bytes(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        return decode_utf16(&bytes[2..], true);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16(&bytes[2..], false);
    }

    let probe_len = bytes.len().min(BINARY_PROBE_BYTES);
    if bytes[..probe_len].contains(&0x00) {
        return None;
    }

    let payload = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    std::str::from_utf8(payload).ok().map(str::to_owned)
}

fn decode_utf16(bytes: &[u8], little_endian: bool) -> Option<String> {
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

/// Returns true when the path has an HTML document extension (`.html` or `.htm`).
pub(crate) fn is_html_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("html" | "htm")
    )
}

fn is_css_file(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("css")
    )
}

/// Serves a local HTML document or any of its sibling/referenced static assets
/// (`GET /api/files/preview/*file_path`) with strict modern MIME types, no-store caching,
/// directory index redirects, HTTP Range support via `ServeFile`, and safe root-relative
/// asset resolution so HTML previews behave like real websites.
pub async fn serve_file_preview(
    AxumPath(raw_path): AxumPath<String>,
    Query(query): Query<PreviewFileQuery>,
    mut req: Request<Body>,
) -> Result<Response, AppError> {
    let mut resolved = parse_preview_fs_path(&raw_path)?;

    let mut meta = match tokio::fs::metadata(&resolved).await {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(preview_error_response(StatusCode::NOT_FOUND, "File not found"));
        }
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            return Ok(preview_error_response(
                StatusCode::FORBIDDEN,
                "Permission denied",
            ));
        }
        Err(e) => {
            return Ok(preview_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &e.to_string(),
            ));
        }
    };

    if meta.is_dir() {
        let Some(index_file) = find_dir_index_file(&resolved) else {
            return Ok(preview_error_response(StatusCode::NOT_FOUND, "File not found"));
        };
        if !req.uri().path().ends_with('/') {
            let location = match req.uri().query() {
                Some(q) => format!("{}/?{q}", req.uri().path()),
                None => format!("{}/", req.uri().path()),
            };
            let mut resp = StatusCode::TEMPORARY_REDIRECT.into_response();
            if let Ok(val) = HeaderValue::from_str(&location) {
                resp.headers_mut().insert(header::LOCATION, val);
            }
            apply_no_store_headers(resp.headers_mut());
            return Ok(resp);
        }
        resolved = index_file;
        meta = match tokio::fs::metadata(&resolved).await {
            Ok(m) => m,
            Err(_) => {
                return Ok(preview_error_response(StatusCode::NOT_FOUND, "File not found"));
            }
        };
    }

    let mime = content_type_for_path(&resolved);

    if (is_html_file(&resolved) || is_css_file(&resolved))
        && meta.len() <= MAX_PREVIEW_REWRITE_BYTES
    {
        let bytes = match tokio::fs::read(&resolved).await {
            Ok(b) => b,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return Ok(preview_error_response(StatusCode::NOT_FOUND, "File not found"));
            }
            Err(e) => {
                return Ok(preview_error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &e.to_string(),
                ));
            }
        };

        let out_bytes = if let Some(text) = decode_viewer_bytes(&bytes) {
            let roots = collect_preview_roots(&resolved, query.root.as_deref(), req.headers());
            let rewritten = if is_html_file(&resolved) {
                rewrite_html_root_relative_urls(&text, &roots)
            } else {
                rewrite_css_root_relative_urls(&text, &roots)
            };
            rewritten.into_bytes()
        } else {
            bytes
        };

        let len = out_bytes.len();
        let body = if *req.method() == Method::HEAD {
            Body::empty()
        } else {
            Body::from(out_bytes)
        };
        let mut resp = Response::new(body);
        *resp.status_mut() = StatusCode::OK;
        apply_preview_headers(resp.headers_mut(), mime);
        if let Ok(val) = HeaderValue::from_str(&len.to_string()) {
            resp.headers_mut().insert(header::CONTENT_LENGTH, val);
        }
        return Ok(resp);
    }

    // Strip conditional cache validators so ServeFile always returns fresh bytes (never 304).
    req.headers_mut().remove(header::IF_NONE_MATCH);
    req.headers_mut().remove(header::IF_MODIFIED_SINCE);

    let mut resp = ServeFile::new(&resolved)
        .oneshot(req)
        .await
        .map_err(|err| AppError::Internal(format!("preview file service failed: {err}")))?
        .into_response();

    if resp.status().is_success() {
        apply_preview_headers(resp.headers_mut(), mime);
    } else {
        apply_no_store_headers(resp.headers_mut());
    }

    Ok(resp)
}

fn preview_error_response(status: StatusCode, msg: &str) -> Response {
    let mut resp = (status, msg.to_string()).into_response();
    apply_preview_headers(resp.headers_mut(), "text/plain; charset=utf-8");
    resp
}

fn apply_preview_headers(headers: &mut HeaderMap, content_type: &'static str) {
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    apply_no_store_headers(headers);
}

fn apply_no_store_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.remove(header::ETAG);
    headers.remove(header::LAST_MODIFIED);
}

fn find_dir_index_file(dir: &Path) -> Option<PathBuf> {
    for name in ["index.html", "index.htm"] {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Converts the wildcard segment after `/api/files/preview/` into a normalized absolute path.
pub(crate) fn parse_preview_fs_path(raw_path: &str) -> Result<PathBuf, AppError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(AppError::BadRequest("invalid preview file path".into()));
    }

    let path = if let Some(unc_rest) = strip_ascii_prefix_ignore_case(trimmed, "unc/") {
        let rest = unc_rest.trim_start_matches('/');
        if rest.is_empty() {
            return Err(AppError::BadRequest("invalid UNC preview path".into()));
        }
        PathBuf::from(format!(r"\\{}", rest.replace('/', r"\")))
    } else {
        let cleaned = strip_windows_uri_leading_slash(trimmed);
        let bytes = cleaned.as_bytes();
        let is_win_drive = bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\');
        if is_win_drive {
            PathBuf::from(cleaned)
        } else if cfg!(windows) {
            return Err(AppError::BadRequest(
                "preview path must be an absolute path".into(),
            ));
        } else if cleaned.starts_with('/') {
            PathBuf::from(cleaned)
        } else {
            PathBuf::from(format!("/{cleaned}"))
        }
    };

    Ok(normalize_lexical_path(&path))
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let prefix_bytes = prefix.as_bytes();
    let s_bytes = s.as_bytes();
    if s_bytes.len() >= prefix_bytes.len()
        && s_bytes[..prefix_bytes.len()].eq_ignore_ascii_case(prefix_bytes)
    {
        s.get(prefix_bytes.len()..)
    } else {
        None
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Encodes an absolute filesystem path into a `/api/files/preview/...` URL path.
pub(crate) fn encode_preview_url_path(path: &Path) -> String {
    let display = strip_verbatim_prefix(path).replace('\\', "/");
    let (is_unc, body) = if let Some(rest) = display.strip_prefix("//") {
        (true, rest)
    } else {
        (false, display.trim_start_matches('/'))
    };

    let mut segments = Vec::new();
    if is_unc {
        segments.push("unc".to_string());
    }

    for (idx, seg) in body.split('/').enumerate() {
        if seg.is_empty() {
            continue;
        }
        let is_drive_seg = !is_unc
            && idx == 0
            && seg.len() == 2
            && seg.as_bytes()[0].is_ascii_alphabetic()
            && seg.as_bytes()[1] == b':';
        if is_drive_seg {
            segments.push(seg.to_string());
        } else {
            segments.push(percent_encode_path_segment(seg));
        }
    }

    format!("{PREVIEW_API_PREFIX}{}", segments.join("/"))
}

fn percent_encode_path_segment(seg: &str) -> String {
    let mut out = String::with_capacity(seg.len());
    for b in seg.bytes() {
        let unreserved = b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~');
        if unreserved {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Maps web asset extensions to strict modern MIME types (ensuring ES modules, CSS, fonts,
/// SVG, WASM, and media load cleanly in all browsers).
pub(crate) fn content_type_for_path(path: &Path) -> &'static str {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return "application/octet-stream";
    };

    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" | "cjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json; charset=utf-8",
        "webmanifest" => "application/manifest+json; charset=utf-8",
        "svg" | "svgz" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" | "jfif" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "eot" => "application/vnd.ms-fontobject",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "ogv" => "video/ogg",
        "mov" => "video/quicktime",
        "wasm" => "application/wasm",
        "xml" => "application/xml; charset=utf-8",
        "vtt" => "text/vtt; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "txt" | "md" | "glsl" | "vert" | "frag" | "wgsl" | "obj" | "mtl" => {
            "text/plain; charset=utf-8"
        }
        "pdf" => "application/pdf",
        "gltf" => "model/gltf+json",
        "glb" => "model/gltf-binary",
        _ => "application/octet-stream",
    }
}

fn collect_preview_roots(
    resolved_file: &Path,
    query_root: Option<&str>,
    headers: &HeaderMap,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();

    let mut push_dir = |candidate: PathBuf| {
        let normalized = normalize_lexical_path(&candidate);
        if !normalized.is_dir() {
            return;
        }
        let key = strip_verbatim_prefix(&normalized).to_ascii_lowercase();
        if seen.insert(key) {
            roots.push(normalized);
        }
    };

    if let Some(parent) = resolved_file.parent() {
        push_dir(parent.to_path_buf());
    }

    if let Some(raw_root) = query_root.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(cleaned) = parse_viewer_path(raw_root) {
            push_dir(PathBuf::from(cleaned));
        }
    }

    if let Some(referer_str) = headers
        .get(header::REFERER)
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(parsed) = Url::parse(referer_str) {
            if let Some(after_prefix) = parsed.path().strip_prefix(PREVIEW_API_PREFIX) {
                let decoded = percent_decode_utf8(after_prefix);
                if let Ok(ref_file) = parse_preview_fs_path(&decoded) {
                    if let Some(parent) = ref_file.parent() {
                        push_dir(parent.to_path_buf());
                    }
                }
            }
            for (k, v) in parsed.query_pairs() {
                if k == "root" && !v.trim().is_empty() {
                    if let Ok(cleaned) = parse_viewer_path(&v) {
                        push_dir(PathBuf::from(cleaned));
                    }
                }
            }
        }
    }

    roots
}

fn resolve_root_relative_asset(url: &str, roots: &[PathBuf]) -> Option<String> {
    if !url.starts_with('/') || url.starts_with("//") {
        return None;
    }
    if url.eq_ignore_ascii_case("/api")
        || strip_ascii_prefix_ignore_case(url, "/api/").is_some()
    {
        return None;
    }

    let split_idx = url.find(['?', '#']).unwrap_or(url.len());
    let path_part = &url[..split_idx];
    let suffix = &url[split_idx..];

    let decoded = percent_decode_utf8(path_part);
    let rel = decoded.trim_start_matches('/');
    if rel.is_empty() || rel.contains('\0') || rel.contains('\\') {
        return None;
    }

    let mut rel_buf = PathBuf::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." || seg.contains(':') {
            return None;
        }
        rel_buf.push(seg);
    }
    if rel_buf.as_os_str().is_empty() {
        return None;
    }

    for root in roots {
        let candidate = root.join(&rel_buf);
        if candidate.is_file() {
            return Some(format!("{}{}", encode_preview_url_path(&candidate), suffix));
        }
        if candidate.is_dir() && find_dir_index_file(&candidate).is_some() {
            return Some(format!("{}/{suffix}", encode_preview_url_path(&candidate)));
        }
    }

    None
}

/// Safely rewrites root-relative asset URLs (`/style.css`, `/app.js`, `/img/logo.png`) in HTML
/// opening tags and inline `<style>` blocks when the target file exists under `roots`.
/// Leaves `<script>`, `<textarea>`, `<title>`, HTML comments, relative URLs, and external URLs
/// completely untouched.
pub(crate) fn rewrite_html_root_relative_urls(html: &str, roots: &[PathBuf]) -> String {
    if roots.is_empty() || !html.contains('/') {
        return html.to_string();
    }

    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        let Some(rel_lt) = html[i..].find('<') else {
            out.push_str(&html[i..]);
            break;
        };
        let lt = i + rel_lt;
        out.push_str(&html[i..lt]);

        if html[lt..].starts_with("<!--") {
            let end = html[lt + 4..]
                .find("-->")
                .map(|off| lt + 4 + off + 3)
                .unwrap_or(len);
            out.push_str(&html[lt..end]);
            i = end;
            continue;
        }

        if lt + 1 < len && matches!(bytes[lt + 1], b'!' | b'?' | b'/') {
            let end = html[lt + 1..]
                .find('>')
                .map(|off| lt + 1 + off + 1)
                .unwrap_or(len);
            out.push_str(&html[lt..end]);
            i = end;
            continue;
        }

        let name_start = lt + 1;
        let mut name_end = name_start;
        while name_end < len
            && (bytes[name_end].is_ascii_alphanumeric()
                || matches!(bytes[name_end], b'-' | b':'))
        {
            name_end += 1;
        }

        if name_end == name_start {
            out.push('<');
            i = lt + 1;
            continue;
        }

        let tag_name = html[name_start..name_end].to_ascii_lowercase();
        let tag_end = find_html_tag_end(bytes, name_end);
        let tag_slice = &html[lt..tag_end];
        let self_closing = tag_slice.trim_end().ends_with("/>");

        out.push_str(&rewrite_html_opening_tag(tag_slice, name_end - lt, roots));
        i = tag_end;

        if !self_closing && matches!(tag_name.as_str(), "script" | "style" | "textarea" | "title") {
            let close_start = find_closing_tag_start(html, i, &tag_name).unwrap_or(len);
            let inner = &html[i..close_start];
            if tag_name == "style" {
                out.push_str(&rewrite_css_root_relative_urls(inner, roots));
            } else {
                out.push_str(inner);
            }
            i = close_start;
        }
    }

    out
}

fn find_html_tag_end(bytes: &[u8], mut pos: usize) -> usize {
    let mut quote: Option<u8> = None;
    while pos < bytes.len() {
        let b = bytes[pos];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return pos + 1;
        }
        pos += 1;
    }
    bytes.len()
}

fn find_closing_tag_start(html: &str, from: usize, tag_name: &str) -> Option<usize> {
    let needle_len = tag_name.len();
    let bytes = html.as_bytes();
    let mut pos = from;
    while let Some(rel) = html[pos..].find("</") {
        let idx = pos + rel;
        let name_start = idx + 2;
        let name_end = name_start + needle_len;
        if name_end <= bytes.len()
            && bytes[name_start..name_end].eq_ignore_ascii_case(tag_name.as_bytes())
        {
            let next = bytes.get(name_end).copied();
            if matches!(
                next,
                None | Some(b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n')
            ) {
                return Some(idx);
            }
        }
        pos = idx + 2;
    }
    None
}

fn rewrite_html_opening_tag(tag: &str, attr_start: usize, roots: &[PathBuf]) -> String {
    let bytes = tag.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    out.push_str(&tag[..attr_start]);

    let mut i = attr_start;
    while i < len {
        // Skip whitespace and non-name delimiters
        let ws_start = i;
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/' || bytes[i] == b'>') {
            i += 1;
        }
        out.push_str(&tag[ws_start..i]);
        if i >= len {
            break;
        }

        // Read attribute name
        let name_start = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'>' | b'/')
        {
            i += 1;
        }
        let attr_name = &tag[name_start..i];
        out.push_str(attr_name);

        let eq_ws_start = i;
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= len || bytes[i] != b'=' {
            out.push_str(&tag[eq_ws_start..i]);
            continue;
        }
        i += 1; // consume '='
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        out.push_str(&tag[eq_ws_start..i]);
        if i >= len {
            break;
        }

        let (quote, val_start, val_end, next_i) = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let q = bytes[i];
            let vs = i + 1;
            let mut ve = vs;
            while ve < len && bytes[ve] != q {
                ve += 1;
            }
            let ni = if ve < len { ve + 1 } else { len };
            (Some(q as char), vs, ve, ni)
        } else {
            let vs = i;
            let mut ve = vs;
            while ve < len && !bytes[ve].is_ascii_whitespace() && bytes[ve] != b'>' {
                ve += 1;
            }
            if ve > vs && bytes[ve - 1] == b'/' && ve < len && bytes[ve] == b'>' {
                ve -= 1;
            }
            (None, vs, ve, ve)
        };

        let raw_val = &tag[val_start..val_end];
        let rewritten_val = rewrite_html_attr_value(attr_name, raw_val, roots);

        if let Some(q) = quote {
            out.push(q);
            out.push_str(&rewritten_val);
            if next_i > val_end {
                out.push(q);
            }
        } else {
            out.push_str(&rewritten_val);
        }
        i = next_i;
    }

    out
}

fn rewrite_html_attr_value(attr_name: &str, value: &str, roots: &[PathBuf]) -> String {
    if attr_name.eq_ignore_ascii_case("srcset") {
        return value
            .split(',')
            .map(|entry| {
                let leading_ws = entry.len() - entry.trim_start().len();
                let trimmed = &entry[leading_ws..];
                let url_end = trimmed
                    .find(|c: char| c.is_ascii_whitespace())
                    .unwrap_or(trimmed.len());
                let url = &trimmed[..url_end];
                if let Some(rewritten) = resolve_root_relative_asset(url, roots) {
                    format!("{}{}{}", &entry[..leading_ws], rewritten, &trimmed[url_end..])
                } else {
                    entry.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(",");
    }

    let is_url_attr = attr_name.eq_ignore_ascii_case("href")
        || attr_name.eq_ignore_ascii_case("src")
        || attr_name.eq_ignore_ascii_case("poster")
        || attr_name.eq_ignore_ascii_case("data")
        || attr_name.eq_ignore_ascii_case("action");

    if !is_url_attr {
        return value.to_string();
    }

    let trimmed = value.trim();
    resolve_root_relative_asset(trimmed, roots).unwrap_or_else(|| value.to_string())
}

/// Safely rewrites root-relative CSS `url(/...)` and `@import "/..."` asset references
/// when the target file exists under `roots`.
pub(crate) fn rewrite_css_root_relative_urls(css: &str, roots: &[PathBuf]) -> String {
    if roots.is_empty() || !css.contains('/') {
        return css.to_string();
    }

    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Preserve CSS comments verbatim
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            let end = css[i + 2..]
                .find("*/")
                .map(|off| i + 2 + off + 2)
                .unwrap_or(len);
            out.push_str(&css[i..end]);
            i = end;
            continue;
        }

        // Match `url(...)` (case-insensitive)
        if i + 4 <= len
            && bytes[i..i + 4].eq_ignore_ascii_case(b"url(")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            if let Some((rewritten, next_i)) = try_rewrite_css_url_call(css, i, roots) {
                out.push_str(&rewritten);
                i = next_i;
                continue;
            }
        }

        // Match `@import "/..."` or `@import '/...'`
        if i + 7 <= len && bytes[i..i + 7].eq_ignore_ascii_case(b"@import") {
            if let Some((rewritten, next_i)) = try_rewrite_css_import(css, i, roots) {
                out.push_str(&rewritten);
                i = next_i;
                continue;
            }
        }

        let ch = css[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn try_rewrite_css_url_call(css: &str, start: usize, roots: &[PathBuf]) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut pos = start + 4;
    while pos < len && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos >= len {
        return None;
    }

    let (quote, val_start, val_end, after_val) = if bytes[pos] == b'"' || bytes[pos] == b'\'' {
        let q = bytes[pos];
        let vs = pos + 1;
        let mut ve = vs;
        while ve < len && bytes[ve] != q {
            ve += 1;
        }
        if ve >= len {
            return None;
        }
        (Some(q as char), vs, ve, ve + 1)
    } else {
        let vs = pos;
        let mut ve = vs;
        while ve < len && bytes[ve] != b')' {
            ve += 1;
        }
        if ve >= len {
            return None;
        }
        (None, vs, ve, ve)
    };

    let mut close = after_val;
    while close < len && bytes[close].is_ascii_whitespace() {
        close += 1;
    }
    if close >= len || bytes[close] != b')' {
        return None;
    }

    let raw_url = css[val_start..val_end].trim();
    let rewritten = resolve_root_relative_asset(raw_url, roots)?;
    let formatted = match quote {
        Some(q) => format!("url({q}{rewritten}{q})"),
        None => format!("url({rewritten})"),
    };
    Some((formatted, close + 1))
}

fn try_rewrite_css_import(css: &str, start: usize, roots: &[PathBuf]) -> Option<(String, usize)> {
    let bytes = css.as_bytes();
    let len = bytes.len();
    let mut pos = start + 7;
    if pos >= len || !bytes[pos].is_ascii_whitespace() {
        return None;
    }
    while pos < len && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos >= len || (bytes[pos] != b'"' && bytes[pos] != b'\'') {
        return None;
    }
    let q = bytes[pos];
    let vs = pos + 1;
    let mut ve = vs;
    while ve < len && bytes[ve] != q {
        ve += 1;
    }
    if ve >= len {
        return None;
    }
    let raw_url = css[vs..ve].trim();
    let rewritten = resolve_root_relative_asset(raw_url, roots)?;
    let q_char = q as char;
    Some((format!("{}{q_char}{rewritten}{q_char}", &css[start..pos]), ve + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "harness2000_api_files_{tag}_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn parse_viewer_path_handles_file_uris_cyrillic_and_fragments() {
        assert_eq!(
            parse_viewer_path("file:///C:/Users/Test/My%20File.rs#L10-L20").unwrap(),
            "C:/Users/Test/My File.rs"
        );
        assert_eq!(
            parse_viewer_path("file:///C:/Users/%D0%9F%D1%80%D0%B8%D0%B2%D0%B5%D1%82.md").unwrap(),
            "C:/Users/Привет.md"
        );
        assert_eq!(
            parse_viewer_path(r"  C:\Users\Test\main.rs  ").unwrap(),
            r"C:\Users\Test\main.rs"
        );
        assert_eq!(
            parse_viewer_path("src/api/files.rs#L42").unwrap(),
            "src/api/files.rs"
        );
        assert!(parse_viewer_path("   ").is_err());
    }

    #[test]
    fn detect_language_maps_known_extensions_and_special_filenames() {
        assert_eq!(detect_language(Path::new("src/main.rs")), ("rust", false));
        assert_eq!(detect_language(Path::new("App.tsx")), ("tsx", false));
        assert_eq!(detect_language(Path::new("README.md")), ("markdown", true));
        assert_eq!(detect_language(Path::new("notes.txt")), ("plaintext", false));
        assert_eq!(detect_language(Path::new("Dockerfile")), ("dockerfile", false));
        assert_eq!(detect_language(Path::new("CMakeLists.txt")), ("cmake", false));
        assert_eq!(detect_language(Path::new("archive.xyzunknown")), ("plaintext", false));
    }

    #[tokio::test]
    async fn read_viewer_file_from_disk_handles_utf8_utf16_deleted_binary_and_directory() {
        let dir = make_temp_test_dir("viewer");

        // 1. UTF-8 file
        let utf8_path = dir.join("sample.rs");
        std::fs::write(&utf8_path, "fn main() {\n    println!(\"Привет\");\n}\n").unwrap();
        let utf8_res = read_viewer_file_from_disk(&utf8_path).await;
        assert_eq!(utf8_res.status, "ok");
        assert_eq!(utf8_res.language, "rust");
        assert!(!utf8_res.is_markdown);
        assert_eq!(utf8_res.line_count, 3);
        assert_eq!(
            utf8_res.content.as_deref(),
            Some("fn main() {\n    println!(\"Привет\");\n}\n")
        );

        // 2. UTF-16 LE with BOM
        let utf16_path = dir.join("notes.md");
        let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
        for cu in "# Заголовок\nСтрока 2".encode_utf16() {
            utf16_bytes.extend_from_slice(&cu.to_le_bytes());
        }
        std::fs::write(&utf16_path, &utf16_bytes).unwrap();
        let utf16_res = read_viewer_file_from_disk(&utf16_path).await;
        assert_eq!(utf16_res.status, "ok");
        assert_eq!(utf16_res.language, "markdown");
        assert!(utf16_res.is_markdown);
        assert_eq!(utf16_res.line_count, 2);
        assert_eq!(utf16_res.content.as_deref(), Some("# Заголовок\nСтрока 2"));

        // 3. Deleted / non-existent file
        let missing_path = dir.join("gone.ts");
        let missing_res = read_viewer_file_from_disk(&missing_path).await;
        assert_eq!(missing_res.status, "deleted");
        assert!(missing_res.content.is_none());
        assert_eq!(missing_res.size_bytes, 0);
        assert_eq!(missing_res.line_count, 0);
        assert_eq!(missing_res.language, "typescript");

        // 4. Binary file (NUL byte)
        let bin_path = dir.join("blob.bin");
        std::fs::write(&bin_path, [0x89u8, 0x50, 0x4E, 0x47, 0x00, 0x01, 0x02]).unwrap();
        let bin_res = read_viewer_file_from_disk(&bin_path).await;
        assert_eq!(bin_res.status, "binary");
        assert!(bin_res.content.is_none());
        assert_eq!(bin_res.size_bytes, 7);

        // 5. Directory
        let dir_res = read_viewer_file_from_disk(&dir).await;
        assert_eq!(dir_res.status, "directory");
        assert!(dir_res.content.is_none());

        // 6. HTML file detection
        let html_path = dir.join("index.html");
        std::fs::write(&html_path, "<!doctype html><h1>Hi</h1>").unwrap();
        let html_res = read_viewer_file_from_disk(&html_path).await;
        assert_eq!(html_res.status, "ok");
        assert_eq!(html_res.language, "xml");
        assert!(!html_res.is_markdown);
        assert!(html_res.is_html);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preview_mime_and_html_detection_cover_modern_web_assets() {
        assert!(is_html_file(Path::new("index.html")));
        assert!(is_html_file(Path::new("PAGE.HTM")));
        assert!(!is_html_file(Path::new("icon.svg")));
        assert!(!is_html_file(Path::new("data.xml")));
        assert!(!is_html_file(Path::new("README.md")));

        assert_eq!(content_type_for_path(Path::new("a.html")), "text/html; charset=utf-8");
        assert_eq!(content_type_for_path(Path::new("a.css")), "text/css; charset=utf-8");
        assert_eq!(content_type_for_path(Path::new("a.js")), "text/javascript; charset=utf-8");
        assert_eq!(content_type_for_path(Path::new("a.mjs")), "text/javascript; charset=utf-8");
        assert_eq!(content_type_for_path(Path::new("a.json")), "application/json; charset=utf-8");
        assert_eq!(content_type_for_path(Path::new("a.svg")), "image/svg+xml");
        assert_eq!(content_type_for_path(Path::new("a.png")), "image/png");
        assert_eq!(content_type_for_path(Path::new("a.woff2")), "font/woff2");
        assert_eq!(content_type_for_path(Path::new("a.wasm")), "application/wasm");
        assert_eq!(content_type_for_path(Path::new("a.mp4")), "video/mp4");
        assert_eq!(content_type_for_path(Path::new("a.unknown")), "application/octet-stream");
    }

    #[test]
    fn preview_path_encoding_and_parsing_roundtrip_special_chars() {
        let win_path = Path::new(r"C:\Users\Test\My Site #1\Привет.html");
        let encoded = encode_preview_url_path(win_path);
        assert_eq!(
            encoded,
            "/api/files/preview/C:/Users/Test/My%20Site%20%231/%D0%9F%D1%80%D0%B8%D0%B2%D0%B5%D1%82.html"
        );

        let decoded_wildcard = percent_decode_utf8(encoded.strip_prefix(PREVIEW_API_PREFIX).unwrap());
        let parsed = parse_preview_fs_path(&decoded_wildcard).unwrap();
        assert_eq!(parsed, PathBuf::from(r"C:\Users\Test\My Site #1\Привет.html"));

        let unc = Path::new(r"\\fileserver\web\demo\index.html");
        let unc_encoded = encode_preview_url_path(unc);
        assert_eq!(unc_encoded, "/api/files/preview/unc/fileserver/web/demo/index.html");
        let unc_parsed =
            parse_preview_fs_path(unc_encoded.strip_prefix(PREVIEW_API_PREFIX).unwrap()).unwrap();
        assert_eq!(unc_parsed, PathBuf::from(r"\\fileserver\web\demo\index.html"));

        assert!(parse_preview_fs_path("").is_err());
        assert!(parse_preview_fs_path("C:/bad\0path.html").is_err());
        if cfg!(windows) {
            assert!(parse_preview_fs_path("relative/index.html").is_err());
        }
    }

    #[test]
    fn rewrite_html_and_css_resolves_only_existing_root_relative_assets() {
        let dir = make_temp_test_dir("rewrite");
        std::fs::create_dir_all(dir.join("css")).unwrap();
        std::fs::create_dir_all(dir.join("img")).unwrap();
        std::fs::write(dir.join("css/site.css"), "body{}").unwrap();
        std::fs::write(dir.join("css/reset.css"), "*{}").unwrap();
        std::fs::write(dir.join("img/logo.png"), b"png").unwrap();

        let css_url = encode_preview_url_path(&dir.join("css/site.css"));
        let reset_url = encode_preview_url_path(&dir.join("css/reset.css"));
        let logo_url = encode_preview_url_path(&dir.join("img/logo.png"));

        let html = r#"<!doctype html>
<html>
<head>
  <link rel="stylesheet" href="/css/site.css?v=2">
  <link rel="stylesheet" href="./relative.css">
  <link rel="stylesheet" href="//cdn.example.com/a.css">
  <style>
    /* url('/img/logo.png') in comment stays untouched */
    body { background: url('/img/logo.png'); }
  </style>
</head>
<body>
  <!-- <img src="/img/logo.png"> -->
  <img src="/img/logo.png" srcset="/img/logo.png 1x, /missing.png 2x">
  <a href="/api/health">API</a>
  <a href="/nonexistent-route">SPA Route</a>
  <script>const html = '<img src="/img/logo.png">';</script>
</body>
</html>"#;

        let roots = vec![dir.clone()];
        let rewritten = rewrite_html_root_relative_urls(html, &roots);

        assert!(rewritten.contains(&format!(r#"href="{css_url}?v=2""#)));
        assert!(rewritten.contains(r#"href="./relative.css""#));
        assert!(rewritten.contains(r#"href="//cdn.example.com/a.css""#));
        assert!(rewritten.contains(&format!("background: url('{logo_url}');")));
        assert!(rewritten.contains("/* url('/img/logo.png') in comment stays untouched */"));
        assert!(rewritten.contains(r#"<!-- <img src="/img/logo.png"> -->"#));
        assert!(rewritten.contains(&format!(r#"src="{logo_url}""#)));
        assert!(rewritten.contains(&format!(r#"srcset="{logo_url} 1x, /missing.png 2x""#)));
        assert!(rewritten.contains(r#"href="/api/health""#));
        assert!(rewritten.contains(r#"href="/nonexistent-route""#));
        assert!(rewritten.contains(r#"<script>const html = '<img src="/img/logo.png">';</script>"#));

        let css = r#"@import "/css/reset.css"; .hero { background-image: url(/img/logo.png#top); }"#;
        let rewritten_css = rewrite_css_root_relative_urls(css, &roots);
        assert!(rewritten_css.contains(&format!(r#"@import "{reset_url}";"#)));
        assert!(rewritten_css.contains(&format!("url({logo_url}#top)")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn serve_file_preview_serves_html_assets_ranges_dirs_and_no_store() {
        use axum::{routing::get, Router};
        use http_body_util::BodyExt;

        let dir = make_temp_test_dir("serve_preview");
        std::fs::create_dir_all(dir.join("css")).unwrap();
        std::fs::create_dir_all(dir.join("js")).unwrap();
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("My Folder")).unwrap();

        std::fs::write(
            dir.join("index.html"),
            r#"<!doctype html><link rel="stylesheet" href="/css/app.css"><script type="module" src="./js/main.mjs"></script>"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("css/app.css"),
            r#"body { background: url('/My Folder/Привет.png'); }"#,
        )
        .unwrap();
        std::fs::write(dir.join("js/main.mjs"), "export const ok = 42;").unwrap();
        std::fs::write(dir.join("sub/index.html"), "<h1>Subpage</h1>").unwrap();
        std::fs::write(dir.join("My Folder/Привет.png"), b"0123456789abcdef").unwrap();

        let app = Router::new().route("/api/files/preview/*file_path", get(serve_file_preview));

        // 1. HTML served with rewritten root-relative CSS + no-store
        let html_uri = encode_preview_url_path(&dir.join("index.html"));
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(&html_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert!(resp
            .headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("no-store"));
        let body_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body_str = std::str::from_utf8(&body_bytes).unwrap();
        let expected_css_uri = encode_preview_url_path(&dir.join("css/app.css"));
        assert!(body_str.contains(&expected_css_uri));
        assert!(body_str.contains(r#"src="./js/main.mjs""#));

        // 2. CSS served with Referer inheriting site root to resolve /My Folder/Привет.png
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&expected_css_uri)
                    .header(header::REFERER, format!("http://localhost:5173{html_uri}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/css; charset=utf-8"
        );
        let css_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let css_str = std::str::from_utf8(&css_bytes).unwrap();
        let expected_png_uri = encode_preview_url_path(&dir.join("My Folder/Привет.png"));
        assert!(css_str.contains(&expected_png_uri));

        // 3. ES Module served with strict text/javascript MIME type
        let js_uri = encode_preview_url_path(&dir.join("js/main.mjs"));
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(&js_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/javascript; charset=utf-8"
        );

        // 4. Binary file with spaces + Cyrillic + HTTP Range request -> 206 Partial Content
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(&expected_png_uri)
                    .header(header::RANGE, "bytes=0-3")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "image/png");
        let range_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&range_bytes[..], b"0123");

        // 5. Directory without trailing slash redirects -> with slash serves sub/index.html
        let sub_dir_uri = encode_preview_url_path(&dir.join("sub"));
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(&sub_dir_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
        assert_eq!(
            resp.headers().get(header::LOCATION).unwrap(),
            &format!("{sub_dir_uri}/")
        );

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("{sub_dir_uri}/"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let sub_bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&sub_bytes[..], b"<h1>Subpage</h1>");

        // 6. Missing asset -> 404 Not Found with no-store
        let missing_uri = encode_preview_url_path(&dir.join("missing.js"));
        let resp = app
            .oneshot(Request::builder().uri(&missing_uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(resp
            .headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("no-store"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn preview_handles_multibyte_utf8_in_style_script_and_prefix() {
        use axum::{routing::get, Router};
        use http_body_util::BodyExt;

        assert_eq!(strip_ascii_prefix_ignore_case("✦✦", "unc/"), None);
        assert_eq!(strip_ascii_prefix_ignore_case("UNC/srv/share", "unc/"), Some("srv/share"));

        let dir = std::env::temp_dir().join(format!(
            "harness2000_preview_utf8_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets/bg.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        let html_path = dir.join("index.html");
        let html = concat!(
            "<!doctype html><html><head><style>",
            ".badge::before { content: '✦'; }\n",
            ".ru::after { content: \"Привет — тест 🚀\"; background: url('/assets/bg.png'); }\n",
            "</style></head><body>",
            "<script>const s = '</✦></тест>';</script>",
            "<p>Готово ✦</p></body></html>"
        );
        std::fs::write(&html_path, html).unwrap();

        let app = Router::new().route("/api/files/preview/*file_path", get(serve_file_preview));
        let uri = encode_preview_url_path(&html_path);
        let resp = app
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let body_text = String::from_utf8(body.to_vec()).unwrap();
        assert!(body_text.contains("content: '✦';"));
        assert!(body_text.contains("Привет — тест 🚀"));
        assert!(body_text.contains("/api/files/preview/"));
        assert!(body_text.contains("assets/bg.png"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn resolve_reveal_target_handles_file_dir_deleted_fallback_and_missing() {
        let dir = std::env::temp_dir().join(format!(
            "harness2000_reveal_target_{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("script.bat");
        std::fs::write(&file, b"@echo off\r\n").unwrap();

        let (file_target, select_file) = resolve_reveal_target(&file).await.unwrap();
        assert_eq!(file_target, file);
        assert!(select_file);

        let (dir_target, select_dir) = resolve_reveal_target(&dir).await.unwrap();
        assert_eq!(dir_target, dir);
        assert!(!select_dir);

        let deleted_file = dir.join("gone.txt");
        let (fallback_target, select_fallback) =
            resolve_reveal_target(&deleted_file).await.unwrap();
        assert_eq!(fallback_target, dir);
        assert!(!select_fallback);

        let totally_missing = dir.join("nonexistent_dir").join("file.txt");
        assert!(matches!(
            resolve_reveal_target(&totally_missing).await,
            Err(AppError::NotFound(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
