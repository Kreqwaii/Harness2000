use std::sync::OnceLock;

use regex::Regex;

use super::{
    clean_signature, extract_doc_comment, extract_module_doc, extract_refs, find_brace_block_end,
    mask_strings_and_comments, CommentStyle,
};
use crate::model::{Language, ParseOutput, ParsedImport, ParsedSymbol, SymbolKind};

const MAX_GENERIC_SYMBOLS: usize = 40;

pub fn parse_generic(rel_path: &str, content: &str, lang: Language) -> ParseOutput {
    let lines: Vec<&str> = content.lines().collect();
    let line_count = lines.len() as u32;
    let file_name = rel_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(rel_path)
        .to_ascii_lowercase();
    let is_entry_point = super::is_entry_point_path(rel_path, lang);

    let mut out = ParseOutput {
        language: lang,
        line_count,
        module_doc: None,
        symbols: Vec::new(),
        imports: Vec::new(),
        refs: Vec::new(),
        is_entry_point,
    };

    if lines.is_empty() {
        return out;
    }

    if file_name == "cargo.toml" {
        parse_cargo_toml(&lines, &mut out);
        return out;
    }
    if file_name == "package.json" {
        parse_package_json(content, &lines, &mut out);
        return out;
    }
    if file_name == "pyproject.toml" {
        parse_pyproject_toml(&lines, &mut out);
        return out;
    }
    if file_name == "go.mod" {
        parse_go_mod(&lines, &mut out);
        return out;
    }
    if file_name == "makefile" || file_name == "gnumakefile" || file_name.ends_with(".mk") {
        parse_makefile(&lines, &mut out);
        return out;
    }
    if file_name == "dockerfile" || file_name.starts_with("dockerfile.") {
        parse_dockerfile(&lines, &mut out);
        return out;
    }

    match lang {
        Language::CMake => parse_cmake(content, &lines, &mut out),
        Language::Sql => parse_sql(content, &lines, &mut out),
        Language::PowerShell | Language::Shell => parse_shell(content, &lines, lang, &mut out),
        Language::Markdown => parse_markdown(&lines, &mut out),
        Language::Toml => parse_toml_generic(&lines, &mut out),
        Language::Yaml => parse_yaml(&lines, &mut out),
        Language::Json => parse_json_generic(content, &lines, &mut out),
        Language::Html => parse_html(&lines, &mut out),
        Language::Css => parse_css(content, &lines, &mut out),
        _ => parse_other(&lines, &mut out),
    }

    out
}

fn strip_toml_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_dq {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_dq = false;
            }
        } else if in_sq {
            if b == b'\'' {
                in_sq = false;
            }
        } else {
            match b {
                b'"' => in_dq = true,
                b'\'' => in_sq = true,
                b'#' => return line[..i].trim(),
                _ => {}
            }
        }
        i += 1;
    }
    line.trim()
}

fn parse_toml_string_val(raw: &str) -> Option<String> {
    let t = raw.trim();
    if let Some(rest) = t.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_string());
    }
    if let Some(rest) = t.strip_prefix('\'') {
        let end = rest.find('\'')?;
        return Some(rest[..end].to_string());
    }
    None
}

fn find_toml_section_end(lines: &[&str], start_idx: usize) -> u32 {
    for (idx, &line) in lines.iter().enumerate().skip(start_idx + 1) {
        let stripped = strip_toml_inline_comment(line);
        if stripped.starts_with('[') && stripped.ends_with(']') {
            let mut end = idx;
            while end > start_idx + 1 && lines[end - 1].trim().is_empty() {
                end -= 1;
            }
            return end as u32;
        }
    }
    lines.len() as u32
}

fn parse_cargo_toml(lines: &[&str], out: &mut ParseOutput) {
    out.module_doc = extract_module_doc(lines, &["#"]);

    let mut current_section = String::new();
    let mut section_start_idx = 0usize;
    let mut pending_target: Option<(&'static str, usize, u32)> = None;
    let mut pkg_name: Option<String> = None;

    for (idx, &raw_line) in lines.iter().enumerate() {
        let line_num = (idx + 1) as u32;
        let line = strip_toml_inline_comment(raw_line);
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            // Flush `[lib]` if it had no explicit `name = ...`.
            if let Some((kind_tag, start_i, end_l)) = pending_target.take() {
                if kind_tag == "lib" {
                    let lib_name = pkg_name.clone().unwrap_or_else(|| "lib".to_string());
                    out.symbols.push(ParsedSymbol {
                        name: lib_name.clone(),
                        qualified_name: format!("lib::{lib_name}"),
                        kind: SymbolKind::Target,
                        parent: None,
                        signature: format!("[lib] {lib_name}"),
                        doc: None,
                        start_line: (start_i + 1) as u32,
                        end_line: end_l,
                        is_public: true,
                    });
                }
            }

            let inner = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_string();
            current_section = inner;
            section_start_idx = idx;

            if current_section == "bin" || current_section == "lib" {
                let kind_tag = if line.starts_with("[[") && current_section == "bin" {
                    "bin"
                } else if current_section == "lib" {
                    "lib"
                } else {
                    "bin"
                };
                let end_l = find_toml_section_end(lines, idx);
                pending_target = Some((kind_tag, idx, end_l));
            } else if let Some(dep_name) = current_section
                .strip_prefix("dependencies.")
                .or_else(|| current_section.strip_prefix("dev-dependencies."))
                .or_else(|| current_section.strip_prefix("build-dependencies."))
            {
                let clean_dep = dep_name.split('.').next().unwrap_or(dep_name).trim();
                if !clean_dep.is_empty() {
                    out.imports.push(ParsedImport {
                        raw_target: clean_dep.to_string(),
                        line: line_num,
                    });
                }
            }
            continue;
        }

        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        let val = rhs.trim();

        if current_section == "package" && key == "name" {
            if let Some(name) = parse_toml_string_val(val) {
                pkg_name = Some(name.clone());
                let end_l = find_toml_section_end(lines, section_start_idx);
                out.symbols.push(ParsedSymbol {
                    name: name.clone(),
                    qualified_name: format!("package::{name}"),
                    kind: SymbolKind::Target,
                    parent: None,
                    signature: format!("[package] {name}"),
                    doc: extract_doc_comment(lines, section_start_idx, &["#"]),
                    start_line: (section_start_idx + 1) as u32,
                    end_line: end_l,
                    is_public: true,
                });
            }
        } else if (current_section == "bin" || current_section == "lib") && key == "name" {
            if let Some(name) = parse_toml_string_val(val) {
                let (kind_tag, start_i, end_l) = pending_target
                    .take()
                    .unwrap_or((if current_section == "lib" { "lib" } else { "bin" }, section_start_idx, find_toml_section_end(lines, section_start_idx)));
                out.symbols.push(ParsedSymbol {
                    name: name.clone(),
                    qualified_name: format!("{kind_tag}::{name}"),
                    kind: SymbolKind::Target,
                    parent: None,
                    signature: format!("[{kind_tag}] {name}"),
                    doc: None,
                    start_line: (start_i + 1) as u32,
                    end_line: end_l,
                    is_public: true,
                });
            }
        } else if current_section == "dependencies"
            || current_section == "dev-dependencies"
            || current_section == "build-dependencies"
            || current_section == "workspace.dependencies"
            || current_section.ends_with(".dependencies")
        {
            let dep_key = key.split('.').next().unwrap_or(key).trim().trim_matches('"');
            if !dep_key.is_empty() {
                out.imports.push(ParsedImport {
                    raw_target: dep_key.to_string(),
                    line: line_num,
                });
            }
        }
    }

    if let Some((kind_tag, start_i, end_l)) = pending_target.take() {
        if kind_tag == "lib" {
            let lib_name = pkg_name.unwrap_or_else(|| "lib".to_string());
            out.symbols.push(ParsedSymbol {
                name: lib_name.clone(),
                qualified_name: format!("lib::{lib_name}"),
                kind: SymbolKind::Target,
                parent: None,
                signature: format!("[lib] {lib_name}"),
                doc: None,
                start_line: (start_i + 1) as u32,
                end_line: end_l,
                is_public: true,
            });
        }
    }
}

fn find_json_key_line(lines: &[&str], section: Option<&str>, key: &str) -> u32 {
    let needle = format!("\"{key}\"");
    let mut start = 0usize;
    if let Some(sec) = section {
        let sec_needle = format!("\"{sec}\"");
        for (idx, &l) in lines.iter().enumerate() {
            if l.contains(&sec_needle) {
                start = idx;
                break;
            }
        }
    }
    for (idx, &l) in lines.iter().enumerate().skip(start) {
        if let Some(pos) = l.find(&needle) {
            let after = l[pos + needle.len()..].trim_start();
            if after.starts_with(':') {
                return (idx + 1) as u32;
            }
        }
    }
    1
}

fn parse_package_json(content: &str, lines: &[&str], out: &mut ParseOutput) {
    match serde_json::from_str::<serde_json::Value>(content) {
        Ok(serde_json::Value::Object(root)) => {
            if let Some(serde_json::Value::Object(scripts)) = root.get("scripts") {
                for (k, v) in scripts {
                    let line = find_json_key_line(lines, Some("scripts"), k);
                    let cmd = v.as_str().unwrap_or("");
                    let sig = if cmd.is_empty() {
                        k.clone()
                    } else {
                        clean_signature(&format!("{k}: {cmd}"), 120)
                    };
                    out.symbols.push(ParsedSymbol {
                        name: k.clone(),
                        qualified_name: format!("scripts::{k}"),
                        kind: SymbolKind::Target,
                        parent: Some("scripts".to_string()),
                        signature: sig,
                        doc: None,
                        start_line: line,
                        end_line: line,
                        is_public: true,
                    });
                }
            }

            for dep_section in ["dependencies", "devDependencies", "peerDependencies"] {
                if let Some(serde_json::Value::Object(deps)) = root.get(dep_section) {
                    for dep in deps.keys() {
                        let line = find_json_key_line(lines, Some(dep_section), dep);
                        out.imports.push(ParsedImport {
                            raw_target: dep.clone(),
                            line,
                        });
                    }
                }
            }
        }
        _ => {
            // Graceful fallback on invalid JSON.
            parse_json_generic(content, lines, out);
        }
    }
}

fn parse_pyproject_toml(lines: &[&str], out: &mut ParseOutput) {
    out.module_doc = extract_module_doc(lines, &["#"]);

    let mut current_section = String::new();
    let mut section_start_idx = 0usize;
    let mut in_deps_array = false;

    for (idx, &raw_line) in lines.iter().enumerate() {
        let line_num = (idx + 1) as u32;
        let line = strip_toml_inline_comment(raw_line);
        if line.is_empty() {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') && !in_deps_array {
            current_section = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .to_string();
            section_start_idx = idx;
            continue;
        }

        if in_deps_array {
            extract_pep508_deps_from_line(line, line_num, &mut out.imports);
            if line.contains(']') {
                in_deps_array = false;
            }
            continue;
        }

        if let Some((lhs, rhs)) = line.split_once('=') {
            let key = lhs.trim();
            let val = rhs.trim();

            if (current_section == "project" || current_section == "tool.poetry") && key == "name"
            {
                if let Some(name) = parse_toml_string_val(val) {
                    let end_l = find_toml_section_end(lines, section_start_idx);
                    out.symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: format!("project::{name}"),
                        kind: SymbolKind::Target,
                        parent: None,
                        signature: format!("[{current_section}] {name}"),
                        doc: None,
                        start_line: (section_start_idx + 1) as u32,
                        end_line: end_l,
                        is_public: true,
                    });
                }
            } else if current_section == "project.scripts"
                || current_section == "project.gui-scripts"
                || current_section == "tool.poetry.scripts"
            {
                let sig = clean_signature(&format!("{key} = {val}"), 120);
                out.symbols.push(ParsedSymbol {
                    name: key.to_string(),
                    qualified_name: format!("scripts::{key}"),
                    kind: SymbolKind::Target,
                    parent: Some("scripts".to_string()),
                    signature: sig,
                    doc: None,
                    start_line: line_num,
                    end_line: line_num,
                    is_public: true,
                });
            } else if (current_section == "project" && key == "dependencies")
                || current_section == "project.optional-dependencies"
                || current_section == "dependency-groups"
            {
                if val.starts_with('[') {
                    extract_pep508_deps_from_line(val, line_num, &mut out.imports);
                    if !val.contains(']') {
                        in_deps_array = true;
                    }
                }
            } else if current_section == "tool.poetry.dependencies"
                || current_section == "tool.poetry.dev-dependencies"
            {
                let dep_key = key.trim_matches('"').trim_matches('\'');
                if !dep_key.is_empty() && !dep_key.eq_ignore_ascii_case("python") {
                    out.imports.push(ParsedImport {
                        raw_target: dep_key.to_string(),
                        line: line_num,
                    });
                }
            }
        }
    }
}

fn extract_pep508_deps_from_line(line: &str, line_num: u32, imports: &mut Vec<ParsedImport>) {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"["']([A-Za-z0-9_.\-]+)"#).unwrap());
    for caps in re.captures_iter(line) {
        if let Some(m) = caps.get(1) {
            let pkg = m
                .as_str()
                .split(['>', '<', '=', '!', '~', ';', '[', ' '])
                .next()
                .unwrap_or("")
                .trim();
            if !pkg.is_empty() {
                imports.push(ParsedImport {
                    raw_target: pkg.to_string(),
                    line: line_num,
                });
            }
        }
    }
}

fn parse_go_mod(lines: &[&str], out: &mut ParseOutput) {
    let mut in_require_block = false;
    for (idx, &raw) in lines.iter().enumerate() {
        let line_num = (idx + 1) as u32;
        let line = raw.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("module ") {
            let mod_name = rest.trim();
            if !mod_name.is_empty() {
                out.symbols.push(ParsedSymbol {
                    name: mod_name.to_string(),
                    qualified_name: mod_name.to_string(),
                    kind: SymbolKind::Module,
                    parent: None,
                    signature: format!("module {mod_name}"),
                    doc: None,
                    start_line: line_num,
                    end_line: line_num,
                    is_public: true,
                });
            }
        } else if line.starts_with("require (") || line == "require(" {
            in_require_block = true;
        } else if in_require_block {
            if line.starts_with(')') {
                in_require_block = false;
            } else if let Some(pkg) = line.split_whitespace().next() {
                out.imports.push(ParsedImport {
                    raw_target: pkg.to_string(),
                    line: line_num,
                });
            }
        } else if let Some(rest) = line.strip_prefix("require ") {
            if let Some(pkg) = rest.split_whitespace().next() {
                out.imports.push(ParsedImport {
                    raw_target: pkg.to_string(),
                    line: line_num,
                });
            }
        }
    }
}

fn parse_cmake(content: &str, lines: &[&str], out: &mut ParseOutput) {
    static CMD_RE: OnceLock<Regex> = OnceLock::new();
    let cmd_re = CMD_RE.get_or_init(|| Regex::new(r"^\s*([A-Za-z_][A-Za-z0-9_]*)\s*\(").unwrap());

    out.module_doc = extract_module_doc(lines, &["#"]);
    let masked = mask_strings_and_comments(content, CommentStyle::Hash);
    let masked_lines: Vec<&str> = masked.lines().collect();

    let mut i = 0usize;
    while i < lines.len() {
        let m_line = masked_lines.get(i).copied().unwrap_or("");
        let Some(caps) = cmd_re.captures(m_line) else {
            i += 1;
            continue;
        };
        let cmd_lower = caps[1].to_ascii_lowercase();

        // Collect invocation arguments up to the matching closing parenthesis.
        let mut raw_buf = String::new();
        let mut end_idx = i;
        let mut depth = 0usize;
        let mut opened = false;
        'collect: for j in i..lines.len().min(i + 24) {
            end_idx = j;
            let orig_l = lines[j];
            let mask_l = masked_lines.get(j).copied().unwrap_or("");
            raw_buf.push_str(orig_l);
            raw_buf.push(' ');
            for &b in mask_l.as_bytes() {
                if b == b'(' {
                    opened = true;
                    depth += 1;
                } else if b == b')' && opened {
                    depth -= 1;
                    if depth == 0 {
                        break 'collect;
                    }
                }
            }
        }

        let first_arg = extract_cmake_first_arg(&raw_buf);
        let start_line = (i + 1) as u32;

        match cmd_lower.as_str() {
            "project" | "add_executable" | "add_library" => {
                if let Some(name) = first_arg {
                    let kind_prefix = match cmd_lower.as_str() {
                        "project" => "project",
                        "add_executable" => "exe",
                        _ => "lib",
                    };
                    out.symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: format!("{kind_prefix}::{name}"),
                        kind: SymbolKind::Target,
                        parent: None,
                        signature: clean_signature(&raw_buf, 120),
                        doc: extract_doc_comment(lines, i, &["#"]),
                        start_line,
                        end_line: (end_idx + 1) as u32,
                        is_public: true,
                    });
                }
            }
            "function" | "macro" => {
                if let Some(name) = first_arg {
                    let end_marker = if cmd_lower == "function" {
                        "endfunction"
                    } else {
                        "endmacro"
                    };
                    let block_end = find_cmake_block_end(&masked_lines, i, &cmd_lower, end_marker);
                    out.symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: name,
                        kind: if cmd_lower == "function" {
                            SymbolKind::Function
                        } else {
                            SymbolKind::Macro
                        },
                        parent: None,
                        signature: clean_signature(&raw_buf, 120),
                        doc: extract_doc_comment(lines, i, &["#"]),
                        start_line,
                        end_line: (block_end + 1) as u32,
                        is_public: true,
                    });
                }
            }
            "add_subdirectory" | "include" | "find_package" => {
                if let Some(target) = first_arg {
                    out.imports.push(ParsedImport {
                        raw_target: target,
                        line: start_line,
                    });
                }
            }
            _ => {}
        }

        i = end_idx + 1;
    }

    const CMAKE_KW: &[&str] = &[
        "project",
        "add_executable",
        "add_library",
        "add_subdirectory",
        "include",
        "find_package",
        "target_link_libraries",
        "target_include_directories",
        "set",
        "if",
        "else",
        "elseif",
        "endif",
        "foreach",
        "endforeach",
        "while",
        "endwhile",
        "function",
        "endfunction",
        "macro",
        "endmacro",
        "option",
        "message",
        "PUBLIC",
        "PRIVATE",
        "INTERFACE",
        "REQUIRED",
    ];
    out.refs = extract_refs(&masked_lines, &out.symbols, CMAKE_KW);
}

fn extract_cmake_first_arg(invocation: &str) -> Option<String> {
    let open = invocation.find('(')?;
    let inside = invocation[open + 1..].trim_start();
    let close = inside.rfind(')').unwrap_or(inside.len());
    let args = inside[..close].trim();
    if args.is_empty() {
        return None;
    }
    if let Some(rest) = args.strip_prefix('"') {
        let end = rest.find('"').unwrap_or(rest.len());
        let val = rest[..end].trim();
        return (!val.is_empty()).then(|| val.to_string());
    }
    let tok = args.split_whitespace().next()?.trim_matches('"');
    (!tok.is_empty()).then(|| tok.to_string())
}

fn find_cmake_block_end(
    masked_lines: &[&str],
    start_idx: usize,
    open_kw: &str,
    close_kw: &str,
) -> usize {
    let mut depth = 0usize;
    for (idx, &line) in masked_lines.iter().enumerate().skip(start_idx) {
        let t = line.trim();
        let word = t.split('(').next().unwrap_or("").trim().to_ascii_lowercase();
        if word == open_kw {
            depth += 1;
        } else if word == close_kw {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return idx;
            }
        }
    }
    start_idx
}

fn parse_sql(content: &str, lines: &[&str], out: &mut ParseOutput) {
    static CREATE_RE: OnceLock<Regex> = OnceLock::new();
    let create_re = CREATE_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)^\s*CREATE\s+(?:OR\s+REPLACE\s+)?(?:TEMP(?:ORARY)?\s+|UNIQUE\s+|MATERIALIZED\s+)?(TABLE|VIEW|FUNCTION|PROCEDURE|INDEX|TRIGGER|TYPE)\s+(?:IF\s+NOT\s+EXISTS\s+|CONCURRENTLY\s+)?([A-Za-z0-9_`"\[\].]+)"#,
        )
        .unwrap()
    });

    out.module_doc = extract_module_doc(lines, &["--", "/*"]);
    let masked = mask_strings_and_comments(content, CommentStyle::Sql);
    let masked_lines: Vec<&str> = masked.lines().collect();

    for (idx, &m_line) in masked_lines.iter().enumerate() {
        let m_trim = m_line.trim_start();
        if !m_trim
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("create"))
        {
            continue;
        }
        // Check `orig_lines[idx]` (which preserves quoted identifiers like `"my_table"`),
        // falling back to masked if needed, after verifying `masked_lines[idx]` starts with CREATE.
        let Some(caps) = create_re.captures(lines[idx]) else {
            continue;
        };
        let obj_type = caps[1].to_ascii_uppercase();
        let raw_ident = caps[2].trim();
        let clean_qual = raw_ident
            .split('.')
            .map(|part| part.trim_matches(['"', '`', '[', ']']))
            .collect::<Vec<_>>()
            .join(".");
        let short_name = clean_qual
            .rsplit('.')
            .next()
            .unwrap_or(&clean_qual)
            .to_string();

        if short_name.is_empty() {
            continue;
        }

        let kind = match obj_type.as_str() {
            "FUNCTION" | "PROCEDURE" | "TRIGGER" => SymbolKind::Function,
            _ => SymbolKind::Table,
        };

        let end_idx = find_sql_stmt_end(&masked_lines, idx, kind == SymbolKind::Function);
        out.symbols.push(ParsedSymbol {
            name: short_name,
            qualified_name: clean_qual,
            kind,
            parent: None,
            signature: clean_signature(lines[idx], 120),
            doc: extract_doc_comment(lines, idx, &["--", "/*"]),
            start_line: (idx + 1) as u32,
            end_line: (end_idx + 1) as u32,
            is_public: true,
        });
    }

    const SQL_KW: &[&str] = &[
        "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE",
        "CREATE", "TABLE", "VIEW", "INDEX", "FUNCTION", "PROCEDURE", "TRIGGER", "ALTER", "DROP",
        "JOIN", "INNER", "LEFT", "RIGHT", "OUTER", "ON", "AND", "OR", "NOT", "NULL", "PRIMARY",
        "KEY", "FOREIGN", "REFERENCES", "UNIQUE", "DEFAULT", "CHECK", "AS", "BEGIN", "END",
        "RETURN", "RETURNS", "DECLARE", "IF", "ELSE", "THEN", "CASE", "WHEN", "GROUP", "ORDER",
        "BY", "HAVING", "LIMIT", "OFFSET", "UNION", "ALL", "DISTINCT", "EXISTS", "IN", "IS",
        "INTEGER", "INT", "BIGINT", "TEXT", "VARCHAR", "BOOLEAN", "TIMESTAMP", "REPLACE",
        "select", "from", "where", "insert", "into", "values", "update", "set", "delete",
        "create", "table", "view", "index", "function", "procedure", "trigger", "alter", "drop",
        "join", "inner", "left", "right", "outer", "on", "and", "or", "not", "null", "primary",
        "key", "foreign", "references", "unique", "default", "check", "as", "begin", "end",
        "return", "returns", "declare", "if", "else", "then", "case", "when", "group", "order",
        "by", "having", "limit", "offset", "union", "all", "distinct", "exists", "in", "is",
        "integer", "int", "bigint", "text", "varchar", "boolean", "timestamp", "replace",
    ];
    out.refs = extract_refs(&masked_lines, &out.symbols, SQL_KW);
}

fn find_sql_stmt_end(masked_lines: &[&str], start_idx: usize, is_routine: bool) -> usize {
    let mut in_dollar_quote = false;
    for (idx, &line) in masked_lines.iter().enumerate().skip(start_idx) {
        if is_routine && line.contains("$$") {
            let count = line.matches("$$").count();
            if count % 2 == 1 {
                in_dollar_quote = !in_dollar_quote;
            }
        }
        if !in_dollar_quote && line.contains(';') {
            return idx;
        }
        if idx > start_idx
            && line
                .trim_start()
                .get(..6)
                .is_some_and(|p| p.eq_ignore_ascii_case("create"))
        {
            return idx - 1;
        }
    }
    start_idx
}

fn parse_shell(content: &str, lines: &[&str], lang: Language, out: &mut ParseOutput) {
    static SH_FN_KW: OnceLock<Regex> = OnceLock::new();
    static SH_FN_PAREN: OnceLock<Regex> = OnceLock::new();
    static SH_IMPORT: OnceLock<Regex> = OnceLock::new();
    static PS_FN: OnceLock<Regex> = OnceLock::new();
    static PS_CLASS: OnceLock<Regex> = OnceLock::new();
    static PS_IMPORT: OnceLock<Regex> = OnceLock::new();

    let sh_fn_kw = SH_FN_KW
        .get_or_init(|| Regex::new(r"^\s*function\s+([A-Za-z_][A-Za-z0-9_\-:]*)\b").unwrap());
    let sh_fn_paren = SH_FN_PAREN
        .get_or_init(|| Regex::new(r"^\s*([A-Za-z_][A-Za-z0-9_\-:]*)\s*\(\s*\)\s*\{?").unwrap());
    let sh_import = SH_IMPORT
        .get_or_init(|| Regex::new(r#"^\s*(?:source|\.)\s+["']?([^\s"'#;]+)["']?"#).unwrap());

    let ps_fn = PS_FN.get_or_init(|| {
        Regex::new(r"(?i)^\s*(?:function|filter)\s+([A-Za-z_][A-Za-z0-9_\-:.]*)\b").unwrap()
    });
    let ps_class =
        PS_CLASS.get_or_init(|| Regex::new(r"(?i)^\s*class\s+([A-Za-z_][A-Za-z0-9_]*)\b").unwrap());
    let ps_import = PS_IMPORT.get_or_init(|| {
        Regex::new(r#"(?i)^\s*(?:\.\s+|Import-Module\s+|using\s+module\s+)["']?([^\s"'#;]+)["']?"#)
            .unwrap()
    });

    out.module_doc = extract_module_doc(lines, &["#"]);
    let masked = mask_strings_and_comments(content, CommentStyle::Hash);
    let masked_lines: Vec<&str> = masked.lines().collect();

    for (idx, &m_line) in masked_lines.iter().enumerate() {
        let line_num = (idx + 1) as u32;
        if m_line.trim().is_empty() {
            continue;
        }

        if lang == Language::PowerShell {
            if let Some(caps) = ps_class.captures(m_line) {
                let name = caps[1].to_string();
                let end_idx = find_brace_block_end(&masked_lines, idx);
                out.symbols.push(ParsedSymbol {
                    name: name.clone(),
                    qualified_name: name,
                    kind: SymbolKind::Class,
                    parent: None,
                    signature: clean_signature(lines[idx], 120),
                    doc: extract_doc_comment(lines, idx, &["#"]),
                    start_line: line_num,
                    end_line: (end_idx + 1) as u32,
                    is_public: true,
                });
                continue;
            }
            if let Some(caps) = ps_fn.captures(m_line) {
                let name = caps[1].to_string();
                let end_idx = find_brace_block_end(&masked_lines, idx);
                out.symbols.push(ParsedSymbol {
                    name: name.clone(),
                    qualified_name: name,
                    kind: SymbolKind::Function,
                    parent: None,
                    signature: clean_signature(lines[idx], 120),
                    doc: extract_doc_comment(lines, idx, &["#"]),
                    start_line: line_num,
                    end_line: (end_idx + 1) as u32,
                    is_public: true,
                });
                continue;
            }
            if let Some(caps) = ps_import.captures(lines[idx]) {
                let target = caps[1].trim().to_string();
                if !target.is_empty() {
                    out.imports.push(ParsedImport {
                        raw_target: target,
                        line: line_num,
                    });
                }
            }
        } else {
            if let Some(caps) = sh_fn_kw
                .captures(m_line)
                .or_else(|| sh_fn_paren.captures(m_line))
            {
                let name = caps[1].to_string();
                let end_idx = find_brace_block_end(&masked_lines, idx);
                out.symbols.push(ParsedSymbol {
                    name: name.clone(),
                    qualified_name: name,
                    kind: SymbolKind::Function,
                    parent: None,
                    signature: clean_signature(lines[idx], 120),
                    doc: extract_doc_comment(lines, idx, &["#"]),
                    start_line: line_num,
                    end_line: (end_idx + 1) as u32,
                    is_public: true,
                });
                continue;
            }
            if let Some(caps) = sh_import.captures(lines[idx]) {
                let target = caps[1].trim().to_string();
                if !target.is_empty() {
                    out.imports.push(ParsedImport {
                        raw_target: target,
                        line: line_num,
                    });
                }
            }
        }
    }

    const SHELL_KW: &[&str] = &[
        "function", "filter", "class", "if", "then", "else", "elif", "fi", "for", "while", "until",
        "do", "done", "case", "esac", "in", "return", "exit", "local", "export", "readonly",
        "source", "echo", "printf", "param", "begin", "process", "end", "try", "catch", "finally",
        "throw", "foreach", "switch", "break", "continue", "true", "false", "null", "Write-Host",
        "Write-Output",
    ];
    out.refs = extract_refs(&masked_lines, &out.symbols, SHELL_KW);
}

fn parse_makefile(lines: &[&str], out: &mut ParseOutput) {
    static TARGET_RE: OnceLock<Regex> = OnceLock::new();
    let target_re = TARGET_RE.get_or_init(|| {
        Regex::new(r"^([A-Za-z0-9_.\-/][A-Za-z0-9_.\-/]*)\s*:([^=]|$)").unwrap()
    });

    out.module_doc = extract_module_doc(lines, &["#"]);

    for (idx, &raw) in lines.iter().enumerate() {
        let line_num = (idx + 1) as u32;
        if raw.starts_with('\t') || raw.trim().is_empty() || raw.trim_start().starts_with('#') {
            continue;
        }
        let t = raw.trim();
        if let Some(inc) = t.strip_prefix("include ").or_else(|| t.strip_prefix("-include ")) {
            for item in inc.split_whitespace() {
                out.imports.push(ParsedImport {
                    raw_target: item.to_string(),
                    line: line_num,
                });
            }
            continue;
        }
        if let Some(caps) = target_re.captures(raw) {
            let name = caps[1].to_string();
            if matches!(
                name.as_str(),
                ".PHONY" | ".SUFFIXES" | ".DEFAULT" | ".PRECIOUS" | ".SILENT" | ".ONESHELL"
            ) {
                continue;
            }
            let mut end_idx = idx;
            for (j, &next_line) in lines.iter().enumerate().skip(idx + 1) {
                if next_line.starts_with('\t') {
                    end_idx = j;
                } else {
                    break;
                }
            }
            out.symbols.push(ParsedSymbol {
                name: name.clone(),
                qualified_name: name,
                kind: SymbolKind::Target,
                parent: None,
                signature: clean_signature(raw, 120),
                doc: extract_doc_comment(lines, idx, &["#"]),
                start_line: line_num,
                end_line: (end_idx + 1) as u32,
                is_public: true,
            });
            if out.symbols.len() >= MAX_GENERIC_SYMBOLS {
                break;
            }
        }
    }
}

fn parse_dockerfile(lines: &[&str], out: &mut ParseOutput) {
    static FROM_RE: OnceLock<Regex> = OnceLock::new();
    let from_re = FROM_RE
        .get_or_init(|| Regex::new(r"(?i)^\s*FROM\s+([^\s]+)(?:\s+AS\s+([^\s]+))?").unwrap());

    out.module_doc = extract_module_doc(lines, &["#"]);
    let mut stages: Vec<(String, String, usize)> = Vec::new();

    for (idx, &raw) in lines.iter().enumerate() {
        if let Some(caps) = from_re.captures(raw) {
            let stage_name = caps
                .get(2)
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| caps[1].to_string());
            stages.push((stage_name, clean_signature(raw, 120), idx));
        }
    }

    for i in 0..stages.len() {
        let (ref name, ref sig, start_idx) = stages[i];
        let end_line = if i + 1 < stages.len() {
            stages[i + 1].2 as u32
        } else {
            lines.len() as u32
        };
        out.symbols.push(ParsedSymbol {
            name: name.clone(),
            qualified_name: name.clone(),
            kind: SymbolKind::Target,
            parent: None,
            signature: sig.clone(),
            doc: extract_doc_comment(lines, start_idx, &["#"]),
            start_line: (start_idx + 1) as u32,
            end_line: end_line.max((start_idx + 1) as u32),
            is_public: true,
        });
    }
}

fn parse_markdown(lines: &[&str], out: &mut ParseOutput) {
    struct Heading {
        level: usize,
        title: String,
        parent: Option<String>,
        qualified: String,
        start_line: u32,
    }

    let mut headings: Vec<Heading> = Vec::new();
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut current_h1: Option<String> = None;

    for (idx, &raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let ch = trimmed.chars().next().unwrap();
            if !in_fence {
                in_fence = true;
                fence_char = ch;
            } else if ch == fence_char {
                in_fence = false;
            }
            continue;
        }
        if in_fence {
            continue;
        }

        let (level, rest) = if let Some(r) = trimmed.strip_prefix("## ") {
            (2usize, r)
        } else if let Some(r) = trimmed.strip_prefix("# ") {
            (1usize, r)
        } else {
            continue;
        };

        let title = rest.trim().trim_end_matches('#').trim().to_string();
        if title.is_empty() {
            continue;
        }

        let (parent, qualified) = if level == 1 {
            current_h1 = Some(title.clone());
            (None, title.clone())
        } else if let Some(ref h1) = current_h1 {
            (Some(h1.clone()), format!("{h1} > {title}"))
        } else {
            (None, title.clone())
        };

        headings.push(Heading {
            level,
            title,
            parent,
            qualified,
            start_line: (idx + 1) as u32,
        });
    }

    let total_lines = lines.len() as u32;
    for i in 0..headings.len() {
        let mut end_line = total_lines;
        for next in &headings[i + 1..] {
            if next.level <= headings[i].level {
                end_line = next.start_line.saturating_sub(1);
                break;
            }
        }
        let h = &headings[i];
        out.symbols.push(ParsedSymbol {
            name: h.title.clone(),
            qualified_name: h.qualified.clone(),
            kind: SymbolKind::Section,
            parent: h.parent.clone(),
            signature: clean_signature(lines[(h.start_line - 1) as usize], 120),
            doc: None,
            start_line: h.start_line,
            end_line: end_line.max(h.start_line),
            is_public: true,
        });
    }
}

fn parse_toml_generic(lines: &[&str], out: &mut ParseOutput) {
    out.module_doc = extract_module_doc(lines, &["#"]);
    let mut headers: Vec<(String, usize)> = Vec::new();

    for (idx, &raw) in lines.iter().enumerate() {
        let line = strip_toml_inline_comment(raw);
        if line.starts_with('[') && line.ends_with(']') {
            let name = line.trim_start_matches('[').trim_end_matches(']').trim();
            if !name.is_empty() {
                headers.push((name.to_string(), idx));
                if headers.len() >= MAX_GENERIC_SYMBOLS {
                    break;
                }
            }
        }
    }

    if !headers.is_empty() {
        for i in 0..headers.len() {
            let (ref name, start_idx) = headers[i];
            let end_line = if i + 1 < headers.len() {
                headers[i + 1].1 as u32
            } else {
                lines.len() as u32
            };
            out.symbols.push(ParsedSymbol {
                name: name.clone(),
                qualified_name: name.clone(),
                kind: SymbolKind::Section,
                parent: None,
                signature: format!("[{name}]"),
                doc: extract_doc_comment(lines, start_idx, &["#"]),
                start_line: (start_idx + 1) as u32,
                end_line: end_line.max((start_idx + 1) as u32),
                is_public: true,
            });
        }
        return;
    }

    // No [section] headers; emit top-level keys capped at MAX_GENERIC_SYMBOLS.
    for (idx, &raw) in lines.iter().enumerate() {
        let line = strip_toml_inline_comment(raw);
        if let Some((k, _)) = line.split_once('=') {
            let key = k.trim().trim_matches('"').trim_matches('\'');
            if !key.is_empty() {
                let line_num = (idx + 1) as u32;
                out.symbols.push(ParsedSymbol {
                    name: key.to_string(),
                    qualified_name: key.to_string(),
                    kind: SymbolKind::Section,
                    parent: None,
                    signature: clean_signature(line, 120),
                    doc: None,
                    start_line: line_num,
                    end_line: line_num,
                    is_public: true,
                });
                if out.symbols.len() >= MAX_GENERIC_SYMBOLS {
                    break;
                }
            }
        }
    }
}

fn parse_yaml(lines: &[&str], out: &mut ParseOutput) {
    static YAML_TOP_KEY: OnceLock<Regex> = OnceLock::new();
    let top_key_re =
        YAML_TOP_KEY.get_or_init(|| Regex::new(r#"^([A-Za-z0-9_.\-"']+):\s*(?:$|\S)"#).unwrap());

    out.module_doc = extract_module_doc(lines, &["#"]);
    let mut keys: Vec<(String, usize)> = Vec::new();

    for (idx, &raw) in lines.iter().enumerate() {
        if raw.starts_with(' ') || raw.starts_with('\t') {
            continue;
        }
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || trimmed == "---"
            || trimmed == "..."
            || trimmed.starts_with('-')
        {
            continue;
        }
        if let Some(caps) = top_key_re.captures(raw) {
            let key = caps[1].trim_matches(['"', '\'']).to_string();
            if !key.is_empty() {
                keys.push((key, idx));
                if keys.len() >= MAX_GENERIC_SYMBOLS {
                    break;
                }
            }
        }
    }

    for i in 0..keys.len() {
        let (ref name, start_idx) = keys[i];
        let end_line = if i + 1 < keys.len() {
            keys[i + 1].1 as u32
        } else {
            lines.len() as u32
        };
        out.symbols.push(ParsedSymbol {
            name: name.clone(),
            qualified_name: name.clone(),
            kind: SymbolKind::Section,
            parent: None,
            signature: clean_signature(lines[start_idx], 120),
            doc: extract_doc_comment(lines, start_idx, &["#"]),
            start_line: (start_idx + 1) as u32,
            end_line: end_line.max((start_idx + 1) as u32),
            is_public: true,
        });
    }
}

fn parse_json_generic(content: &str, lines: &[&str], out: &mut ParseOutput) {
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(content) {
        for key in map.keys().take(MAX_GENERIC_SYMBOLS) {
            let line = find_json_key_line(lines, None, key);
            out.symbols.push(ParsedSymbol {
                name: key.clone(),
                qualified_name: key.clone(),
                kind: SymbolKind::Section,
                parent: None,
                signature: format!("\"{key}\""),
                doc: None,
                start_line: line,
                end_line: line,
                is_public: true,
            });
        }
        return;
    }

    static JSON_KEY_RE: OnceLock<Regex> = OnceLock::new();
    let re = JSON_KEY_RE.get_or_init(|| Regex::new(r#"^\s{0,2}"([^"]+)"\s*:"#).unwrap());
    for (idx, &raw) in lines.iter().enumerate() {
        if let Some(caps) = re.captures(raw) {
            let key = caps[1].to_string();
            let line_num = (idx + 1) as u32;
            out.symbols.push(ParsedSymbol {
                name: key.clone(),
                qualified_name: key,
                kind: SymbolKind::Section,
                parent: None,
                signature: clean_signature(raw, 120),
                doc: None,
                start_line: line_num,
                end_line: line_num,
                is_public: true,
            });
            if out.symbols.len() >= MAX_GENERIC_SYMBOLS {
                break;
            }
        }
    }
}

fn parse_html(lines: &[&str], out: &mut ParseOutput) {
    static ID_RE: OnceLock<Regex> = OnceLock::new();
    static SRC_RE: OnceLock<Regex> = OnceLock::new();
    static SFC_OPEN_RE: OnceLock<Regex> = OnceLock::new();

    let id_re = ID_RE.get_or_init(|| Regex::new(r#"\bid\s*=\s*["']([^"']+)["']"#).unwrap());
    let src_re =
        SRC_RE.get_or_init(|| Regex::new(r#"(?i)(?:src|href)\s*=\s*["']([^"']+)["']"#).unwrap());
    let sfc_open_re = SFC_OPEN_RE
        .get_or_init(|| Regex::new(r"(?i)^\s*<(template|script|style)\b[^>]*>").unwrap());

    for (idx, &raw) in lines.iter().enumerate() {
        let line_num = (idx + 1) as u32;

        if out.symbols.len() < MAX_GENERIC_SYMBOLS {
            if let Some(caps) = sfc_open_re.captures(raw) {
                let tag = caps[1].to_ascii_lowercase();
                let close_tag = format!("</{tag}>");
                let mut end_idx = idx;
                for (j, &l) in lines.iter().enumerate().skip(idx) {
                    if l.to_ascii_lowercase().contains(&close_tag) {
                        end_idx = j;
                        break;
                    }
                }
                out.symbols.push(ParsedSymbol {
                    name: tag.clone(),
                    qualified_name: format!("<{tag}>"),
                    kind: SymbolKind::Section,
                    parent: None,
                    signature: clean_signature(raw, 120),
                    doc: None,
                    start_line: line_num,
                    end_line: (end_idx + 1) as u32,
                    is_public: true,
                });
            } else if let Some(caps) = id_re.captures(raw) {
                let id_val = caps[1].trim().to_string();
                if !id_val.is_empty() {
                    out.symbols.push(ParsedSymbol {
                        name: id_val.clone(),
                        qualified_name: format!("#{id_val}"),
                        kind: SymbolKind::Section,
                        parent: None,
                        signature: clean_signature(raw, 120),
                        doc: None,
                        start_line: line_num,
                        end_line: line_num,
                        is_public: true,
                    });
                }
            }
        }

        if let Some(caps) = src_re.captures(raw) {
            let target = caps[1].trim();
            if !target.is_empty() && !target.starts_with('#') && !target.starts_with("http") {
                out.imports.push(ParsedImport {
                    raw_target: target.to_string(),
                    line: line_num,
                });
            }
        }
    }
}

fn parse_css(content: &str, lines: &[&str], out: &mut ParseOutput) {
    static IMPORT_RE: OnceLock<Regex> = OnceLock::new();
    let import_re = IMPORT_RE.get_or_init(|| {
        Regex::new(r#"(?i)@(?:import|use|forward)\s+(?:url\(\s*)?["']([^"']+)["']"#).unwrap()
    });

    out.module_doc = extract_module_doc(lines, &["/*", "/**"]);
    let masked = mask_strings_and_comments(content, CommentStyle::CStyle);
    let masked_lines: Vec<&str> = masked.lines().collect();

    let mut depth = 0usize;
    for (idx, &m_line) in masked_lines.iter().enumerate() {
        let line_num = (idx + 1) as u32;
        if let Some(caps) = import_re.captures(lines[idx]) {
            out.imports.push(ParsedImport {
                raw_target: caps[1].to_string(),
                line: line_num,
            });
        }

        if depth == 0 && out.symbols.len() < MAX_GENERIC_SYMBOLS {
            let trimmed = m_line.trim();
            if !trimmed.is_empty() && trimmed.contains('{') && !trimmed.starts_with('{') {
                let sel_part = trimmed.split('{').next().unwrap_or("").trim();
                let raw_sel = m_line
                    .find('{')
                    .and_then(|pos| lines[idx].get(..pos))
                    .unwrap_or(sel_part)
                    .trim();
                let orig_sel = if raw_sel.contains("/*") {
                    sel_part
                } else {
                    raw_sel
                };
                let name = clean_signature(orig_sel, 80);
                if !name.is_empty() {
                    let end_idx = find_brace_block_end(&masked_lines, idx);
                    out.symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: name,
                        kind: SymbolKind::Section,
                        parent: None,
                        signature: clean_signature(lines[idx], 120),
                        doc: extract_doc_comment(lines, idx, &["/*", "/**", "//"]),
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: true,
                    });
                }
            }
        }

        for &b in m_line.as_bytes() {
            match b {
                b'{' => depth += 1,
                b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
}

fn parse_other(lines: &[&str], out: &mut ParseOutput) {
    for (idx, &raw) in lines.iter().enumerate() {
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with(';') || t.starts_with("//") {
            continue;
        }
        let line_num = (idx + 1) as u32;
        if t.starts_with('[') && t.ends_with(']') && t.len() > 2 {
            let name = t.trim_start_matches('[').trim_end_matches(']').trim();
            if !name.is_empty() {
                out.symbols.push(ParsedSymbol {
                    name: name.to_string(),
                    qualified_name: name.to_string(),
                    kind: SymbolKind::Section,
                    parent: None,
                    signature: t.to_string(),
                    doc: None,
                    start_line: line_num,
                    end_line: line_num,
                    is_public: true,
                });
            }
        }
        if out.symbols.len() >= MAX_GENERIC_SYMBOLS {
            break;
        }
    }
}
