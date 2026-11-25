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
enum PyScopeKind {
    Class,
    Function,
}

struct PyScope {
    name: String,
    qualified_name: String,
    kind: PyScopeKind,
    indent: usize,
    end_idx: usize,
}

const PYTHON_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
    "continue", "def", "del", "elif", "else", "except", "finally", "for", "from",
    "global", "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass",
    "raise", "return", "try", "while", "with", "yield", "self", "cls", "print", "len",
    "range", "str", "int", "float", "bool", "list", "dict", "set", "tuple", "bytes",
    "object", "super", "type", "enumerate", "zip", "map", "filter", "any", "all",
    "min", "max", "sum", "isinstance", "issubclass", "hasattr", "getattr", "setattr",
];

fn re_py_import() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*import\s+(.+)$").expect("valid regex"))
}

fn re_py_from_import() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*from\s+(\.+[A-Za-z_][\w.]*|\.+|[A-Za-z_][\w.]*)\s+import\s+(.+)$")
            .expect("valid regex")
    })
}

fn re_py_class() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*class\s+([A-Za-z_]\w*)\b").expect("valid regex"))
}

fn re_py_def() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*(?:async\s+)?def\s+([A-Za-z_]\w*)\s*\(").expect("valid regex"))
}

fn re_py_const() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^([A-Z][A-Z0-9_]+)\s*(?::[^=]+)?=(?:[^=]|$)").expect("valid regex"))
}

fn re_py_main_guard() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*if\s+__name__\s*==").expect("valid regex"))
}

fn indent_width(line: &str) -> usize {
    let mut w = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => w += 1,
            '\t' => w += 4,
            _ => break,
        }
    }
    w
}

fn is_py_public(name: &str) -> bool {
    !name.starts_with('_') || (name.starts_with("__") && name.ends_with("__"))
}

fn count_brackets(line: &str) -> isize {
    let mut d = 0isize;
    for b in line.bytes() {
        match b {
            b'(' | b'[' | b'{' => d += 1,
            b')' | b']' | b'}' => d -= 1,
            _ => {}
        }
    }
    d
}

fn find_py_header_end(
    masked_lines: &[&str],
    start_idx: usize,
    is_def: bool,
) -> (usize, Option<usize>, bool) {
    let mut paren_d = 0isize;
    let mut seen_paren = !is_def;
    let limit = masked_lines.len().min(start_idx + 12);

    for (offset, &line) in masked_lines[start_idx..limit].iter().enumerate() {
        let idx = start_idx + offset;
        let bytes = line.as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'(' => {
                    paren_d += 1;
                    seen_paren = true;
                }
                b'[' | b'{' => paren_d += 1,
                b')' | b']' | b'}' => paren_d -= 1,
                b':' if paren_d <= 0 && seen_paren => {
                    let rest = line[i + 1..].trim();
                    let is_inline_suite = !rest.is_empty();
                    return (idx, Some(i), is_inline_suite);
                }
                _ => {}
            }
        }
    }
    (start_idx, None, false)
}

fn is_masked_empty_or_quote(masked_line: &str) -> bool {
    let mt = masked_line.trim();
    mt.is_empty()
        || mt.chars().all(|c| c == '"' || c.is_whitespace())
        || mt.chars().all(|c| c == '\'' || c.is_whitespace())
}

fn find_py_block_end(
    orig_lines: &[&str],
    masked_lines: &[&str],
    header_end_idx: usize,
    is_inline_suite: bool,
    def_indent: usize,
) -> usize {
    if is_inline_suite {
        return header_end_idx;
    }
    let usable_len = orig_lines.len().min(masked_lines.len());
    let mut body_paren_d = 0isize;
    let mut last_content_idx = header_end_idx;

    for idx in (header_end_idx + 1)..usable_len {
        let orig = orig_lines[idx];
        let masked = masked_lines[idx];
        let orig_trim = orig.trim();

        if !orig_trim.is_empty() && !orig_trim.starts_with('#') {
            if !is_masked_empty_or_quote(masked) && body_paren_d <= 0 {
                let ind = indent_width(orig);
                if ind <= def_indent {
                    return last_content_idx.max(header_end_idx);
                }
            }
            last_content_idx = idx;
        }
        body_paren_d = (body_paren_d + count_brackets(masked)).max(0);
    }

    last_content_idx.max(header_end_idx)
}

fn extract_triple_quoted_doc(orig_lines: &[&str], start_idx: usize, max_idx: usize) -> Option<String> {
    let mut i = start_idx;
    while i <= max_idx && i < orig_lines.len() {
        let t = orig_lines[i].trim();
        if t.is_empty() || t.starts_with('#') {
            i += 1;
            continue;
        }
        let after_prefix = t
            .strip_prefix("r\"\"\"")
            .or_else(|| t.strip_prefix("u\"\"\""))
            .or_else(|| t.strip_prefix("\"\"\""))
            .map(|rest| (rest, "\"\"\""))
            .or_else(|| {
                t.strip_prefix("r'''")
                    .or_else(|| t.strip_prefix("u'''"))
                    .or_else(|| t.strip_prefix("'''"))
                    .map(|rest| (rest, "'''"))
            });
        let (first_rest, delim) = after_prefix?;

        let mut parts: Vec<String> = Vec::new();
        if let Some(end_pos) = first_rest.find(delim) {
            let body = first_rest[..end_pos].trim();
            if !body.is_empty() {
                parts.push(body.to_string());
            }
        } else {
            let first_body = first_rest.trim();
            if !first_body.is_empty() {
                parts.push(first_body.to_string());
            }
            let scan_limit = orig_lines.len().min(i + 8);
            for line in &orig_lines[(i + 1)..scan_limit] {
                if let Some(end_pos) = line.find(delim) {
                    let chunk = line[..end_pos].trim();
                    if !chunk.is_empty() && parts.len() < 3 {
                        parts.push(chunk.to_string());
                    }
                    break;
                }
                let chunk = line.trim();
                if !chunk.is_empty() && parts.len() < 3 {
                    parts.push(chunk.to_string());
                }
            }
        }

        if parts.is_empty() {
            return None;
        }
        let joined = parts.join(" ");
        let collapsed: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return None;
        }
        return Some(truncate_chars(&collapsed, 220));
    }
    None
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn collect_py_signature(
    orig_lines: &[&str],
    start_idx: usize,
    header_end_idx: usize,
    colon_col: Option<usize>,
) -> String {
    let mut raw = String::new();
    for (offset, &line) in orig_lines[start_idx..=header_end_idx].iter().enumerate() {
        if offset > 0 {
            raw.push(' ');
        }
        let idx = start_idx + offset;
        let slice = if idx == header_end_idx {
            match colon_col {
                Some(col) if line.is_char_boundary(col) => &line[..col],
                _ => line,
            }
        } else {
            line
        };
        raw.push_str(slice.trim());
    }
    clean_signature(&raw, 180)
}

fn parse_import_targets(
    raw_items: &str,
    prefix_dots: &str,
    line_num: u32,
    imports: &mut Vec<ParsedImport>,
) {
    let cleaned = raw_items.replace(['(', ')'], " ");
    for part in cleaned.split(',') {
        let mut item = part.trim();
        if item.is_empty() || item == "*" || item == "\\" {
            continue;
        }
        if let Some(as_pos) = item.find(" as ") {
            item = item[..as_pos].trim();
        }
        let valid = !item.is_empty()
            && item
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
        if valid {
            imports.push(ParsedImport {
                raw_target: format!("{prefix_dots}{item}"),
                line: line_num,
            });
        }
    }
}

pub fn parse_python(rel_path: &str, content: &str) -> ParseOutput {
    let masked = mask_strings_and_comments(content, CommentStyle::Hash);
    let orig_lines: Vec<&str> = content.lines().collect();
    let masked_lines: Vec<&str> = masked.lines().collect();
    let line_count = orig_lines.len() as u32;
    let usable_len = orig_lines.len().min(masked_lines.len());

    let module_doc = extract_triple_quoted_doc(&orig_lines, 0, usable_len.min(15))
        .or_else(|| extract_module_doc(&orig_lines, &["#"]));

    let mut symbols: Vec<ParsedSymbol> = Vec::new();
    let mut imports: Vec<ParsedImport> = Vec::new();
    let mut scopes: Vec<PyScope> = Vec::new();
    let mut paren_depth: isize = 0;
    let mut is_main_module = false;

    let mut in_dot_from_import: Option<(String, u32)> = None;

    for idx in 0..usable_len {
        let orig_line = orig_lines[idx];
        let masked_line = masked_lines[idx];
        let line_num = (idx + 1) as u32;

        if re_py_main_guard().is_match(masked_line) && orig_line.contains("__main__") {
            is_main_module = true;
        }

        // Handle multi-line `from . import (\n foo,\n bar\n)` continuation
        if let Some((ref dots, start_ln)) = in_dot_from_import.clone() {
            parse_import_targets(masked_line, dots, start_ln, &mut imports);
            if masked_line.contains(')') {
                in_dot_from_import = None;
            }
            paren_depth = (paren_depth + count_brackets(masked_line)).max(0);
            continue;
        }

        // Pop scopes that ended or dedented (only when not inside multi-line brackets/strings)
        let is_code_line = !is_masked_empty_or_quote(masked_line);
        let cur_indent = indent_width(orig_line);

        if is_code_line && paren_depth == 0 {
            while let Some(top) = scopes.last() {
                if idx > top.end_idx || cur_indent <= top.indent {
                    scopes.pop();
                } else {
                    break;
                }
            }
        } else {
            while let Some(top) = scopes.last() {
                if idx > top.end_idx {
                    scopes.pop();
                } else {
                    break;
                }
            }
        }

        // 1. Imports
        if paren_depth == 0 && is_code_line {
            if let Some(cap) = re_py_from_import().captures(masked_line) {
                let module_part = cap[1].trim();
                let items_part = cap[2].trim();
                if module_part.chars().all(|c| c == '.') {
                    parse_import_targets(items_part, module_part, line_num, &mut imports);
                    if items_part.contains('(') && !items_part.contains(')') {
                        in_dot_from_import = Some((module_part.to_string(), line_num));
                    }
                } else {
                    imports.push(ParsedImport {
                        raw_target: module_part.to_string(),
                        line: line_num,
                    });
                }
            } else if let Some(cap) = re_py_import().captures(masked_line) {
                parse_import_targets(&cap[1], "", line_num, &mut imports);
            }
        }

        // 2. Symbols (skip lines inside multi-line signatures/expressions)
        if paren_depth == 0 && is_code_line {
            let inside_function = scopes.iter().any(|s| s.kind == PyScopeKind::Function);
            let enclosing_class = scopes.last().filter(|s| s.kind == PyScopeKind::Class);

            if !inside_function {
                if let Some(cap) = re_py_class().captures(masked_line) {
                    let name = cap[1].to_string();
                    let (header_end_idx, colon_col, is_inline) =
                        find_py_header_end(&masked_lines, idx, false);
                    let end_idx = find_py_block_end(
                        &orig_lines,
                        &masked_lines,
                        header_end_idx,
                        is_inline,
                        cur_indent,
                    );
                    let qname = match enclosing_class {
                        Some(c) => format!("{}.{}", c.qualified_name, name),
                        None => name.clone(),
                    };
                    let sig = collect_py_signature(&orig_lines, idx, header_end_idx, colon_col);
                    let doc = if !is_inline {
                        extract_triple_quoted_doc(&orig_lines, header_end_idx + 1, end_idx)
                    } else {
                        None
                    }
                    .or_else(|| extract_doc_comment(&orig_lines, idx, &["#"]));

                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: qname.clone(),
                        kind: SymbolKind::Class,
                        parent: enclosing_class.map(|c| c.name.clone()),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: is_py_public(&name),
                    });
                    if !is_inline {
                        scopes.push(PyScope {
                            name,
                            qualified_name: qname,
                            kind: PyScopeKind::Class,
                            indent: cur_indent,
                            end_idx,
                        });
                    }
                } else if let Some(cap) = re_py_def().captures(masked_line) {
                    let name = cap[1].to_string();
                    let (header_end_idx, colon_col, is_inline) =
                        find_py_header_end(&masked_lines, idx, true);
                    let end_idx = find_py_block_end(
                        &orig_lines,
                        &masked_lines,
                        header_end_idx,
                        is_inline,
                        cur_indent,
                    );
                    let (kind, parent, qname) = match enclosing_class {
                        Some(c) => (
                            SymbolKind::Method,
                            Some(c.name.clone()),
                            format!("{}.{}", c.qualified_name, name),
                        ),
                        None => (SymbolKind::Function, None, name.clone()),
                    };
                    let sig = collect_py_signature(&orig_lines, idx, header_end_idx, colon_col);
                    let doc = if !is_inline {
                        extract_triple_quoted_doc(&orig_lines, header_end_idx + 1, end_idx)
                    } else {
                        None
                    }
                    .or_else(|| extract_doc_comment(&orig_lines, idx, &["#"]));

                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: qname.clone(),
                        kind,
                        parent,
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: is_py_public(&name),
                    });
                    if !is_inline {
                        scopes.push(PyScope {
                            name,
                            qualified_name: qname,
                            kind: PyScopeKind::Function,
                            indent: cur_indent,
                            end_idx,
                        });
                    }
                } else if cur_indent == 0 && scopes.is_empty() {
                    if let Some(cap) = re_py_const().captures(masked_line) {
                        let name = cap[1].to_string();
                        let sig = clean_signature(orig_line, 180);
                        let doc = extract_doc_comment(&orig_lines, idx, &["#"]);
                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: name,
                            kind: SymbolKind::Const,
                            parent: None,
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: line_num,
                            is_public: true,
                        });
                    }
                }
            }
        }

        paren_depth = (paren_depth + count_brackets(masked_line)).max(0);
    }

    let refs: Vec<ParsedRef> = extract_refs(&masked_lines, &symbols, PYTHON_KEYWORDS);
    let is_entry_point = is_entry_point_path(rel_path, Language::Python) || is_main_module;

    ParseOutput {
        language: Language::Python,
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
    fn parses_python_classes_methods_imports_and_docstrings() {
        let src = r#"#!/usr/bin/env python3
"""Module level summary."""

import os, sys as system
from pkg.sub import Alpha, Beta
from . import (
    local_mod,
    helper as h,
)

MAX_ITEMS = 100

class Worker(Base):
    """Worker class doc."""

    def __init__(self, name: str):
        self.name = name

    async def run(
        self,
        data: dict[str, int],
    ) -> dict[str, int]:  # comment with: colon
        """Run the worker."""
        def nested():
            return 1
        return data

    def _private(self):
        pass

def inline_fn(x: int) -> dict[str, int]: return {"x": x}

if __name__ == "__main__":
    Worker("main")
"#;
        let out = parse_python("src/worker.py", src);
        assert!(out.is_entry_point);
        assert_eq!(out.module_doc.as_deref(), Some("Module level summary."));

        let imps: Vec<&str> = out.imports.iter().map(|i| i.raw_target.as_str()).collect();
        assert!(imps.contains(&"os"));
        assert!(imps.contains(&"sys"));
        assert!(imps.contains(&"pkg.sub"));
        assert!(imps.contains(&".local_mod"));
        assert!(imps.contains(&".helper"));

        assert!(out.symbols.iter().any(|s| s.name == "MAX_ITEMS" && s.kind == SymbolKind::Const));
        let cls = out.symbols.iter().find(|s| s.name == "Worker").expect("Worker");
        assert_eq!(cls.kind, SymbolKind::Class);
        assert_eq!(cls.doc.as_deref(), Some("Worker class doc."));

        let run = out.symbols.iter().find(|s| s.qualified_name == "Worker.run").expect("Worker.run");
        assert_eq!(run.kind, SymbolKind::Method);
        assert!(run.is_public);
        assert_eq!(run.doc.as_deref(), Some("Run the worker."));
        assert!(!run.signature.contains("comment with"));

        assert!(out.symbols.iter().any(|s| s.qualified_name == "Worker._private" && !s.is_public));
        assert!(!out.symbols.iter().any(|s| s.name == "nested"));

        let inl = out.symbols.iter().find(|s| s.name == "inline_fn").expect("inline_fn");
        assert_eq!(inl.signature, "def inline_fn(x: int) -> dict[str, int]");
    }
}
