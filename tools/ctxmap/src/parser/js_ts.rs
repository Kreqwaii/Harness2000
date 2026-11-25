use std::sync::OnceLock;

use regex::Regex;

use crate::model::{
    Language, ParseOutput, ParsedImport, ParsedRef, ParsedSymbol, SymbolKind,
};

use super::{
    clean_signature, extract_doc_comment, extract_module_doc, extract_refs,
    is_entry_point_path, mask_strings_and_comments, CommentStyle,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Class,
    Interface,
    Namespace,
}

struct Scope {
    name: String,
    qualified_name: String,
    kind: ScopeKind,
    target_depth: usize,
    end_idx: usize,
}

const JS_TS_KEYWORDS: &[&str] = &[
    "abstract", "any", "as", "asserts", "async", "await", "bigint", "boolean", "break",
    "case", "catch", "class", "const", "constructor", "continue", "debugger", "declare",
    "default", "delete", "do", "else", "enum", "export", "extends", "false", "finally",
    "for", "from", "function", "get", "global", "if", "implements", "import", "in",
    "infer", "instanceof", "interface", "is", "keyof", "let", "module", "namespace",
    "never", "new", "null", "number", "object", "of", "override", "package", "private",
    "protected", "public", "readonly", "require", "return", "satisfies", "set",
    "static", "string", "super", "switch", "symbol", "this", "throw", "true", "try",
    "type", "typeof", "undefined", "unique", "unknown", "using", "var", "void",
    "while", "with", "yield", "console", "arguments", "window", "document",
    "globalThis", "NaN", "Infinity",
];

fn is_control_flow(name: &str) -> bool {
    matches!(
        name,
        "if" | "else"
            | "for"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "default"
            | "catch"
            | "finally"
            | "try"
            | "return"
            | "throw"
            | "typeof"
            | "instanceof"
            | "delete"
            | "void"
            | "await"
            | "yield"
            | "new"
            | "super"
            | "this"
            | "with"
            | "import"
            | "export"
            | "require"
            | "function"
            | "class"
            | "interface"
            | "type"
            | "enum"
            | "namespace"
            | "const"
            | "let"
            | "var"
    )
}

fn re_import_export_start() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*(?:import|export)\b").expect("valid regex"))
}

fn re_export_brace_start() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*export\s+(?:type\s+)?\{").expect("valid regex"))
}

fn re_masked_from() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\bfrom\b").expect("valid regex"))
}

fn re_from_quote() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bfrom\s+['"]([^'"]+)['"]"#).expect("valid regex"))
}

fn re_masked_side_effect() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"^\s*import\s+['"][^'"]*['"]\s*;?\s*$"#).expect("valid regex")
    })
}

fn re_side_effect_quote() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"^\s*import\s+['"]([^'"]+)['"]"#).expect("valid regex"))
}

fn re_masked_require() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\brequire\s*\(").expect("valid regex"))
}

fn re_masked_dyn_import() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\bimport\s*\(").expect("valid regex"))
}

fn re_require_quote() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\brequire\s*\(\s*['"]([^'"]+)['"]\s*\)"#).expect("valid regex"))
}

fn re_dyn_import_quote() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bimport\s*\(\s*['"]([^'"]+)['"]\s*\)"#).expect("valid regex"))
}

fn re_class() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?class\s+([A-Za-z_$][\w$]*)",
        )
        .expect("valid regex")
    })
}

fn re_interface() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*(export\s+(?:default\s+)?)?(?:declare\s+)?interface\s+([A-Za-z_$][\w$]*)")
            .expect("valid regex")
    })
}

fn re_type_alias() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*(export\s+)?(?:declare\s+)?type\s+([A-Za-z_$][\w$]*)\b")
            .expect("valid regex")
    })
}

fn re_enum() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(export\s+(?:default\s+)?)?(?:declare\s+)?(?:const\s+)?enum\s+([A-Za-z_$][\w$]*)",
        )
        .expect("valid regex")
    })
}

fn re_namespace() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*(export\s+)?(?:declare\s+)?(?:namespace|module)\s+([A-Za-z_$][\w$.]*)")
            .expect("valid regex")
    })
}

fn re_function() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(export\s+(?:default\s+)?)?(?:declare\s+)?(?:async\s+)?function\s*\*?\s*([A-Za-z_$][\w$]*)\s*(?:<|\()",
        )
        .expect("valid regex")
    })
}

fn re_var_decl() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*(export\s+)?(?:declare\s+)?(?:const|let|var)\s+([A-Za-z_$][\w$]*)\b")
            .expect("valid regex")
    })
}

fn re_class_method() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^(\s*(?:(?:public|private|protected|static|async|abstract|override|readonly|declare)\s+|(?:get|set)\s+)*)([A-Za-z_$#][\w$]*)\s*(?:<[^>]*>)?\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_class_arrow_prop() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^(\s*(?:(?:public|private|protected|static|override|readonly|declare)\s+)*)([A-Za-z_$#][\w$]*)\s*(?::[^=]+)?=",
        )
        .expect("valid regex")
    })
}

fn mask_single_quoted_per_line(masked: &str) -> String {
    let mut out = String::with_capacity(masked.len());
    for (idx, line) in masked.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;
        let mut line_buf: Vec<u8> = Vec::with_capacity(len);
        while i < len {
            if bytes[i] == b'\'' {
                // Find matching closing `'` on the same line (respecting escapes).
                let mut j = i + 1;
                let mut closed = false;
                while j < len {
                    if bytes[j] == b'\\' {
                        j += 2;
                        continue;
                    }
                    if bytes[j] == b'\'' {
                        closed = true;
                        break;
                    }
                    j += 1;
                }
                if closed {
                    line_buf.push(b'\'');
                    for &b in &bytes[i + 1..j] {
                        if b == b'\r' {
                            line_buf.push(b);
                        } else {
                            line_buf.push(b' ');
                        }
                    }
                    line_buf.push(b'\'');
                    i = j + 1;
                    continue;
                }
            }
            line_buf.push(bytes[i]);
            i += 1;
        }
        out.push_str(&String::from_utf8_lossy(&line_buf));
    }
    out
}

fn find_brace_end_from_col(masked_lines: &[&str], open_line: usize, open_col: usize) -> usize {
    let mut depth = 0usize;
    let last_idx = masked_lines.len().saturating_sub(1);
    for (offset, &line) in masked_lines[open_line..].iter().enumerate() {
        let idx = open_line + offset;
        let start_col = if offset == 0 {
            open_col.min(line.len())
        } else {
            0
        };
        for &b in &line.as_bytes()[start_col..] {
            match b {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return idx;
                    }
                }
                _ => {}
            }
        }
    }
    if depth > 0 {
        last_idx
    } else {
        open_line
    }
}

fn count_braces_parens(line: &str) -> (isize, isize) {
    let mut brace_delta = 0isize;
    let mut paren_delta = 0isize;
    for b in line.bytes() {
        match b {
            b'{' => brace_delta += 1,
            b'}' => brace_delta -= 1,
            b'(' => paren_delta += 1,
            b')' => paren_delta -= 1,
            _ => {}
        }
    }
    (brace_delta, paren_delta)
}

/// Strip comments and string literal contents from a single original line when scanning for
/// `require('...')` or `import('...')` calls while preserving the string inside the call itself.
fn extract_call_imports_from_line(
    orig_line: &str,
    masked_line: &str,
    re_masked: &Regex,
    re_orig: &Regex,
    line_num: u32,
    imports: &mut Vec<ParsedImport>,
) {
    let masked_count = re_masked.find_iter(masked_line).count();
    if masked_count == 0 {
        return;
    }
    // Collect uncommented, unquoted spans or simply verify match count; if orig has extra matches
    // hidden inside strings/comments, filter using masked_line token positions when lengths align.
    let orig_matches: Vec<_> = re_orig.captures_iter(orig_line).collect();
    if orig_matches.len() == masked_count {
        for cap in orig_matches {
            if let Some(m) = cap.get(1) {
                imports.push(ParsedImport {
                    raw_target: m.as_str().to_string(),
                    line: line_num,
                });
            }
        }
        return;
    }

    // Fallback when line contains both a string/comment mention and a real call:
    // walk masked_line to find char indices of real calls, map to orig_line if char counts match.
    let masked_chars: Vec<char> = masked_line.chars().collect();
    let orig_chars: Vec<char> = orig_line.chars().collect();
    for m in re_orig.find_iter(orig_line) {
        let char_pos = orig_line[..m.start()].chars().count();
        let allow = if masked_chars.len() == orig_chars.len() {
            masked_chars
                .get(char_pos)
                .is_some_and(|c| c.is_ascii_alphabetic())
        } else {
            // Best-effort if byte/char count differs due to UTF-8 comment normalization.
            true
        };
        if allow {
            if let Some(cap) = re_orig.captures(&orig_line[m.start()..]) {
                if let Some(target) = cap.get(1) {
                    imports.push(ParsedImport {
                        raw_target: target.as_str().to_string(),
                        line: line_num,
                    });
                }
            }
        }
    }
}

fn find_open_brace_from_col(
    masked_lines: &[&str],
    start_idx: usize,
    start_col: usize,
) -> Option<(usize, usize)> {
    let mut paren_d = 0isize;
    let limit = masked_lines.len().min(start_idx + 8);
    for (offset, &line) in masked_lines[start_idx..limit].iter().enumerate() {
        let idx = start_idx + offset;
        let begin = if offset == 0 {
            start_col.min(line.len())
        } else {
            0
        };
        for (rel_col, &b) in line.as_bytes()[begin..].iter().enumerate() {
            match b {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'{' if paren_d <= 0 => return Some((idx, begin + rel_col)),
                b';' if paren_d <= 0 => return None,
                _ => {}
            }
        }
    }
    None
}

/// Inspects lines starting at `start_idx` after `var_name` to see if the initializer is an arrow
/// function (`=>`) or `function(...)` expression. Returns `Some((line_idx, Some(open_brace_col)))`
/// for a brace body, or `Some((arrow_line_idx, None))` for an expression arrow.
fn detect_assigned_function(
    masked_lines: &[&str],
    start_idx: usize,
    after_name_byte: usize,
) -> Option<(usize, Option<usize>)> {
    let mut found_assign = false;
    let mut paren_d = 0isize;
    let mut bracket_d = 0isize;
    let mut brace_d = 0isize;

    let limit = masked_lines.len().min(start_idx + 6);
    for (offset, &line) in masked_lines[start_idx..limit].iter().enumerate() {
        let idx = start_idx + offset;
        let bytes = line.as_bytes();
        let mut i = if offset == 0 {
            after_name_byte.min(bytes.len())
        } else {
            0
        };
        while i < bytes.len() {
            let b = bytes[i];
            if !found_assign {
                match b {
                    b'(' => paren_d += 1,
                    b')' => paren_d -= 1,
                    b'[' => bracket_d += 1,
                    b']' => bracket_d -= 1,
                    b'{' => brace_d += 1,
                    b'}' => brace_d -= 1,
                    b';' if paren_d <= 0 && bracket_d <= 0 && brace_d <= 0 => return None,
                    b'=' if paren_d == 0 && bracket_d == 0 && brace_d == 0 => {
                        let prev = if i > 0 { bytes[i - 1] } else { b' ' };
                        let next = if i + 1 < bytes.len() {
                            bytes[i + 1]
                        } else {
                            b' '
                        };
                        if !matches!(prev, b'!' | b'<' | b'>' | b'=')
                            && !matches!(next, b'=' | b'>')
                        {
                            found_assign = true;
                        }
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }

            // Inside RHS of `=`
            if paren_d == 0 && bracket_d == 0 && brace_d == 0 {
                // Check for `=>`
                if b == b'=' && i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    let rest = line[i + 2..].trim_start();
                    if rest.starts_with('{') {
                        let col = line.len() - rest.len();
                        return Some((idx, Some(col)));
                    }
                    if rest.is_empty() {
                        if let Some(&next_line) = masked_lines.get(idx + 1) {
                            let next_trim = next_line.trim_start();
                            if next_trim.starts_with('{') {
                                let col = next_line.len() - next_trim.len();
                                return Some((idx + 1, Some(col)));
                            }
                        }
                    }
                    return Some((idx, None));
                }
                // Check for `function` keyword at word boundary
                if line[i..].starts_with("function") {
                    let prev_ok = i == 0
                        || !(bytes[i - 1].is_ascii_alphanumeric()
                            || bytes[i - 1] == b'_'
                            || bytes[i - 1] == b'$');
                    let after = i + 8;
                    let next_ok = after >= bytes.len()
                        || !(bytes[after].is_ascii_alphanumeric()
                            || bytes[after] == b'_'
                            || bytes[after] == b'$');
                    if prev_ok && next_ok {
                        return Some(
                            find_open_brace_from_col(masked_lines, idx, after)
                                .map(|(ol, oc)| (ol, Some(oc)))
                                .unwrap_or((idx, None)),
                        );
                    }
                }
                if b == b'{' || b == b';' {
                    return None;
                }
            }

            match b {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'[' => bracket_d += 1,
                b']' => bracket_d -= 1,
                b'{' => brace_d += 1,
                b'}' => brace_d -= 1,
                _ => {}
            }
            i += 1;
        }
    }
    None
}

fn find_expression_arrow_end(masked_lines: &[&str], arrow_idx: usize) -> usize {
    let mut paren_d = 0isize;
    let mut bracket_d = 0isize;
    let mut brace_d = 0isize;
    let mut seen_arrow = false;

    let limit = masked_lines.len().min(arrow_idx + 16);
    for (offset, &line) in masked_lines[arrow_idx..limit].iter().enumerate() {
        let idx = arrow_idx + offset;
        let bytes = line.as_bytes();
        let mut i = 0usize;
        if !seen_arrow {
            if let Some(pos) = line.find("=>") {
                seen_arrow = true;
                i = pos + 2;
            }
        }
        while i < bytes.len() {
            match bytes[i] {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'[' => bracket_d += 1,
                b']' => bracket_d -= 1,
                b'{' => brace_d += 1,
                b'}' => brace_d -= 1,
                b';' if paren_d <= 0 && bracket_d <= 0 && brace_d <= 0 => return idx,
                _ => {}
            }
            i += 1;
        }
        if seen_arrow && paren_d <= 0 && bracket_d <= 0 && brace_d <= 0 {
            let trimmed = line.trim();
            if !trimmed.is_empty()
                && !trimmed.ends_with("=>")
                && !trimmed.ends_with('+')
                && !trimmed.ends_with('-')
                && !trimmed.ends_with("&&")
                && !trimmed.ends_with("||")
                && !trimmed.ends_with("??")
                && !trimmed.ends_with('?')
                && !trimmed.ends_with(':')
                && !trimmed.ends_with(',')
                && !trimmed.ends_with('.')
                && !trimmed.ends_with('(')
            {
                return idx;
            }
        }
    }
    arrow_idx
}

fn find_type_alias_end(masked_lines: &[&str], start_idx: usize) -> usize {
    let mut paren_d = 0isize;
    let mut bracket_d = 0isize;
    let mut brace_d = 0isize;
    let limit = masked_lines.len().min(start_idx + 24);
    for (offset, &line) in masked_lines[start_idx..limit].iter().enumerate() {
        let idx = start_idx + offset;
        for b in line.bytes() {
            match b {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'[' => bracket_d += 1,
                b']' => bracket_d -= 1,
                b'{' => brace_d += 1,
                b'}' => brace_d -= 1,
                b';' if paren_d <= 0 && bracket_d <= 0 && brace_d <= 0 => return idx,
                _ => {}
            }
        }
        if paren_d <= 0 && bracket_d <= 0 && brace_d <= 0 {
            let trimmed = line.trim();
            if trimmed.ends_with('}') {
                return idx;
            }
            if offset > 0
                && !trimmed.is_empty()
                && !trimmed.starts_with('|')
                && !trimmed.starts_with('&')
                && !trimmed.ends_with('|')
                && !trimmed.ends_with('&')
                && !trimmed.ends_with('=')
                && !trimmed.ends_with(',')
            {
                return idx;
            }
        }
    }
    start_idx
}

fn collect_signature_lines(
    orig_lines: &[&str],
    masked_lines: &[&str],
    start_idx: usize,
    stop_at_arrow: bool,
) -> String {
    let mut raw = String::new();
    let mut paren_d = 0isize;
    let mut seen_assign = !stop_at_arrow;
    let limit = orig_lines.len().min(masked_lines.len()).min(start_idx + 6);
    for idx in start_idx..limit {
        if !raw.is_empty() {
            raw.push(' ');
        }
        let orig = orig_lines[idx];
        let masked = masked_lines[idx];
        let bytes = masked.as_bytes();
        let mut cut_pos: Option<usize> = None;
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'=' if !seen_assign && paren_d <= 0 => {
                    let prev = if i > 0 { bytes[i - 1] } else { b' ' };
                    let next = if i + 1 < bytes.len() { bytes[i + 1] } else { b' ' };
                    if !matches!(prev, b'!' | b'<' | b'>' | b'=') && !matches!(next, b'=' | b'>') {
                        seen_assign = true;
                    }
                }
                b'{' if paren_d <= 0 => {
                    cut_pos = Some(i);
                    break;
                }
                b';' if paren_d <= 0 => {
                    cut_pos = Some(i);
                    break;
                }
                b'=' if stop_at_arrow
                    && seen_assign
                    && paren_d <= 0
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'>' =>
                {
                    cut_pos = Some(i + 2);
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        if let Some(pos) = cut_pos {
            let prefix = if orig.is_char_boundary(pos) {
                &orig[..pos]
            } else {
                orig
            };
            raw.push_str(prefix.trim());
            break;
        }
        raw.push_str(orig.trim());
        if idx == start_idx && paren_d <= 0 && !masked.contains('(') {
            break;
        }
        if paren_d <= 0 && (masked.contains(')') || idx > start_idx) {
            let next_starts_body = masked_lines
                .get(idx + 1)
                .map(|l| {
                    let t = l.trim_start();
                    t.starts_with('{') || (stop_at_arrow && t.starts_with("=>"))
                })
                .unwrap_or(false);
            if next_starts_body {
                break;
            }
        }
    }
    clean_signature(&raw, 180)
}

fn find_header_open_brace_or_end(
    masked_lines: &[&str],
    start_idx: usize,
) -> (Option<(usize, usize)>, usize) {
    let mut paren_d = 0isize;
    let limit = masked_lines.len().min(start_idx + 8);
    for (offset, &line) in masked_lines[start_idx..limit].iter().enumerate() {
        let idx = start_idx + offset;
        for (col, &b) in line.as_bytes().iter().enumerate() {
            match b {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'{' if paren_d <= 0 => {
                    return (
                        Some((idx, col)),
                        find_brace_end_from_col(masked_lines, idx, col),
                    );
                }
                b';' if paren_d <= 0 => return (None, idx),
                _ => {}
            }
        }
    }
    (None, start_idx)
}

fn is_upper_const_name(name: &str) -> bool {
    name.len() >= 2
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

pub fn parse_js_ts(rel_path: &str, content: &str, lang: Language) -> ParseOutput {
    let raw_masked = mask_strings_and_comments(content, CommentStyle::CStyle);
    let masked = mask_single_quoted_per_line(&raw_masked);
    let orig_lines: Vec<&str> = content.lines().collect();
    let masked_lines: Vec<&str> = masked.lines().collect();
    let line_count = orig_lines.len() as u32;
    let usable_len = orig_lines.len().min(masked_lines.len());

    let module_doc = extract_module_doc(&orig_lines, &["///", "//"]);

    let mut symbols: Vec<ParsedSymbol> = Vec::new();
    let mut imports: Vec<ParsedImport> = Vec::new();
    let mut scopes: Vec<Scope> = Vec::new();

    let mut brace_depth: usize = 0;
    let mut paren_depth: isize = 0;
    let mut in_import_export_stmt = false;

    for idx in 0..usable_len {
        let orig_line = orig_lines[idx];
        let masked_line = masked_lines[idx];
        let line_num = (idx + 1) as u32;
        let trimmed_masked = masked_line.trim();

        // 1. Imports (check masked_line is not commented out, extract target from orig_line)
        if !trimmed_masked.is_empty() {
            if re_import_export_start().is_match(masked_line) {
                if re_masked_from().is_match(masked_line) {
                    if let Some(cap) = re_from_quote().captures(orig_line) {
                        if let Some(m) = cap.get(1) {
                            imports.push(ParsedImport {
                                raw_target: m.as_str().to_string(),
                                line: line_num,
                            });
                        }
                    }
                    in_import_export_stmt = false;
                } else if re_masked_side_effect().is_match(masked_line) {
                    if let Some(cap) = re_side_effect_quote().captures(orig_line) {
                        if let Some(m) = cap.get(1) {
                            imports.push(ParsedImport {
                                raw_target: m.as_str().to_string(),
                                line: line_num,
                            });
                        }
                    }
                    in_import_export_stmt = false;
                } else if trimmed_masked.starts_with("import") && !masked_line.contains(';') {
                    // Could be multi-line `import { ... } from '...'` or `export { ... } from '...'`
                    if !re_masked_dyn_import().is_match(masked_line) {
                        in_import_export_stmt = true;
                    }
                } else if re_export_brace_start().is_match(masked_line)
                    && !masked_line.contains(';')
                {
                    in_import_export_stmt = true;
                }
            } else if in_import_export_stmt {
                if re_masked_from().is_match(masked_line) {
                    if let Some(cap) = re_from_quote().captures(orig_line) {
                        if let Some(m) = cap.get(1) {
                            imports.push(ParsedImport {
                                raw_target: m.as_str().to_string(),
                                line: line_num,
                            });
                        }
                    }
                    in_import_export_stmt = false;
                } else if masked_line.contains(';') {
                    in_import_export_stmt = false;
                }
            }

            if re_masked_require().is_match(masked_line) {
                extract_call_imports_from_line(
                    orig_line,
                    masked_line,
                    re_masked_require(),
                    re_require_quote(),
                    line_num,
                    &mut imports,
                );
            }
            if re_masked_dyn_import().is_match(masked_line) {
                extract_call_imports_from_line(
                    orig_line,
                    masked_line,
                    re_masked_dyn_import(),
                    re_dyn_import_quote(),
                    line_num,
                    &mut imports,
                );
            }
        }

        // 2. Symbol extraction at valid scope depth (when not continuing a multi-line signature)
        let top_scope = scopes.last();
        let at_module_or_ns_level = match top_scope {
            None => brace_depth == 0,
            Some(s) => s.kind == ScopeKind::Namespace && brace_depth == s.target_depth,
        };
        let in_class_body = match top_scope {
            Some(s) => s.kind == ScopeKind::Class && brace_depth == s.target_depth,
            None => false,
        };
        let in_interface_body = match top_scope {
            Some(s) => s.kind == ScopeKind::Interface && brace_depth == s.target_depth,
            None => false,
        };

        if !trimmed_masked.is_empty() && paren_depth == 0 {
            if at_module_or_ns_level {
                let ns_parent = top_scope.map(|s| s.qualified_name.as_str());

                if let Some(cap) = re_class().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let qname = match ns_parent {
                        Some(p) => format!("{p}.{name}"),
                        None => name.clone(),
                    };
                    let (open_pos, end_idx) = find_header_open_brace_or_end(&masked_lines, idx);
                    let sig = collect_signature_lines(&orig_lines, &masked_lines, idx, false);
                    let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: qname.clone(),
                        kind: SymbolKind::Class,
                        parent: ns_parent.map(str::to_string),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public,
                    });
                    if open_pos.is_some() {
                        scopes.push(Scope {
                            name,
                            qualified_name: qname,
                            kind: ScopeKind::Class,
                            target_depth: brace_depth + 1,
                            end_idx,
                        });
                    }
                } else if let Some(cap) = re_interface().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let qname = match ns_parent {
                        Some(p) => format!("{p}.{name}"),
                        None => name.clone(),
                    };
                    let (open_pos, end_idx) = find_header_open_brace_or_end(&masked_lines, idx);
                    let sig = collect_signature_lines(&orig_lines, &masked_lines, idx, false);
                    let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: qname.clone(),
                        kind: SymbolKind::Interface,
                        parent: ns_parent.map(str::to_string),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public,
                    });
                    if open_pos.is_some() {
                        scopes.push(Scope {
                            name,
                            qualified_name: qname,
                            kind: ScopeKind::Interface,
                            target_depth: brace_depth + 1,
                            end_idx,
                        });
                    }
                } else if let Some(cap) = re_enum().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let qname = match ns_parent {
                        Some(p) => format!("{p}.{name}"),
                        None => name.clone(),
                    };
                    let (_, end_idx) = find_header_open_brace_or_end(&masked_lines, idx);
                    let sig = collect_signature_lines(&orig_lines, &masked_lines, idx, false);
                    let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                    symbols.push(ParsedSymbol {
                        name,
                        qualified_name: qname,
                        kind: SymbolKind::Enum,
                        parent: ns_parent.map(str::to_string),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public,
                    });
                } else if let Some(cap) = re_namespace().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let qname = match ns_parent {
                        Some(p) => format!("{p}.{name}"),
                        None => name.clone(),
                    };
                    let (open_pos, end_idx) = find_header_open_brace_or_end(&masked_lines, idx);
                    let sig = collect_signature_lines(&orig_lines, &masked_lines, idx, false);
                    let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: qname.clone(),
                        kind: SymbolKind::Namespace,
                        parent: ns_parent.map(str::to_string),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public,
                    });
                    if open_pos.is_some() {
                        scopes.push(Scope {
                            name,
                            qualified_name: qname,
                            kind: ScopeKind::Namespace,
                            target_depth: brace_depth + 1,
                            end_idx,
                        });
                    }
                } else if let Some(cap) = re_type_alias().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let qname = match ns_parent {
                        Some(p) => format!("{p}.{name}"),
                        None => name.clone(),
                    };
                    let end_idx = find_type_alias_end(&masked_lines, idx);
                    let sig = clean_signature(orig_line, 180);
                    let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                    symbols.push(ParsedSymbol {
                        name,
                        qualified_name: qname,
                        kind: SymbolKind::TypeAlias,
                        parent: ns_parent.map(str::to_string),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public,
                    });
                } else if let Some(cap) = re_function().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    if !is_control_flow(&name) {
                        let qname = match ns_parent {
                            Some(p) => format!("{p}.{name}"),
                            None => name.clone(),
                        };
                        let (_, end_idx) = find_header_open_brace_or_end(&masked_lines, idx);
                        let sig = collect_signature_lines(&orig_lines, &masked_lines, idx, false);
                        let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                        symbols.push(ParsedSymbol {
                            name,
                            qualified_name: qname,
                            kind: SymbolKind::Function,
                            parent: ns_parent.map(str::to_string),
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: (end_idx + 1) as u32,
                            is_public,
                        });
                    }
                } else if let Some(cap) = re_var_decl().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let after_name_byte = cap.get(2).map(|m| m.end()).unwrap_or(0);
                    if let Some((body_idx, open_col_opt)) =
                        detect_assigned_function(&masked_lines, idx, after_name_byte)
                    {
                        let end_idx = match open_col_opt {
                            Some(col) => find_brace_end_from_col(&masked_lines, body_idx, col),
                            None => find_expression_arrow_end(&masked_lines, body_idx),
                        };
                        let qname = match ns_parent {
                            Some(p) => format!("{p}.{name}"),
                            None => name.clone(),
                        };
                        let sig = collect_signature_lines(&orig_lines, &masked_lines, idx, true);
                        let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                        symbols.push(ParsedSymbol {
                            name,
                            qualified_name: qname,
                            kind: SymbolKind::Function,
                            parent: ns_parent.map(str::to_string),
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: (end_idx + 1) as u32,
                            is_public,
                        });
                    } else if is_upper_const_name(&name) && is_public {
                        let qname = match ns_parent {
                            Some(p) => format!("{p}.{name}"),
                            None => name.clone(),
                        };
                        let sig = clean_signature(orig_line, 180);
                        let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                        symbols.push(ParsedSymbol {
                            name,
                            qualified_name: qname,
                            kind: SymbolKind::Const,
                            parent: ns_parent.map(str::to_string),
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: line_num,
                            is_public: true,
                        });
                    }
                }
            } else if in_class_body || in_interface_body {
                let class_scope = top_scope.expect("scope exists");
                if let Some(cap) = re_class_method().captures(masked_line) {
                    let prefix = &cap[1];
                    let name = cap[2].to_string();
                    if !is_control_flow(&name) {
                        let is_private = prefix
                            .split_whitespace()
                            .any(|w| w == "private" || w == "protected")
                            || name.starts_with('#');
                        let (_, end_idx) = find_header_open_brace_or_end(&masked_lines, idx);
                        let sig = collect_signature_lines(&orig_lines, &masked_lines, idx, false);
                        let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: format!("{}.{}", class_scope.qualified_name, name),
                            kind: SymbolKind::Method,
                            parent: Some(class_scope.name.clone()),
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: (end_idx + 1) as u32,
                            is_public: !is_private,
                        });
                    }
                } else if in_class_body {
                    if let Some(cap) = re_class_arrow_prop().captures(masked_line) {
                        let prefix = &cap[1];
                        let name = cap[2].to_string();
                        if !is_control_flow(&name) {
                            let after_name_byte = cap.get(2).map(|m| m.end()).unwrap_or(0);
                            if let Some((body_idx, open_col_opt)) =
                                detect_assigned_function(&masked_lines, idx, after_name_byte)
                            {
                                let is_private = prefix
                                    .split_whitespace()
                                    .any(|w| w == "private" || w == "protected")
                                    || name.starts_with('#');
                                let end_idx = match open_col_opt {
                                    Some(col) => {
                                        find_brace_end_from_col(&masked_lines, body_idx, col)
                                    }
                                    None => find_expression_arrow_end(&masked_lines, body_idx),
                                };
                                let sig =
                                    collect_signature_lines(&orig_lines, &masked_lines, idx, true);
                                let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                                symbols.push(ParsedSymbol {
                                    name: name.clone(),
                                    qualified_name: format!(
                                        "{}.{}",
                                        class_scope.qualified_name, name
                                    ),
                                    kind: SymbolKind::Method,
                                    parent: Some(class_scope.name.clone()),
                                    signature: sig,
                                    doc,
                                    start_line: line_num,
                                    end_line: (end_idx + 1) as u32,
                                    is_public: !is_private,
                                });
                            }
                        }
                    }
                }
            }
        }

        // 3. Update brace/paren depth and pop closed scopes
        let (bd, pd) = count_braces_parens(masked_line);
        if bd >= 0 {
            brace_depth += bd as usize;
        } else {
            brace_depth = brace_depth.saturating_sub((-bd) as usize);
        }
        paren_depth = (paren_depth + pd).max(0);

        while let Some(top) = scopes.last() {
            if idx >= top.end_idx {
                scopes.pop();
            } else {
                break;
            }
        }
    }

    let refs: Vec<ParsedRef> = extract_refs(&masked_lines, &symbols, JS_TS_KEYWORDS);
    let is_entry_point = is_entry_point_path(rel_path, lang);

    ParseOutput {
        language: lang,
        line_count,
        module_doc,
        symbols,
        imports,
        refs,
        is_entry_point,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ts_classes_interfaces_arrows_and_imports() {
        let src = r#"// Top-level module overview.
import { foo, bar } from './utils';
import type { Config } from "../types/config";
import './side_effect';
const fs = require('fs');
const lazy = () => import('./lazy');
export {
    Alpha,
    Beta,
} from './reexport';

export const MAX_RETRIES = 5;

export interface Repo<T> {
    find(id: string): Promise<T>;
}

export type Handler = (
    req: string,
    res: number
) => Promise<void>;

export class Service {
    private count: number = 0;

    constructor(name: string) {}

    public async getItem(id: string): Promise<string> {
        return id;
    }

    private helper() {}

    onEvent = async (ev: Event): Promise<void> => {
        this.count += 1;
    };
}

export const add = (a: number, b: number): number => a + b;
export const fnTyped: (x: number) => number = (x) => x * 2;
"#;
        let out = parse_js_ts("src/service.ts", src, Language::TypeScript);
        assert_eq!(out.module_doc.as_deref(), Some("Top-level module overview."));
        let imp_targets: Vec<&str> = out.imports.iter().map(|i| i.raw_target.as_str()).collect();
        assert!(imp_targets.contains(&"./utils"));
        assert!(imp_targets.contains(&"../types/config"));
        assert!(imp_targets.contains(&"./side_effect"));
        assert!(imp_targets.contains(&"fs"));
        assert!(imp_targets.contains(&"./lazy"));
        assert!(imp_targets.contains(&"./reexport"));

        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "MAX_RETRIES" && s.kind == SymbolKind::Const && s.is_public));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Repo" && s.kind == SymbolKind::Interface && s.is_public));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "find" && s.kind == SymbolKind::Method && s.parent.as_deref() == Some("Repo")));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Handler" && s.kind == SymbolKind::TypeAlias));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Service" && s.kind == SymbolKind::Class && s.is_public));
        assert!(out.symbols.iter().any(|s| s.qualified_name == "Service.getItem" && s.is_public));
        assert!(out.symbols.iter().any(|s| s.qualified_name == "Service.helper" && !s.is_public));
        assert!(out.symbols.iter().any(|s| s.qualified_name == "Service.onEvent" && s.kind == SymbolKind::Method));
        assert!(out.symbols.iter().any(|s| s.name == "add" && s.kind == SymbolKind::Function && s.is_public));
        assert!(out.symbols.iter().any(|s| s.name == "fnTyped" && s.kind == SymbolKind::Function && s.is_public));
    }
}
