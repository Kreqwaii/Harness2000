pub mod c_cpp;
pub mod generic;
pub mod go_jvm_cs;
pub mod js_ts;
pub mod luau;
pub mod python;
pub mod rust;

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use crate::model::{Language, ParseOutput, ParsedRef, ParsedSymbol};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentStyle {
    CStyle,
    Hash,
    Lua,
    Sql,
}

pub fn detect_language(rel_path: &str) -> Language {
    let file_name = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let lower = file_name.to_ascii_lowercase();

    match lower.as_str() {
        "cmakelists.txt" => return Language::CMake,
        "makefile" | "gnumakefile" | "dockerfile" => return Language::Shell,
        "go.mod" => return Language::Other,
        _ => {}
    }

    if lower.starts_with("dockerfile.") {
        return Language::Shell;
    }

    let ext = match lower.rsplit_once('.') {
        Some((_, e)) => e,
        None => return Language::Other,
    };

    match ext {
        "c" => Language::C,
        "h" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "inl" | "ipp" | "c++" | "h++" => {
            Language::Cpp
        }
        "rs" => Language::Rust,
        "js" | "jsx" | "mjs" | "cjs" => Language::JavaScript,
        "ts" | "tsx" | "mts" | "cts" => Language::TypeScript,
        "py" | "pyi" | "pyw" => Language::Python,
        "lua" | "luau" => Language::Luau,
        "go" => Language::Go,
        "cs" => Language::CSharp,
        "java" => Language::Java,
        "kt" | "kts" => Language::Kotlin,
        "swift" => Language::Swift,
        "php" | "phtml" => Language::Php,
        "dart" => Language::Dart,
        "sh" | "bash" | "zsh" | "fish" | "mk" => Language::Shell,
        "ps1" | "psm1" | "psd1" => Language::PowerShell,
        "sql" => Language::Sql,
        "cmake" => Language::CMake,
        "toml" => Language::Toml,
        "json" | "jsonc" => Language::Json,
        "yaml" | "yml" => Language::Yaml,
        "md" | "markdown" | "mdx" => Language::Markdown,
        "html" | "htm" | "vue" | "svelte" => Language::Html,
        "css" | "scss" | "less" | "sass" => Language::Css,
        _ => Language::Other,
    }
}

pub fn is_entry_point_path(rel_path: &str, lang: Language) -> bool {
    let depth = rel_path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
        .count();
    let file_name = rel_path.rsplit(['/', '\\']).next().unwrap_or(rel_path);
    let lower = file_name.to_ascii_lowercase();

    if matches!(
        lower.as_str(),
        "lib.rs"
            | "__main__.py"
            | "program.cs"
            | "cargo.toml"
            | "package.json"
            | "cmakelists.txt"
            | "pyproject.toml"
            | "go.mod"
            | "makefile"
    ) {
        return true;
    }

    if depth <= 2
        && matches!(
            lower.as_str(),
            "init.lua" | "init.luau" | "index.html" | "index.htm"
        )
    {
        return true;
    }

    if let Some((stem, _ext)) = lower.rsplit_once('.') {
        if matches!(stem, "main" | "app" | "server" | "cli")
            && (lang.is_code() || lang == Language::Other)
        {
            return true;
        }
        if stem == "index"
            && depth <= 2
            && (lang.is_code() || lang == Language::Other)
        {
            return true;
        }
    }

    false
}

pub fn parse_file(rel_path: &str, content: &str) -> ParseOutput {
    let lang = detect_language(rel_path);
    let mut output = match lang {
        Language::C | Language::Cpp => c_cpp::parse_c_cpp(rel_path, content, lang),
        Language::Rust => rust::parse_rust(rel_path, content),
        Language::JavaScript | Language::TypeScript => js_ts::parse_js_ts(rel_path, content, lang),
        Language::Python => python::parse_python(rel_path, content),
        Language::Luau => luau::parse_luau(rel_path, content),
        Language::Go
        | Language::CSharp
        | Language::Java
        | Language::Kotlin
        | Language::Swift
        | Language::Php
        | Language::Dart => go_jvm_cs::parse_go_jvm_cs(rel_path, content, lang),
        _ => generic::parse_generic(rel_path, content, lang),
    };

    let actual_lines = content.lines().count() as u32;
    if output.line_count == 0 && actual_lines > 0 {
        output.line_count = actual_lines;
    }
    let max_line = output.line_count.max(actual_lines);

    output.language = lang;
    output.is_entry_point = output.is_entry_point || is_entry_point_path(rel_path, lang);

    // Normalize symbol ranges and deduplicate by (qualified_name, kind, start_line).
    let mut deduped_symbols: Vec<ParsedSymbol> = Vec::with_capacity(output.symbols.len());
    let mut seen_symbols: HashMap<(String, &'static str, u32), usize> = HashMap::new();

    for mut sym in output.symbols {
        if sym.start_line == 0 {
            sym.start_line = 1;
        }
        if max_line > 0 && sym.start_line > max_line {
            sym.start_line = max_line;
        }
        if sym.end_line < sym.start_line {
            sym.end_line = sym.start_line;
        }
        if max_line > 0 && sym.end_line > max_line {
            sym.end_line = max_line;
        }

        let key = (sym.qualified_name.clone(), sym.kind.as_str(), sym.start_line);
        if let Some(&existing_idx) = seen_symbols.get(&key) {
            let existing = &mut deduped_symbols[existing_idx];
            let new_span = sym.end_line - sym.start_line;
            let old_span = existing.end_line - existing.start_line;
            if new_span > old_span
                || (new_span == old_span && sym.doc.is_some() && existing.doc.is_none())
                || (new_span == old_span && sym.signature.len() > existing.signature.len())
            {
                *existing = sym;
            }
        } else {
            seen_symbols.insert(key, deduped_symbols.len());
            deduped_symbols.push(sym);
        }
    }

    deduped_symbols.sort_by_key(|s| (s.start_line, s.end_line));
    output.symbols = deduped_symbols;

    // Deduplicate imports preserving first order.
    let mut seen_imports: HashSet<(String, u32)> = HashSet::new();
    let mut deduped_imports = Vec::with_capacity(output.imports.len());
    for mut imp in output.imports {
        if imp.line == 0 {
            imp.line = 1;
        }
        if max_line > 0 && imp.line > max_line {
            imp.line = max_line;
        }
        if seen_imports.insert((imp.raw_target.clone(), imp.line)) {
            deduped_imports.push(imp);
        }
    }
    output.imports = deduped_imports;

    // Clamp ref line numbers safely.
    for r in &mut output.refs {
        if r.line == 0 {
            r.line = 1;
        }
        if max_line > 0 && r.line > max_line {
            r.line = max_line;
        }
    }

    output
}

#[inline]
fn push_masked_byte(out: &mut Vec<u8>, b: u8) {
    if b == b'\n' || b == b'\r' {
        out.push(b);
    } else {
        out.push(b' ');
    }
}

fn match_c_char_literal(content: &str, i: usize) -> Option<usize> {
    let bytes = content.as_bytes();
    if i + 2 >= bytes.len() {
        return None;
    }
    let b1 = bytes[i + 1];
    if b1 == b'\n' || b1 == b'\r' || b1 == b'\'' {
        return None;
    }
    if b1 == b'\\' {
        let mut j = i + 2;
        if j >= bytes.len() || bytes[j] == b'\n' || bytes[j] == b'\r' {
            return None;
        }
        // Consume the escaped byte (handles '\'' and '\\').
        if bytes[j] >= 0x80 {
            if let Some(ch) = content[j..].chars().next() {
                j += ch.len_utf8();
            } else {
                j += 1;
            }
        } else {
            j += 1;
        }
        let limit = (j + 12).min(bytes.len());
        while j < limit {
            let b = bytes[j];
            if b == b'\'' {
                return Some(j);
            }
            if b == b'\n' || b == b'\r' || b.is_ascii_whitespace() {
                return None;
            }
            j += 1;
        }
        return None;
    }

    let ch = content[i + 1..].chars().next()?;
    let next_pos = i + 1 + ch.len_utf8();
    if bytes.get(next_pos) == Some(&b'\'') {
        Some(next_pos)
    } else {
        None
    }
}

fn match_rust_raw_string(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
    let r_end = if bytes[i] == b'r' {
        i + 1
    } else if (bytes[i] == b'b' || bytes[i] == b'c') && bytes.get(i + 1) == Some(&b'r') {
        i + 2
    } else {
        return None;
    };

    if i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_') {
        return None;
    }

    let mut hashes = 0usize;
    while bytes.get(r_end + hashes) == Some(&b'#') {
        hashes += 1;
    }
    if bytes.get(r_end + hashes) == Some(&b'"') {
        Some((r_end + hashes + 1, hashes))
    } else {
        None
    }
}

fn match_lua_long_open(bytes: &[u8], start: usize) -> Option<(usize, usize)> {
    if bytes.get(start) != Some(&b'[') {
        return None;
    }
    let mut eq = 0usize;
    while bytes.get(start + 1 + eq) == Some(&b'=') {
        eq += 1;
    }
    if bytes.get(start + 1 + eq) == Some(&b'[') {
        Some((start + 2 + eq, eq))
    } else {
        None
    }
}

fn is_lua_long_close(bytes: &[u8], pos: usize, eq_count: usize) -> bool {
    if bytes.get(pos) != Some(&b']') {
        return false;
    }
    for k in 0..eq_count {
        if bytes.get(pos + 1 + k) != Some(&b'=') {
            return false;
        }
    }
    bytes.get(pos + 1 + eq_count) == Some(&b']')
}

pub fn mask_strings_and_comments(content: &str, style: CommentStyle) -> String {
    let bytes = content.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        match style {
            CommentStyle::CStyle => {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    while i < len && bytes[i] != b'\n' {
                        push_masked_byte(&mut out, bytes[i]);
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    while i < len {
                        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            out.push(b' ');
                            out.push(b' ');
                            i += 2;
                            break;
                        }
                        push_masked_byte(&mut out, bytes[i]);
                        i += 1;
                    }
                    continue;
                }
                if let Some((body_start, hashes)) = match_rust_raw_string(bytes, i) {
                    out.extend_from_slice(&bytes[i..body_start]);
                    i = body_start;
                    while i < len {
                        if bytes[i] == b'"'
                            && i + 1 + hashes <= len
                            && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                        {
                            out.extend_from_slice(&bytes[i..i + 1 + hashes]);
                            i += 1 + hashes;
                            break;
                        }
                        push_masked_byte(&mut out, bytes[i]);
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(b'"');
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                            if i < len {
                                push_masked_byte(&mut out, bytes[i]);
                                i += 1;
                            }
                        } else if bytes[i] == b'"' {
                            out.push(b'"');
                            i += 1;
                            break;
                        } else {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    }
                    continue;
                }
                if bytes[i] == b'`' {
                    out.push(b'`');
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                            if i < len {
                                push_masked_byte(&mut out, bytes[i]);
                                i += 1;
                            }
                        } else if bytes[i] == b'`' {
                            out.push(b'`');
                            i += 1;
                            break;
                        } else {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    }
                    continue;
                }
                if bytes[i] == b'\'' {
                    if let Some(close_idx) = match_c_char_literal(content, i) {
                        out.push(b'\'');
                        for &b in &bytes[i + 1..close_idx] {
                            push_masked_byte(&mut out, b);
                        }
                        out.push(b'\'');
                        i = close_idx + 1;
                        continue;
                    }
                }
            }
            CommentStyle::Hash => {
                if bytes[i] == b'#' {
                    while i < len && bytes[i] != b'\n' {
                        push_masked_byte(&mut out, bytes[i]);
                        i += 1;
                    }
                    continue;
                }
                if (bytes[i] == b'"' || bytes[i] == b'\'')
                    && bytes.get(i + 1) == Some(&bytes[i])
                    && bytes.get(i + 2) == Some(&bytes[i])
                {
                    let q = bytes[i];
                    out.extend_from_slice(&[q, q, q]);
                    i += 3;
                    while i < len {
                        if bytes[i] == b'\\' {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                            if i < len {
                                push_masked_byte(&mut out, bytes[i]);
                                i += 1;
                            }
                        } else if bytes[i] == q
                            && bytes.get(i + 1) == Some(&q)
                            && bytes.get(i + 2) == Some(&q)
                        {
                            out.extend_from_slice(&[q, q, q]);
                            i += 3;
                            break;
                        } else {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    }
                    continue;
                }
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    let q = bytes[i];
                    out.push(q);
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                            if i < len {
                                push_masked_byte(&mut out, bytes[i]);
                                i += 1;
                            }
                        } else if bytes[i] == q {
                            out.push(q);
                            i += 1;
                            break;
                        } else {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    }
                    continue;
                }
            }
            CommentStyle::Lua => {
                if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    if let Some((body_start, eq_count)) = match_lua_long_open(bytes, i + 2) {
                        for _ in i..body_start {
                            out.push(b' ');
                        }
                        i = body_start;
                        while i < len {
                            if is_lua_long_close(bytes, i, eq_count) {
                                let close_len = 2 + eq_count;
                                for _ in 0..close_len {
                                    out.push(b' ');
                                }
                                i += close_len;
                                break;
                            }
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    } else {
                        while i < len && bytes[i] != b'\n' {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    }
                    continue;
                }
                if let Some((body_start, eq_count)) = match_lua_long_open(bytes, i) {
                    out.extend_from_slice(&bytes[i..body_start]);
                    i = body_start;
                    while i < len {
                        if is_lua_long_close(bytes, i, eq_count) {
                            let close_len = 2 + eq_count;
                            out.extend_from_slice(&bytes[i..i + close_len]);
                            i += close_len;
                            break;
                        }
                        push_masked_byte(&mut out, bytes[i]);
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'"' || bytes[i] == b'\'' || bytes[i] == b'`' {
                    let q = bytes[i];
                    out.push(q);
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                            if i < len {
                                push_masked_byte(&mut out, bytes[i]);
                                i += 1;
                            }
                        } else if bytes[i] == q {
                            out.push(q);
                            i += 1;
                            break;
                        } else {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    }
                    continue;
                }
            }
            CommentStyle::Sql => {
                if bytes[i] == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    while i < len && bytes[i] != b'\n' {
                        push_masked_byte(&mut out, bytes[i]);
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    while i < len {
                        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            out.push(b' ');
                            out.push(b' ');
                            i += 2;
                            break;
                        }
                        push_masked_byte(&mut out, bytes[i]);
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'\'' || bytes[i] == b'"' {
                    let q = bytes[i];
                    out.push(q);
                    i += 1;
                    while i < len {
                        if bytes[i] == q {
                            if bytes.get(i + 1) == Some(&q) {
                                out.push(b' ');
                                out.push(b' ');
                                i += 2;
                            } else {
                                out.push(q);
                                i += 1;
                                break;
                            }
                        } else {
                            push_masked_byte(&mut out, bytes[i]);
                            i += 1;
                        }
                    }
                    continue;
                }
            }
        }

        if bytes[i] < 0x80 {
            out.push(bytes[i]);
            i += 1;
        } else {
            let ch = content[i..].chars().next().unwrap();
            let end = i + ch.len_utf8();
            out.extend_from_slice(&bytes[i..end]);
            i = end;
        }
    }

    String::from_utf8(out).expect("mask_strings_and_comments produced invalid UTF-8")
}

pub fn find_brace_block_end(masked_lines: &[&str], start_idx: usize) -> usize {
    if masked_lines.is_empty() {
        return 0;
    }
    let last_idx = masked_lines.len() - 1;
    if start_idx >= masked_lines.len() {
        return last_idx;
    }

    let mut found_open = false;
    let mut depth = 0usize;
    let mut paren_bracket_depth = 0usize;
    let search_limit = (start_idx + 8).min(last_idx);

    for (idx, line) in masked_lines.iter().enumerate().skip(start_idx) {
        if !found_open && idx > search_limit {
            return start_idx;
        }
        for &b in line.as_bytes() {
            if !found_open {
                match b {
                    b'(' | b'[' => paren_bracket_depth += 1,
                    b')' | b']' => paren_bracket_depth = paren_bracket_depth.saturating_sub(1),
                    b';' if paren_bracket_depth == 0 => return idx,
                    b'{' => {
                        found_open = true;
                        depth = 1;
                    }
                    _ => {}
                }
            } else {
                match b {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return idx;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if found_open {
        last_idx
    } else {
        start_idx
    }
}

fn strip_longest_prefix<'a>(trimmed: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    let mut best: Option<&str> = None;
    for &p in prefixes {
        if !p.is_empty() && trimmed.starts_with(p) && best.is_none_or(|b| p.len() > b.len()) {
            best = Some(p);
        }
    }
    best.map(|p| {
        let rest = &trimmed[p.len()..];
        rest.trim()
    })
}

fn is_attribute_line(trimmed: &str) -> bool {
    trimmed.starts_with("#[")
        || trimmed.starts_with('@')
        || (trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2)
}

fn is_separator_only(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| matches!(c, '-' | '=' | '*' | '_' | '/' | '#'))
}

fn clean_block_comment_line(line: &str) -> String {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix("/**") {
        s = rest;
    } else if let Some(rest) = s.strip_prefix("/*!") {
        s = rest;
    } else if let Some(rest) = s.strip_prefix("/*") {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix("*/") {
        s = rest;
    }
    s = s.trim();
    if let Some(rest) = s.strip_prefix('*') {
        s = rest.trim();
    }
    s.to_string()
}

fn truncate_chars_with_ellipsis(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

pub fn extract_doc_comment(
    orig_lines: &[&str],
    def_idx: usize,
    prefixes: &[&str],
) -> Option<String> {
    if def_idx == 0 || orig_lines.is_empty() {
        return None;
    }
    let allow_c_block = prefixes
        .iter()
        .any(|p| p.starts_with('/') || p.starts_with('*'));
    let mut collected_rev: Vec<String> = Vec::new();
    let mut i = def_idx.min(orig_lines.len());
    let mut in_c_block = false;

    while i > 0 {
        i -= 1;
        let trimmed = orig_lines[i].trim();

        if in_c_block {
            let cleaned = clean_block_comment_line(trimmed);
            if !cleaned.is_empty() && !is_separator_only(&cleaned) {
                collected_rev.push(cleaned);
            }
            if trimmed.contains("/*") {
                break;
            }
            continue;
        }

        if trimmed.is_empty() {
            break;
        }

        if let Some(stripped) = strip_longest_prefix(trimmed, prefixes) {
            if !stripped.is_empty() && !is_separator_only(stripped) {
                collected_rev.push(stripped.to_string());
            }
            continue;
        }

        if allow_c_block
            && trimmed.ends_with("*/")
            && (trimmed.starts_with("/*") || trimmed.starts_with('*') || trimmed == "*/")
        {
            let cleaned = clean_block_comment_line(trimmed);
            if !cleaned.is_empty() && !is_separator_only(&cleaned) {
                collected_rev.push(cleaned);
            }
            if trimmed.contains("/*") {
                break;
            } else {
                in_c_block = true;
                continue;
            }
        }

        if collected_rev.is_empty() && is_attribute_line(trimmed) {
            continue;
        }

        break;
    }

    if collected_rev.is_empty() {
        return None;
    }

    collected_rev.reverse();
    let joined = collected_rev
        .into_iter()
        .take(3)
        .collect::<Vec<_>>()
        .join(" ");
    let collapsed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        None
    } else {
        Some(truncate_chars_with_ellipsis(&collapsed, 220))
    }
}

pub fn extract_module_doc(orig_lines: &[&str], prefixes: &[&str]) -> Option<String> {
    if orig_lines.is_empty() {
        return None;
    }

    let allow_c_block = prefixes
        .iter()
        .any(|p| p.starts_with('/') || p.starts_with('*'));
    let allow_py_docstring = prefixes.contains(&"#");
    let allow_lua_block = prefixes.contains(&"--");

    let limit = orig_lines.len().min(15);
    let mut i = 0usize;

    while i < limit {
        let raw = if i == 0 {
            orig_lines[i].strip_prefix('\u{FEFF}').unwrap_or(orig_lines[i])
        } else {
            orig_lines[i]
        };
        let trimmed = raw.trim();

        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        if i == 0 && trimmed.starts_with("#!") && !trimmed.starts_with("#![") {
            i += 1;
            continue;
        }
        if trimmed.starts_with("#![") {
            i += 1;
            continue;
        }

        let mut doc_lines: Vec<String> = Vec::new();

        if allow_lua_block && trimmed.starts_with("--[[") {
            let mut rest = trimmed.trim_start_matches("--[[").trim();
            if let Some(end_pos) = rest.find("]]") {
                rest = rest[..end_pos].trim();
                if !rest.is_empty() && !is_separator_only(rest) {
                    doc_lines.push(rest.to_string());
                }
            } else {
                if !rest.is_empty() && !is_separator_only(rest) {
                    doc_lines.push(rest.to_string());
                }
                i += 1;
                while i < orig_lines.len() && doc_lines.len() < 4 {
                    let t = orig_lines[i].trim();
                    if let Some(end_pos) = t.find("]]") {
                        let before = t[..end_pos].trim();
                        if !before.is_empty() && !is_separator_only(before) {
                            doc_lines.push(before.to_string());
                        }
                        break;
                    }
                    if !t.is_empty() && !is_separator_only(t) {
                        doc_lines.push(t.to_string());
                    }
                    i += 1;
                }
            }
        } else if strip_longest_prefix(trimmed, prefixes).is_some() {
            while i < orig_lines.len() && doc_lines.len() < 4 {
                let t = orig_lines[i].trim();
                if let Some(cleaned) = strip_longest_prefix(t, prefixes) {
                    if !cleaned.is_empty() && !is_separator_only(cleaned) {
                        doc_lines.push(cleaned.to_string());
                    }
                    i += 1;
                } else {
                    break;
                }
            }
        } else if allow_c_block && trimmed.starts_with("/*") {
            let first = clean_block_comment_line(trimmed);
            if !first.is_empty() && !is_separator_only(&first) {
                doc_lines.push(first);
            }
            if !trimmed.contains("*/") {
                i += 1;
                while i < orig_lines.len() && doc_lines.len() < 4 {
                    let t = orig_lines[i].trim();
                    let cleaned = clean_block_comment_line(t);
                    if !cleaned.is_empty() && !is_separator_only(&cleaned) {
                        doc_lines.push(cleaned);
                    }
                    if t.contains("*/") {
                        break;
                    }
                    i += 1;
                }
            }
        } else if allow_py_docstring
            && (trimmed.starts_with("\"\"\"") || trimmed.starts_with("'''"))
        {
            let delim = if trimmed.starts_with("\"\"\"") {
                "\"\"\""
            } else {
                "'''"
            };
            let after = &trimmed[3..];
            if let Some(end_pos) = after.find(delim) {
                let inner = after[..end_pos].trim();
                if !inner.is_empty() && !is_separator_only(inner) {
                    doc_lines.push(inner.to_string());
                }
            } else {
                let inner = after.trim();
                if !inner.is_empty() && !is_separator_only(inner) {
                    doc_lines.push(inner.to_string());
                }
                i += 1;
                while i < orig_lines.len() && doc_lines.len() < 4 {
                    let t = orig_lines[i].trim();
                    if let Some(end_pos) = t.find(delim) {
                        let before = t[..end_pos].trim();
                        if !before.is_empty() && !is_separator_only(before) {
                            doc_lines.push(before.to_string());
                        }
                        break;
                    }
                    if !t.is_empty() && !is_separator_only(t) {
                        doc_lines.push(t.to_string());
                    }
                    i += 1;
                }
            }
        } else {
            return None;
        }

        if doc_lines.is_empty() {
            return None;
        }
        let joined = doc_lines
            .into_iter()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        let collapsed = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return None;
        }
        return Some(truncate_chars_with_ellipsis(&collapsed, 220));
    }

    None
}

pub fn clean_signature(raw: &str, max_len: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let stripped = collapsed.trim_end().trim_end_matches('{').trim_end();
    if max_len == 0 {
        return String::new();
    }
    if stripped.len() <= max_len {
        return stripped.to_string();
    }
    let mut end = max_len.min(stripped.len());
    while end > 0 && !stripped.is_char_boundary(end) {
        end -= 1;
    }
    stripped[..end].trim_end().to_string()
}

pub fn extract_refs(
    masked_lines: &[&str],
    symbols: &[ParsedSymbol],
    keywords: &[&str],
) -> Vec<ParsedRef> {
    if masked_lines.is_empty() {
        return Vec::new();
    }

    let kw_set: HashSet<&str> = keywords.iter().copied().collect();

    // Map each 0-based line index to the innermost enclosing symbol index.
    let mut sym_order: Vec<usize> = (0..symbols.len()).collect();
    sym_order.sort_by_key(|&idx| {
        let s = &symbols[idx];
        let span = s.end_line.saturating_sub(s.start_line);
        (Reverse(span), s.start_line)
    });

    let mut line_owner: Vec<Option<usize>> = vec![None; masked_lines.len()];
    for idx in sym_order {
        let s = &symbols[idx];
        if s.start_line == 0 || s.end_line < s.start_line {
            continue;
        }
        let start = (s.start_line as usize).saturating_sub(1);
        let end = (s.end_line as usize)
            .saturating_sub(1)
            .min(masked_lines.len() - 1);
        if start <= end {
            for slot in &mut line_owner[start..=end] {
                *slot = Some(idx);
            }
        }
    }

    #[derive(Clone)]
    struct Candidate {
        from_symbol: Option<String>,
        target_name: String,
        line: u32,
        priority: u8,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut seen: HashMap<(Option<String>, String), usize> = HashMap::new();

    for (line_idx, &line) in masked_lines.iter().enumerate() {
        let line_num = (line_idx + 1) as u32;
        let owner = line_owner[line_idx].map(|si| &symbols[si]);
        let from_symbol = owner.map(|s| s.qualified_name.clone());
        let owner_short = owner.map(|s| s.name.as_str());

        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0usize;

        while i < len {
            let b = bytes[i];
            if b.is_ascii_alphabetic() || b == b'_' {
                let start = i;
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let tok_len = i - start;
                if tok_len < 3 {
                    continue;
                }
                let ident = &line[start..i];
                if kw_set.contains(ident) {
                    continue;
                }
                if owner_short == Some(ident) {
                    continue;
                }

                // Determine reference priority from trailing context or uppercase lead.
                let rest = &line[i..];
                let rest_trimmed = rest.trim_start_matches([' ', '\t']);
                let has_call_or_path = rest_trimmed.starts_with('(')
                    || rest_trimmed.starts_with("::")
                    || rest_trimmed.starts_with('.')
                    || rest_trimmed.starts_with("->")
                    || rest_trimmed.starts_with('!')
                    || rest.starts_with('<');
                let starts_upper = bytes[start].is_ascii_uppercase();
                let priority = if has_call_or_path {
                    2
                } else if starts_upper {
                    1
                } else {
                    0
                };

                let key = (from_symbol.clone(), ident.to_string());
                if let Some(&cand_idx) = seen.get(&key) {
                    if priority > candidates[cand_idx].priority {
                        candidates[cand_idx].priority = priority;
                    }
                } else {
                    seen.insert(key, candidates.len());
                    candidates.push(Candidate {
                        from_symbol: from_symbol.clone(),
                        target_name: ident.to_string(),
                        line: line_num,
                        priority,
                    });
                }
            } else {
                i += 1;
            }
        }
    }

    // Group per enclosing symbol and keep top 60 prioritized refs per symbol.
    let mut by_symbol: HashMap<Option<String>, Vec<Candidate>> = HashMap::new();
    for cand in candidates {
        by_symbol
            .entry(cand.from_symbol.clone())
            .or_default()
            .push(cand);
    }

    let mut capped: Vec<Candidate> = Vec::new();
    for (_, mut list) in by_symbol {
        list.sort_by_key(|c| (Reverse(c.priority), c.line));
        list.truncate(60);
        capped.extend(list);
    }

    // Apply file-wide cap of 800 refs keeping highest priority, then sort by line.
    if capped.len() > 800 {
        capped.sort_by_key(|c| (Reverse(c.priority), c.line));
        capped.truncate(800);
    }
    capped.sort_by(|a, b| a.line.cmp(&b.line).then_with(|| a.target_name.cmp(&b.target_name)));

    capped
        .into_iter()
        .map(|c| ParsedRef {
            from_symbol: c.from_symbol,
            target_name: c.target_name,
            line: c.line,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_point_filters_mod_init_and_deep_index() {
        assert!(is_entry_point_path("src/main.rs", Language::Rust));
        assert!(is_entry_point_path("src/lib.rs", Language::Rust));
        assert!(is_entry_point_path("Program.cs", Language::CSharp));
        assert!(is_entry_point_path("pkg/__main__.py", Language::Python));
        assert!(is_entry_point_path("Cargo.toml", Language::Toml));
        assert!(is_entry_point_path("package.json", Language::Json));
        assert!(is_entry_point_path("CMakeLists.txt", Language::CMake));
        assert!(is_entry_point_path("pyproject.toml", Language::Toml));
        assert!(is_entry_point_path("go.mod", Language::Other));
        assert!(is_entry_point_path("Makefile", Language::Shell));
        assert!(is_entry_point_path("src/server.ts", Language::TypeScript));
        assert!(is_entry_point_path("src/cli.py", Language::Python));
        assert!(is_entry_point_path("src/app.tsx", Language::TypeScript));
        assert!(is_entry_point_path("index.ts", Language::TypeScript));
        assert!(is_entry_point_path("src/index.ts", Language::TypeScript));
        assert!(is_entry_point_path("web/index.html", Language::Html));
        assert!(is_entry_point_path("src/init.luau", Language::Luau));

        assert!(!is_entry_point_path("src/parser/mod.rs", Language::Rust));
        assert!(!is_entry_point_path("pkg/__init__.py", Language::Python));
        assert!(!is_entry_point_path("src/components/index.ts", Language::TypeScript));
        assert!(!is_entry_point_path("web/pages/home/index.html", Language::Html));
        assert!(!is_entry_point_path("src/shared/net/init.luau", Language::Luau));
    }
}
