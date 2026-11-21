use std::{
    io::ErrorKind,
    path::{Path, PathBuf},
};

use axum::{
    extract::{Query, State},
    Json,
};
use serde::Deserialize;

use crate::{
    db,
    error::AppError,
    models::FileReadResponse,
    state::AppState,
    tools::job_object::{default_workspace_dir, resolve_tool_path, strip_verbatim_prefix},
};

const MAX_VIEWER_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8192;

#[derive(Debug, Deserialize)]
pub struct ReadFileQuery {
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

        let _ = std::fs::remove_dir_all(&dir);
    }
}
