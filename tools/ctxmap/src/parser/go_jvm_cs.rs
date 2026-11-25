use std::borrow::Cow;
use std::sync::OnceLock;

use regex::Regex;

use crate::model::{
    Language, ParseOutput, ParsedImport, ParsedRef, ParsedSymbol, SymbolKind,
};

use super::{
    clean_signature, extract_doc_comment, extract_module_doc, extract_refs,
    find_brace_block_end, is_entry_point_path, mask_strings_and_comments, CommentStyle,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Namespace,
    TypeContainer(SymbolKind),
}

struct Scope {
    name: String,
    qualified_name: String,
    kind: ScopeKind,
    target_depth: usize,
    end_idx: usize,
}

const GO_KEYWORDS: &[&str] = &[
    "break", "case", "chan", "const", "continue", "default", "defer", "else",
    "fallthrough", "for", "func", "go", "goto", "if", "import", "interface", "map",
    "package", "range", "return", "select", "struct", "switch", "type", "var",
    "true", "false", "iota", "nil", "append", "cap", "close", "complex", "copy",
    "delete", "imag", "len", "make", "new", "panic", "print", "println", "real",
    "recover", "bool", "byte", "complex64", "complex128", "error", "float32",
    "float64", "int", "int8", "int16", "int32", "int64", "rune", "string", "uint",
    "uint8", "uint16", "uint32", "uint64", "uintptr", "any", "comparable",
];

const JVM_CS_KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "base", "bool", "boolean", "break", "byte",
    "case", "catch", "char", "checked", "class", "const", "continue", "decimal",
    "default", "delegate", "do", "double", "dynamic", "else", "enum", "event",
    "explicit", "extends", "extern", "extension", "false", "fileprivate", "final",
    "finally", "fixed", "float", "for", "foreach", "func", "function", "fun",
    "get", "global", "goto", "guard", "if", "implements", "implicit", "import",
    "in", "init", "inline", "int", "interface", "internal", "is", "late", "let",
    "lock", "long", "mixin", "mutating", "namespace", "native", "new", "nil",
    "null", "object", "open", "operator", "out", "override", "package", "params",
    "partial", "private", "protected", "protocol", "public", "readonly", "record",
    "ref", "required", "return", "sbyte", "sealed", "self", "Self", "set", "short",
    "sizeof", "stackalloc", "static", "string", "String", "struct", "super",
    "suspend", "switch", "synchronized", "this", "throw", "throws", "trait",
    "transient", "true", "try", "typealias", "typeof", "uint", "ulong",
    "unchecked", "unsafe", "use", "ushort", "using", "val", "var", "virtual",
    "void", "volatile", "when", "where", "while", "with", "yield", "echo",
    "require", "require_once", "include", "include_once", "print", "Future",
    "Task", "List", "Map", "Set", "Array",
];

fn is_stmt_control_flow(name: &str) -> bool {
    matches!(
        name,
        "if" | "else"
            | "for"
            | "foreach"
            | "while"
            | "do"
            | "switch"
            | "case"
            | "default"
            | "catch"
            | "finally"
            | "try"
            | "using"
            | "lock"
            | "fixed"
            | "checked"
            | "unchecked"
            | "return"
            | "throw"
            | "new"
            | "sizeof"
            | "typeof"
            | "nameof"
            | "stackalloc"
            | "await"
            | "yield"
            | "super"
            | "this"
            | "base"
            | "assert"
            | "guard"
            | "when"
            | "where"
            | "class"
            | "struct"
            | "interface"
            | "record"
            | "enum"
            | "trait"
            | "protocol"
            | "extension"
            | "mixin"
            | "namespace"
            | "import"
            | "package"
            | "delegate"
            | "event"
            | "synchronized"
    )
}

fn count_braces_parens(line: &str) -> (isize, isize) {
    let mut bd = 0isize;
    let mut pd = 0isize;
    for b in line.bytes() {
        match b {
            b'{' => bd += 1,
            b'}' => bd -= 1,
            b'(' => pd += 1,
            b')' => pd -= 1,
            _ => {}
        }
    }
    (bd, pd)
}

// ---------- Go regexes ----------

fn re_go_pkg() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*package\s+([A-Za-z_]\w*)").expect("valid regex"))
}

fn re_go_import_block_start() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*import\s*\(").expect("valid regex"))
}

fn re_go_import_single_masked() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*import\b").expect("valid regex"))
}

fn re_go_import_path_orig() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"^\s*(?:import\s+)?(?:[A-Za-z_.][\w]*\s+)?["`]([^"`]+)["`]"#)
            .expect("valid regex")
    })
}

fn re_go_type_block_start() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*type\s*\(").expect("valid regex"))
}

fn re_go_type_decl() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*type\s+([A-Za-z_]\w*)(?:\s*\[[^\]]*\])?\s*(?:=\s*)?(struct\b|interface\b)?")
            .expect("valid regex")
    })
}

fn re_go_type_block_item() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*([A-Za-z_]\w*)(?:\s*\[[^\]]*\])?\s*(?:=\s*)?(struct\b|interface\b)?")
            .expect("valid regex")
    })
}

fn re_go_method() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*func\s*\(\s*(?:[A-Za-z_]\w*\s+)?\*?\s*([A-Za-z_]\w*)(?:\[[^\]]*\])?\s*\)\s*([A-Za-z_]\w*)\s*(?:\[[^\]]*\])?\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_go_func() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*func\s+([A-Za-z_]\w*)\s*(?:\[[^\]]*\])?\s*\(").expect("valid regex")
    })
}

fn re_go_const_block_start() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*const\s*\(").expect("valid regex"))
}

fn re_go_const_single() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*const\s+([A-Za-z_]\w*)\b").expect("valid regex"))
}

fn re_go_const_item() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*([A-Za-z_]\w*)\b").expect("valid regex"))
}

fn is_go_exported(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

fn collect_header_sig(
    orig_lines: &[&str],
    masked_lines: &[&str],
    start_idx: usize,
) -> String {
    let mut raw = String::new();
    let mut paren_d = 0isize;
    let limit = orig_lines.len().min(masked_lines.len()).min(start_idx + 6);
    for idx in start_idx..limit {
        if !raw.is_empty() {
            raw.push(' ');
        }
        let orig = orig_lines[idx];
        let masked = masked_lines[idx];
        let mut cut_pos: Option<usize> = None;
        for (i, &b) in masked.as_bytes().iter().enumerate() {
            match b {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'{' | b';' if paren_d <= 0 => {
                    cut_pos = Some(i);
                    break;
                }
                _ => {}
            }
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
        if paren_d <= 0 && idx == start_idx && !masked.contains('(') && !masked.contains('{') {
            break;
        }
        if paren_d <= 0
            && masked_lines
                .get(idx + 1)
                .is_some_and(|l| l.trim_start().starts_with('{'))
        {
            break;
        }
    }
    clean_signature(&raw, 180)
}

fn parse_go(rel_path: &str, content: &str) -> ParseOutput {
    let masked = mask_strings_and_comments(content, CommentStyle::CStyle);
    let orig_lines: Vec<&str> = content.lines().collect();
    let masked_lines: Vec<&str> = masked.lines().collect();
    let line_count = orig_lines.len() as u32;
    let usable_len = orig_lines.len().min(masked_lines.len());

    let module_doc = extract_module_doc(&orig_lines, &["//", "/*", "*"]);

    let mut symbols: Vec<ParsedSymbol> = Vec::new();
    let mut imports: Vec<ParsedImport> = Vec::new();

    let mut brace_depth: usize = 0;
    let mut in_import_block = false;
    let mut in_type_block = false;
    let mut in_const_block = false;
    let mut is_main_pkg = false;
    let mut has_main_fn = false;

    for idx in 0..usable_len {
        let orig_line = orig_lines[idx];
        let masked_line = masked_lines[idx];
        let line_num = (idx + 1) as u32;
        let trimmed_masked = masked_line.trim();

        if !trimmed_masked.is_empty() {
            // Imports
            if in_import_block {
                if let Some(cap) = re_go_import_path_orig().captures(orig_line) {
                    imports.push(ParsedImport {
                        raw_target: cap[1].to_string(),
                        line: line_num,
                    });
                }
                if trimmed_masked.contains(')') {
                    in_import_block = false;
                }
                let (bd, _) = count_braces_parens(masked_line);
                if bd >= 0 {
                    brace_depth += bd as usize;
                } else {
                    brace_depth = brace_depth.saturating_sub((-bd) as usize);
                }
                continue;
            } else if re_go_import_block_start().is_match(masked_line) {
                if trimmed_masked.contains(')') {
                    if let Some(cap) = re_go_import_path_orig().captures(orig_line) {
                        imports.push(ParsedImport {
                            raw_target: cap[1].to_string(),
                            line: line_num,
                        });
                    }
                } else {
                    in_import_block = true;
                }
                continue;
            } else if re_go_import_single_masked().is_match(masked_line) {
                if let Some(cap) = re_go_import_path_orig().captures(orig_line) {
                    imports.push(ParsedImport {
                        raw_target: cap[1].to_string(),
                        line: line_num,
                    });
                }
                continue;
            }

            // Grouped `type (...)` block at depth 0
            if in_type_block {
                if brace_depth == 0 && trimmed_masked.starts_with(')') {
                    in_type_block = false;
                } else if brace_depth == 0 {
                    if let Some(cap) = re_go_type_block_item().captures(masked_line) {
                        let name = cap[1].to_string();
                        let kind = match cap.get(2).map(|m| m.as_str()) {
                            Some("struct") => SymbolKind::Struct,
                            Some("interface") => SymbolKind::Interface,
                            _ => SymbolKind::TypeAlias,
                        };
                        let end_idx = if masked_line.contains('{') {
                            find_brace_block_end(&masked_lines, idx)
                        } else {
                            idx
                        };
                        let sig = clean_signature(orig_line, 180);
                        let doc = extract_doc_comment(&orig_lines, idx, &["//", "/*", "*"]);
                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: name.clone(),
                            kind,
                            parent: None,
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: (end_idx + 1) as u32,
                            is_public: is_go_exported(&name),
                        });
                    }
                }
                let (bd, _) = count_braces_parens(masked_line);
                if bd >= 0 {
                    brace_depth += bd as usize;
                } else {
                    brace_depth = brace_depth.saturating_sub((-bd) as usize);
                }
                continue;
            }

            // Grouped `const (...)` block at depth 0
            if in_const_block {
                if brace_depth == 0 && trimmed_masked.starts_with(')') {
                    in_const_block = false;
                } else if brace_depth == 0 {
                    if let Some(cap) = re_go_const_item().captures(masked_line) {
                        let name = cap[1].to_string();
                        if name != "_" {
                            let sig = clean_signature(orig_line, 180);
                            let doc = extract_doc_comment(&orig_lines, idx, &["//", "/*", "*"]);
                            symbols.push(ParsedSymbol {
                                name: name.clone(),
                                qualified_name: name.clone(),
                                kind: SymbolKind::Const,
                                parent: None,
                                signature: sig,
                                doc,
                                start_line: line_num,
                                end_line: line_num,
                                is_public: is_go_exported(&name),
                            });
                        }
                    }
                }
                let (bd, _) = count_braces_parens(masked_line);
                if bd >= 0 {
                    brace_depth += bd as usize;
                } else {
                    brace_depth = brace_depth.saturating_sub((-bd) as usize);
                }
                continue;
            }

            // Top-level Go declarations at brace_depth == 0
            if brace_depth == 0 {
                if let Some(cap) = re_go_pkg().captures(masked_line) {
                    let pkg = cap[1].to_string();
                    if pkg == "main" {
                        is_main_pkg = true;
                    }
                    symbols.push(ParsedSymbol {
                        name: pkg.clone(),
                        qualified_name: pkg,
                        kind: SymbolKind::Module,
                        parent: None,
                        signature: clean_signature(orig_line, 180),
                        doc: module_doc.clone(),
                        start_line: line_num,
                        end_line: line_num,
                        is_public: true,
                    });
                } else if re_go_type_block_start().is_match(masked_line) {
                    if !trimmed_masked.contains(')') {
                        in_type_block = true;
                    }
                } else if let Some(cap) = re_go_type_decl().captures(masked_line) {
                    let name = cap[1].to_string();
                    let kind = match cap.get(2).map(|m| m.as_str()) {
                        Some("struct") => SymbolKind::Struct,
                        Some("interface") => SymbolKind::Interface,
                        _ => SymbolKind::TypeAlias,
                    };
                    let end_idx = if masked_line.contains('{') {
                        find_brace_block_end(&masked_lines, idx)
                    } else {
                        idx
                    };
                    let sig = clean_signature(orig_line, 180);
                    let doc = extract_doc_comment(&orig_lines, idx, &["//", "/*", "*"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: name.clone(),
                        kind,
                        parent: None,
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: is_go_exported(&name),
                    });
                } else if let Some(cap) = re_go_method().captures(masked_line) {
                    let recv = cap[1].to_string();
                    let name = cap[2].to_string();
                    let end_idx = find_brace_block_end(&masked_lines, idx);
                    let sig = collect_header_sig(&orig_lines, &masked_lines, idx);
                    let doc = extract_doc_comment(&orig_lines, idx, &["//", "/*", "*"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: format!("{recv}.{name}"),
                        kind: SymbolKind::Method,
                        parent: Some(recv),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: is_go_exported(&name),
                    });
                } else if let Some(cap) = re_go_func().captures(masked_line) {
                    let name = cap[1].to_string();
                    if name == "main" {
                        has_main_fn = true;
                    }
                    let end_idx = find_brace_block_end(&masked_lines, idx);
                    let sig = collect_header_sig(&orig_lines, &masked_lines, idx);
                    let doc = extract_doc_comment(&orig_lines, idx, &["//", "/*", "*"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: name.clone(),
                        kind: SymbolKind::Function,
                        parent: None,
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: is_go_exported(&name),
                    });
                } else if re_go_const_block_start().is_match(masked_line) {
                    if !trimmed_masked.contains(')') {
                        in_const_block = true;
                    }
                } else if let Some(cap) = re_go_const_single().captures(masked_line) {
                    let name = cap[1].to_string();
                    if name != "_" {
                        let sig = clean_signature(orig_line, 180);
                        let doc = extract_doc_comment(&orig_lines, idx, &["//", "/*", "*"]);
                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: name.clone(),
                            kind: SymbolKind::Const,
                            parent: None,
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: line_num,
                            is_public: is_go_exported(&name),
                        });
                    }
                }
            }
        }

        let (bd, _) = count_braces_parens(masked_line);
        if bd >= 0 {
            brace_depth += bd as usize;
        } else {
            brace_depth = brace_depth.saturating_sub((-bd) as usize);
        }
    }

    let refs: Vec<ParsedRef> = extract_refs(&masked_lines, &symbols, GO_KEYWORDS);
    let is_entry_point =
        is_entry_point_path(rel_path, Language::Go) || (is_main_pkg && has_main_fn);

    ParseOutput {
        language: Language::Go,
        line_count,
        module_doc,
        symbols,
        imports,
        refs,
        is_entry_point,
    }
}

// ---------- JVM / C# / Swift / PHP / Dart regexes ----------

fn re_cs_using() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(?:global\s+)?using\s+(?:static\s+)?(?:[A-Za-z_]\w*\s*=\s*)?([A-Za-z_][\w.]*)\s*;",
        )
        .expect("valid regex")
    })
}

fn re_jvm_import() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*import\s+(?:static\s+)?([A-Za-z_][\w.*]*)\s*;?").expect("valid regex")
    })
}

fn re_swift_import() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(?:@testable\s+)?import\s+(?:(?:typealias|struct|class|enum|protocol|let|var|func)\s+)?([A-Za-z_][\w.]*)",
        )
        .expect("valid regex")
    })
}

fn re_php_use() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*use\s+(?:function\s+|const\s+)?([A-Za-z_\\][\w\\]*)(?:\s+as\s+[A-Za-z_]\w*)?\s*;",
        )
        .expect("valid regex")
    })
}

fn re_php_require_masked() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*(?:require|require_once|include|include_once)\b").expect("valid regex")
    })
}

fn re_php_require_orig() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?:require|require_once|include|include_once)\s*(?:\(\s*)?['"]([^'"]+)['"]"#)
            .expect("valid regex")
    })
}

fn re_dart_import_masked() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*(?:import|export|part)\b").expect("valid regex"))
}

fn re_dart_import_orig() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"^\s*(?:import|export|part)\s+['"]([^'"]+)['"]"#).expect("valid regex")
    })
}

fn re_namespace() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*namespace\s+([A-Za-z_\\][\w.\\]*)\s*(?:\{|;)?").expect("valid regex")
    })
}

fn re_package() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*package\s+([A-Za-z_][\w.]*)\s*;?").expect("valid regex"))
}

fn re_type_decl() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(?:(?:public|private|protected|internal|fileprivate|open|final|abstract|sealed|static|partial|data|value|inner|annotation|nonisolated|indirect|fun|readonly|ref|unsafe|new|file|base|distributed|expect|actual)\s+)*@?(class|struct|interface|record(?:\s+struct|\s+class)?|enum(?:\s+class)?|trait|protocol|extension|mixin(?:\s+class)?|actor)\s+([A-Za-z_]\w*)",
        )
        .expect("valid regex")
    })
}

fn re_dart_ext_on() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*extension\s+(?:([A-Za-z_]\w*)\s+)?on\s+([A-Za-z_]\w*)")
            .expect("valid regex")
    })
}

fn re_kt_object() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(?:(?:public|private|protected|internal|companion)\s+)*object(?:\s+([A-Za-z_]\w*))?\s*(?::|\{|$)",
        )
        .expect("valid regex")
    })
}

fn re_kt_fun() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*((?:(?:public|private|protected|internal|override|suspend|inline|noinline|crossinline|infix|operator|tailrec|open|abstract|final|external|actual|expect)\s+)*)fun\s+(?:<[^>]*>\s+)?(?:([A-Za-z_]\w*)\.)?([A-Za-z_]\w*)\s*(?:<[^>]*>)?\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_kt_constructor() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*((?:(?:public|private|protected|internal)\s+)*)constructor\s*\(")
            .expect("valid regex")
    })
}

fn re_swift_func() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*((?:(?:public|private|fileprivate|internal|open|static|class|mutating|nonmutating|override|final|required|convenience|dynamic|async|@objc|@discardableResult|@MainActor)\s+)*)func\s+([A-Za-z_]\w*)\s*(?:<[^>]*>)?\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_swift_init() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*((?:(?:public|private|fileprivate|internal|open|required|convenience|override|dynamic)\s+)*)(init)[?!]?\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_php_func() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*((?:(?:public|protected|private|static|final|abstract)\s+)*)function\s+&?\s*([A-Za-z_]\w*)\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_swift_typealias() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*(?:(?:public|private|fileprivate|internal|open)\s+)*typealias\s+([A-Za-z_]\w*)\b",
        )
        .expect("valid regex")
    })
}

fn strip_php_hash_comments(line: &str) -> Cow<'_, str> {
    let bytes = line.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'#' && bytes.get(i + 1) != Some(&b'[') {
            let mut owned = line[..i].to_string();
            for _ in 0..(bytes.len() - i) {
                owned.push(' ');
            }
            return Cow::Owned(owned);
        }
    }
    Cow::Borrowed(line)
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

/// Find whether a type declaration opens a brace block or is bodyless (e.g. Kotlin `data class Foo(x: Int)`).
fn find_type_decl_span(masked_lines: &[&str], start_idx: usize) -> (bool, usize) {
    let mut paren_d = 0isize;
    let mut last_header_idx = start_idx;
    let limit = masked_lines.len().min(start_idx + 8);

    for (offset, &line) in masked_lines[start_idx..limit].iter().enumerate() {
        let idx = start_idx + offset;
        let t = line.trim();
        if offset > 0 && paren_d == 0 && !t.is_empty() {
            if t.starts_with('{') {
                if let Some(col) = line.find('{') {
                    return (true, find_brace_end_from_col(masked_lines, idx, col));
                }
                return (true, find_brace_block_end(masked_lines, idx));
            }
            let continues_header = t.starts_with(':')
                || t.starts_with("extends")
                || t.starts_with("implements")
                || t.starts_with("where")
                || t.starts_with("with")
                || t.starts_with("on")
                || t.starts_with(',');
            if !continues_header {
                return (false, last_header_idx);
            }
        }
        for (col, &b) in line.as_bytes().iter().enumerate() {
            match b {
                b'(' => paren_d += 1,
                b')' => paren_d -= 1,
                b'{' if paren_d <= 0 => {
                    return (true, find_brace_end_from_col(masked_lines, idx, col));
                }
                b';' if paren_d <= 0 => return (false, idx),
                _ => {}
            }
        }
        if !t.is_empty() {
            last_header_idx = idx;
        }
    }
    (false, last_header_idx)
}

fn find_method_end(masked_lines: &[&str], start_idx: usize) -> usize {
    let mut paren_d = 0isize;
    let mut arrow_brace_d = 0isize;
    let mut seen_paren = false;
    let mut seen_arrow = false;
    let limit = masked_lines.len().min(start_idx + 12);

    for (offset, &line) in masked_lines[start_idx..limit].iter().enumerate() {
        let idx = start_idx + offset;
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => {
                    paren_d += 1;
                    seen_paren = true;
                }
                b')' => paren_d -= 1,
                b'=' if seen_paren && paren_d <= 0 && i + 1 < bytes.len() && bytes[i + 1] == b'>' => {
                    seen_arrow = true;
                    i += 2;
                    continue;
                }
                b'{' if seen_arrow => arrow_brace_d += 1,
                b'}' if seen_arrow => arrow_brace_d -= 1,
                b'{' if seen_paren && paren_d <= 0 && !seen_arrow => {
                    return find_brace_end_from_col(masked_lines, idx, i);
                }
                b';' if seen_paren && paren_d <= 0 && arrow_brace_d <= 0 => return idx,
                _ => {}
            }
            i += 1;
        }
        if seen_arrow && paren_d <= 0 && arrow_brace_d <= 0 {
            let trimmed = line.trim();
            if trimmed.ends_with(';') {
                return idx;
            }
        }
        if seen_paren && paren_d <= 0 && !seen_arrow {
            // Look ahead one line for Allman `{` or continuation clauses (`throws`, `where`, etc.)
            let next_trim = masked_lines.get(idx + 1).map(|l| l.trim_start()).unwrap_or("");
            if next_trim.starts_with('{') {
                return find_brace_block_end(masked_lines, idx + 1);
            }
            let next_continues = next_trim.starts_with("throws")
                || next_trim.starts_with("where")
                || next_trim.starts_with("async")
                || next_trim.starts_with("->")
                || next_trim.starts_with(':');
            let t = line.trim();
            if offset > 0
                && !next_continues
                && !t.ends_with(',')
                && !t.ends_with("throws")
                && !t.starts_with("where")
            {
                return idx;
            }
        }
    }
    start_idx
}

/// Parses C#, Java, or Dart method signatures without needing a `fn`/`func` keyword.
/// Returns `(prefix, method_name, has_return_type, has_body_or_arrow)`.
fn match_c_like_method(
    masked_lines: &[&str],
    idx: usize,
    lang: Language,
    enclosing_type: Option<&str>,
    in_enum: bool,
) -> Option<(String, String, bool)> {
    let line = masked_lines[idx];
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('@') || trimmed.starts_with('[') || trimmed.starts_with(':') {
        return None;
    }

    let paren_pos = line.find('(')?;
    let before_paren = &line[..paren_pos];
    // Field initializers, assignments, or inline blocks before `(` are not method headers.
    if before_paren.contains('=')
        || before_paren.contains('{')
        || before_paren.contains('}')
        || before_paren.contains(';')
    {
        return None;
    }

    let mut head = before_paren.trim_end();
    // Strip trailing generic parameters `<T, U>` on the method name if present.
    if head.ends_with('>') {
        let bytes = head.as_bytes();
        let mut depth = 0isize;
        let mut cut = None;
        for i in (0..bytes.len()).rev() {
            match bytes[i] {
                b'>' => depth += 1,
                b'<' => {
                    depth -= 1;
                    if depth == 0 {
                        cut = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let c = cut?;
        head = head[..c].trim_end();
    }

    if head.is_empty() {
        return None;
    }

    // Extract candidate method name (must be preceded by whitespace, start of string, or `~` for C# dtor)
    let bytes = head.as_bytes();
    let mut name_start = bytes.len();
    while name_start > 0 && (bytes[name_start - 1].is_ascii_alphanumeric() || bytes[name_start - 1] == b'_') {
        name_start -= 1;
    }
    if name_start == bytes.len() {
        return None;
    }
    let name = &head[name_start..];
    if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
        return None;
    }

    let prefix_raw = &head[..name_start];
    // Handle Dart named constructor `ClassName.named(...)`
    let (prefix, full_name) = if lang == Language::Dart && prefix_raw.ends_with('.') {
        let dot_stripped = &prefix_raw[..prefix_raw.len() - 1];
        let mut cls_start = dot_stripped.len();
        let db = dot_stripped.as_bytes();
        while cls_start > 0 && (db[cls_start - 1].is_ascii_alphanumeric() || db[cls_start - 1] == b'_') {
            cls_start -= 1;
        }
        let cls = &dot_stripped[cls_start..];
        if enclosing_type == Some(cls)
            && (cls_start == 0 || db[cls_start - 1].is_ascii_whitespace())
        {
            (&dot_stripped[..cls_start], format!("{cls}.{name}"))
        } else {
            return None;
        }
    } else if !prefix_raw.is_empty()
        && !prefix_raw.ends_with(|c: char| c.is_ascii_whitespace() || c == '~')
    {
        return None;
    } else {
        (prefix_raw, name.to_string())
    };

    if is_stmt_control_flow(name) {
        return None;
    }

    let prefix_trimmed = prefix.trim();
    // Reject Dart/C# `var x = ...` or `return foo(...)`
    if prefix_trimmed == "var" || prefix_trimmed == "final" || prefix_trimmed == "return" || prefix_trimmed == "throw" {
        return None;
    }

    // Inside Enum, skip Java enum constants `RED(1, 2),` (no modifiers/return type, not ctor)
    if in_enum && prefix_trimmed.is_empty() && enclosing_type != Some(name) {
        return None;
    }

    // At top level / namespace level (not inside a type), require a body `{` or `=>` so we never
    // mistake top-level statements (`Console.WriteLine(...)` / `runApp(...)`) for declarations.
    if enclosing_type.is_none() {
        let mut has_body = false;
        let mut pd = 0isize;
        let limit = masked_lines.len().min(idx + 6);
        'scan: for &l in &masked_lines[idx..limit] {
            let b = l.as_bytes();
            let mut k = 0;
            while k < b.len() {
                match b[k] {
                    b'(' => pd += 1,
                    b')' => pd -= 1,
                    b'{' if pd <= 0 => {
                        has_body = true;
                        break 'scan;
                    }
                    b'=' if pd <= 0 && k + 1 < b.len() && b[k + 1] == b'>' => {
                        has_body = true;
                        break 'scan;
                    }
                    b';' if pd <= 0 => break 'scan,
                    _ => {}
                }
                k += 1;
            }
        }
        if !has_body {
            return None;
        }
    }

    Some((prefix_trimmed.to_string(), full_name, true))
}

fn check_visibility(lang: Language, modifiers_and_prefix: &str, name: &str, in_interface: bool) -> bool {
    let words: Vec<&str> = modifiers_and_prefix.split_whitespace().collect();
    match lang {
        Language::CSharp => {
            if in_interface && !words.contains(&"private") {
                return true;
            }
            words.contains(&"public")
        }
        Language::Java => {
            if in_interface && !words.contains(&"private") {
                return true;
            }
            words.contains(&"public")
        }
        Language::Kotlin => {
            !words.contains(&"private")
                && !words.contains(&"protected")
                && !words.contains(&"internal")
        }
        Language::Swift => !words.contains(&"private") && !words.contains(&"fileprivate"),
        Language::Php => !words.contains(&"private") && !words.contains(&"protected"),
        Language::Dart => !name.starts_with('_'),
        _ => true,
    }
}

fn parse_jvm_cs_family(rel_path: &str, content: &str, lang: Language) -> ParseOutput {
    let raw_masked = mask_strings_and_comments(content, CommentStyle::CStyle);
    let masked = if matches!(lang, Language::Php | Language::Dart) {
        mask_single_quoted_per_line(&raw_masked)
    } else {
        raw_masked
    };
    let orig_lines: Vec<&str> = content.lines().collect();
    let raw_masked_lines: Vec<&str> = masked.lines().collect();
    let php_masked: Vec<Cow<'_, str>> = raw_masked_lines
        .iter()
        .map(|&l| {
            if lang == Language::Php {
                strip_php_hash_comments(l)
            } else {
                Cow::Borrowed(l)
            }
        })
        .collect();
    let masked_lines: Vec<&str> = php_masked.iter().map(|c| c.as_ref()).collect();

    let line_count = orig_lines.len() as u32;
    let usable_len = orig_lines.len().min(masked_lines.len());

    let module_doc = extract_module_doc(&orig_lines, &["///", "//"]);

    let mut symbols: Vec<ParsedSymbol> = Vec::new();
    let mut imports: Vec<ParsedImport> = Vec::new();
    let mut scopes: Vec<Scope> = Vec::new();

    let mut brace_depth: usize = 0;
    let mut paren_depth: isize = 0;
    let mut has_entry_sig = false;

    for idx in 0..usable_len {
        let orig_line = orig_lines[idx];
        let masked_line = masked_lines[idx];
        let line_num = (idx + 1) as u32;
        let trimmed_masked = masked_line.trim();

        // Check entry signatures
        if lang == Language::Swift
            && (trimmed_masked.contains("@main") || trimmed_masked.contains("@UIApplicationMain"))
        {
            has_entry_sig = true;
        }

        let top_scope_info: Option<(String, String, ScopeKind)> = scopes
            .last()
            .map(|s| (s.name.clone(), s.qualified_name.clone(), s.kind));
        let at_container_or_top = match scopes.last() {
            None => brace_depth == 0,
            Some(s) => brace_depth == s.target_depth,
        };
        let in_namespace_or_top = match scopes.last() {
            None => brace_depth == 0,
            Some(s) => s.kind == ScopeKind::Namespace && brace_depth == s.target_depth,
        };
        let enclosing_type = top_scope_info
            .as_ref()
            .and_then(|(n, qn, k)| match *k {
                ScopeKind::TypeContainer(sk) => Some((n.as_str(), qn.as_str(), sk)),
                ScopeKind::Namespace => None,
            });

        if !trimmed_masked.is_empty() && paren_depth == 0 {
            // 1. Imports
            match lang {
                Language::CSharp => {
                    if let Some(cap) = re_cs_using().captures(masked_line) {
                        imports.push(ParsedImport {
                            raw_target: cap[1].to_string(),
                            line: line_num,
                        });
                    }
                }
                Language::Java | Language::Kotlin => {
                    if let Some(cap) = re_jvm_import().captures(masked_line) {
                        imports.push(ParsedImport {
                            raw_target: cap[1].to_string(),
                            line: line_num,
                        });
                    }
                }
                Language::Swift => {
                    if let Some(cap) = re_swift_import().captures(masked_line) {
                        imports.push(ParsedImport {
                            raw_target: cap[1].to_string(),
                            line: line_num,
                        });
                    }
                }
                Language::Php => {
                    if in_namespace_or_top {
                        if let Some(cap) = re_php_use().captures(masked_line) {
                            imports.push(ParsedImport {
                                raw_target: cap[1].to_string(),
                                line: line_num,
                            });
                        }
                    }
                    if re_php_require_masked().is_match(masked_line) {
                        if let Some(cap) = re_php_require_orig().captures(orig_line) {
                            imports.push(ParsedImport {
                                raw_target: cap[1].to_string(),
                                line: line_num,
                            });
                        }
                    }
                }
                Language::Dart if re_dart_import_masked().is_match(masked_line) => {
                    if let Some(cap) = re_dart_import_orig().captures(orig_line) {
                        imports.push(ParsedImport {
                            raw_target: cap[1].to_string(),
                            line: line_num,
                        });
                    }
                }
                _ => {}
            }

            // 2. Namespace / Package declarations
            if in_namespace_or_top {
                if matches!(lang, Language::CSharp | Language::Php) {
                    if let Some(cap) = re_namespace().captures(masked_line) {
                        let name = cap[1].to_string();
                        let (has_braces, end_idx) = if masked_line.contains(';') {
                            (false, usable_len.saturating_sub(1))
                        } else {
                            find_type_decl_span(&masked_lines, idx)
                        };
                        let sig = clean_signature(orig_line, 180);
                        let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: name.clone(),
                            kind: SymbolKind::Namespace,
                            parent: None,
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: (end_idx + 1) as u32,
                            is_public: true,
                        });
                        if has_braces {
                            scopes.push(Scope {
                                name: name.clone(),
                                qualified_name: name,
                                kind: ScopeKind::Namespace,
                                target_depth: brace_depth + 1,
                                end_idx,
                            });
                        }
                        let (bd, pd) = count_braces_parens(masked_line);
                        if bd >= 0 {
                            brace_depth += bd as usize;
                        } else {
                            brace_depth = brace_depth.saturating_sub((-bd) as usize);
                        }
                        paren_depth = (paren_depth + pd).max(0);
                        continue;
                    }
                } else if matches!(lang, Language::Java | Language::Kotlin | Language::Dart) {
                    if let Some(cap) = re_package().captures(masked_line) {
                        let name = cap[1].to_string();
                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: name,
                            kind: SymbolKind::Module,
                            parent: None,
                            signature: clean_signature(orig_line, 180),
                            doc: None,
                            start_line: line_num,
                            end_line: line_num,
                            is_public: true,
                        });
                    }
                }
            }

            // 3. Declarations at valid scope depth
            if at_container_or_top {
                let mut matched_symbol = false;

                // Type declarations
                if let Some(cap) = re_type_decl().captures(masked_line) {
                    let kw = cap[1].trim();
                    let mut name = cap[2].to_string();
                    // Guard against Swift `class func ...` / `class var ...` or accidental keyword captures
                    if !matches!(
                        name.as_str(),
                        "func"
                            | "var"
                            | "let"
                            | "init"
                            | "deinit"
                            | "subscript"
                            | "class"
                            | "struct"
                            | "interface"
                            | "enum"
                            | "trait"
                            | "protocol"
                            | "record"
                            | "mixin"
                            | "actor"
                            | "extension"
                    ) {
                        if lang == Language::Dart && kw == "extension" {
                            if let Some(dcap) = re_dart_ext_on().captures(masked_line) {
                                name = dcap
                                    .get(1)
                                    .map(|m| m.as_str().to_string())
                                    .unwrap_or_else(|| dcap[2].to_string());
                            }
                        }
                        let kind = if kw.starts_with("enum") {
                            SymbolKind::Enum
                        } else if kw == "struct" || kw == "record struct" {
                            SymbolKind::Struct
                        } else if kw == "interface" || kw == "protocol" {
                            SymbolKind::Interface
                        } else if kw == "trait" || kw.starts_with("mixin") {
                            SymbolKind::Trait
                        } else if kw == "extension" {
                            SymbolKind::Impl
                        } else {
                            SymbolKind::Class
                        };

                        let (has_braces, end_idx) = find_type_decl_span(&masked_lines, idx);
                        let (parent, qname) = match top_scope_info.as_ref() {
                            Some((sn, sqn, _)) => (Some(sn.clone()), format!("{sqn}.{name}")),
                            None => (None, name.clone()),
                        };
                        let prefix = &masked_line[..cap.get(1).map(|m| m.start()).unwrap_or(0)];
                        let is_public = check_visibility(lang, prefix, &name, false);
                        let sig = collect_header_sig(&orig_lines, &masked_lines, idx);
                        let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);

                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: qname.clone(),
                            kind,
                            parent,
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: (end_idx + 1) as u32,
                            is_public,
                        });
                        if has_braces {
                            scopes.push(Scope {
                                name,
                                qualified_name: qname,
                                kind: ScopeKind::TypeContainer(kind),
                                target_depth: brace_depth + 1,
                                end_idx,
                            });
                        }
                        matched_symbol = true;
                    }
                }

                // Kotlin `object Name` / `companion object`
                if !matched_symbol && lang == Language::Kotlin {
                    if let Some(cap) = re_kt_object().captures(masked_line) {
                        let name = cap
                            .get(1)
                            .map(|m| m.as_str().to_string())
                            .unwrap_or_else(|| "Companion".to_string());
                        let (has_braces, end_idx) = find_type_decl_span(&masked_lines, idx);
                        let (parent, qname) = match top_scope_info.as_ref() {
                            Some((sn, sqn, _)) => (Some(sn.clone()), format!("{sqn}.{name}")),
                            None => (None, name.clone()),
                        };
                        let is_public = check_visibility(lang, masked_line, &name, false);
                        let sig = collect_header_sig(&orig_lines, &masked_lines, idx);
                        let doc = extract_doc_comment(&orig_lines, idx, &["///", "//"]);
                        symbols.push(ParsedSymbol {
                            name: name.clone(),
                            qualified_name: qname.clone(),
                            kind: SymbolKind::Class,
                            parent,
                            signature: sig,
                            doc,
                            start_line: line_num,
                            end_line: (end_idx + 1) as u32,
                            is_public,
                        });
                        if has_braces {
                            scopes.push(Scope {
                                name,
                                qualified_name: qname,
                                kind: ScopeKind::TypeContainer(SymbolKind::Class),
                                target_depth: brace_depth + 1,
                                end_idx,
                            });
                        }
                        matched_symbol = true;
                    }
                }

                // Swift `typealias`
                if !matched_symbol && lang == Language::Swift {
                    if let Some(cap) = re_swift_typealias().captures(masked_line) {
                        let name = cap[1].to_string();
                        let (parent, qname) = match top_scope_info.as_ref() {
                            Some((sn, sqn, _)) => (Some(sn.clone()), format!("{sqn}.{name}")),
                            None => (None, name.clone()),
                        };
                        let is_public = check_visibility(lang, masked_line, &name, false);
                        symbols.push(ParsedSymbol {
                            name,
                            qualified_name: qname,
                            kind: SymbolKind::TypeAlias,
                            parent,
                            signature: clean_signature(orig_line, 180),
                            doc: extract_doc_comment(&orig_lines, idx, &["///", "//"]),
                            start_line: line_num,
                            end_line: line_num,
                            is_public,
                        });
                        matched_symbol = true;
                    }
                }

                // Methods / Functions
                if !matched_symbol {
                    let in_iface = enclosing_type
                        .is_some_and(|(_, _, k)| k == SymbolKind::Interface);
                    let in_enum = enclosing_type
                        .is_some_and(|(_, _, k)| k == SymbolKind::Enum);

                    match lang {
                        Language::Kotlin => {
                            if let Some(cap) = re_kt_fun().captures(masked_line) {
                                let mods = &cap[1];
                                let ext_recv = cap.get(2).map(|m| m.as_str());
                                let name = cap[3].to_string();
                                if name == "main" {
                                    has_entry_sig = true;
                                }
                                let end_idx = find_method_end(&masked_lines, idx);
                                let (kind, parent, qname) = match enclosing_type {
                                    Some((pn, pqn, _)) => (
                                        SymbolKind::Method,
                                        Some(pn.to_string()),
                                        format!("{pqn}.{name}"),
                                    ),
                                    None => match ext_recv {
                                        Some(r) => (
                                            SymbolKind::Method,
                                            Some(r.to_string()),
                                            format!("{r}.{name}"),
                                        ),
                                        None => (SymbolKind::Function, None, name.clone()),
                                    },
                                };
                                symbols.push(ParsedSymbol {
                                    name: name.clone(),
                                    qualified_name: qname,
                                    kind,
                                    parent,
                                    signature: collect_header_sig(&orig_lines, &masked_lines, idx),
                                    doc: extract_doc_comment(&orig_lines, idx, &["///", "//"]),
                                    start_line: line_num,
                                    end_line: (end_idx + 1) as u32,
                                    is_public: check_visibility(lang, mods, &name, in_iface),
                                });
                            } else if let Some((pn, pqn, _)) = enclosing_type {
                                if let Some(cap) = re_kt_constructor().captures(masked_line) {
                                    let end_idx = find_method_end(&masked_lines, idx);
                                    symbols.push(ParsedSymbol {
                                        name: "constructor".to_string(),
                                        qualified_name: format!("{pqn}.constructor"),
                                        kind: SymbolKind::Method,
                                        parent: Some(pn.to_string()),
                                        signature: collect_header_sig(
                                            &orig_lines,
                                            &masked_lines,
                                            idx,
                                        ),
                                        doc: extract_doc_comment(&orig_lines, idx, &["///", "//"]),
                                        start_line: line_num,
                                        end_line: (end_idx + 1) as u32,
                                        is_public: check_visibility(
                                            lang,
                                            &cap[1],
                                            "constructor",
                                            in_iface,
                                        ),
                                    });
                                }
                            }
                        }
                        Language::Swift => {
                            let matched_sw = re_swift_func()
                                .captures(masked_line)
                                .or_else(|| re_swift_init().captures(masked_line));
                            if let Some(cap) = matched_sw {
                                let mods = &cap[1];
                                let name = cap[2].to_string();
                                let end_idx = find_method_end(&masked_lines, idx);
                                let (kind, parent, qname) = match enclosing_type {
                                    Some((pn, pqn, _)) => (
                                        SymbolKind::Method,
                                        Some(pn.to_string()),
                                        format!("{pqn}.{name}"),
                                    ),
                                    None => (SymbolKind::Function, None, name.clone()),
                                };
                                symbols.push(ParsedSymbol {
                                    name: name.clone(),
                                    qualified_name: qname,
                                    kind,
                                    parent,
                                    signature: collect_header_sig(&orig_lines, &masked_lines, idx),
                                    doc: extract_doc_comment(&orig_lines, idx, &["///", "//"]),
                                    start_line: line_num,
                                    end_line: (end_idx + 1) as u32,
                                    is_public: check_visibility(lang, mods, &name, in_iface),
                                });
                            }
                        }
                        Language::Php => {
                            if let Some(cap) = re_php_func().captures(masked_line) {
                                let mods = &cap[1];
                                let name = cap[2].to_string();
                                let end_idx = find_method_end(&masked_lines, idx);
                                let (kind, parent, qname) = match enclosing_type {
                                    Some((pn, pqn, _)) => (
                                        SymbolKind::Method,
                                        Some(pn.to_string()),
                                        format!("{pqn}::{name}"),
                                    ),
                                    None => match top_scope_info.as_ref() {
                                        Some((sn, sqn, _)) => (
                                            SymbolKind::Function,
                                            Some(sn.clone()),
                                            format!("{sqn}\\{name}"),
                                        ),
                                        None => (SymbolKind::Function, None, name.clone()),
                                    },
                                };
                                symbols.push(ParsedSymbol {
                                    name: name.clone(),
                                    qualified_name: qname,
                                    kind,
                                    parent,
                                    signature: collect_header_sig(&orig_lines, &masked_lines, idx),
                                    doc: extract_doc_comment(&orig_lines, idx, &["///", "//", "#"]),
                                    start_line: line_num,
                                    end_line: (end_idx + 1) as u32,
                                    is_public: check_visibility(lang, mods, &name, in_iface),
                                });
                            }
                        }
                        Language::CSharp | Language::Java | Language::Dart => {
                            let allow_here = enclosing_type.is_some()
                                || matches!(lang, Language::Dart | Language::CSharp);
                            if allow_here {
                                let enc_name = enclosing_type.map(|(n, _, _)| n);
                                if let Some((prefix, name, _)) = match_c_like_method(
                                    &masked_lines,
                                    idx,
                                    lang,
                                    enc_name,
                                    in_enum,
                                ) {
                                    if (lang == Language::CSharp && name == "Main")
                                        || (matches!(lang, Language::Java | Language::Dart)
                                            && name == "main")
                                    {
                                        has_entry_sig = true;
                                    }
                                    let end_idx = find_method_end(&masked_lines, idx);
                                    let (kind, parent, qname) = match enclosing_type {
                                        Some((pn, pqn, _)) => {
                                            let q = if name.starts_with(pn)
                                                && name[pn.len()..].starts_with('.')
                                            {
                                                if pqn == pn {
                                                    name.clone()
                                                } else if let Some(prefix_ns) = pqn.strip_suffix(&format!(".{pn}")) {
                                                    format!("{prefix_ns}.{name}")
                                                } else {
                                                    format!("{pqn}.{name}")
                                                }
                                            } else {
                                                format!("{pqn}.{name}")
                                            };
                                            (SymbolKind::Method, Some(pn.to_string()), q)
                                        }
                                        None => match top_scope_info.as_ref() {
                                            Some((sn, sqn, _)) => (
                                                SymbolKind::Function,
                                                Some(sn.clone()),
                                                format!("{sqn}.{name}"),
                                            ),
                                            None => (SymbolKind::Function, None, name.clone()),
                                        },
                                    };
                                    symbols.push(ParsedSymbol {
                                        name: name.clone(),
                                        qualified_name: qname,
                                        kind,
                                        parent,
                                        signature: collect_header_sig(
                                            &orig_lines,
                                            &masked_lines,
                                            idx,
                                        ),
                                        doc: extract_doc_comment(&orig_lines, idx, &["///", "//"]),
                                        start_line: line_num,
                                        end_line: (end_idx + 1) as u32,
                                        is_public: check_visibility(lang, &prefix, &name, in_iface),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }

        let (bd, pd) = count_braces_parens(masked_line);
        if bd >= 0 {
            brace_depth += bd as usize;
        } else {
            brace_depth = brace_depth.saturating_sub((-bd) as usize);
        }
        paren_depth = (paren_depth + pd).max(0);

        while let Some(top) = scopes.last() {
            if idx >= top.end_idx || (brace_depth < top.target_depth && idx > top.end_idx) {
                scopes.pop();
            } else {
                break;
            }
        }
    }

    let refs: Vec<ParsedRef> = extract_refs(&masked_lines, &symbols, JVM_CS_KEYWORDS);
    let is_entry_point = is_entry_point_path(rel_path, lang) || has_entry_sig;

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

pub fn parse_go_jvm_cs(rel_path: &str, content: &str, lang: Language) -> ParseOutput {
    if lang == Language::Go {
        parse_go(rel_path, content)
    } else {
        parse_jvm_cs_family(rel_path, content, lang)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_types_methods_and_imports() {
        let src = r#"// Package net provides networking.
package main

import (
    "fmt"
    nethttp "net/http"
)

const MaxConns = 64
const (
    defaultPort = 8080
    _ = iota
)

type (
    Server struct {
        port int
    }
    Handler interface {
        Serve() error
    }
    Port = int
)

func (s *Server) Start() error {
    return nil
}

func main() {
    fmt.Println(nethttp.StatusOK)
}
"#;
        let out = parse_go_jvm_cs("cmd/app/main.go", src, Language::Go);
        assert!(out.is_entry_point);
        assert_eq!(out.module_doc.as_deref(), Some("Package net provides networking."));
        let imps: Vec<&str> = out.imports.iter().map(|i| i.raw_target.as_str()).collect();
        assert!(imps.contains(&"fmt"));
        assert!(imps.contains(&"net/http"));

        assert!(out.symbols.iter().any(|s| s.name == "Server" && s.kind == SymbolKind::Struct && s.is_public));
        assert!(out.symbols.iter().any(|s| s.name == "Handler" && s.kind == SymbolKind::Interface && s.is_public));
        assert!(out.symbols.iter().any(|s| s.name == "Port" && s.kind == SymbolKind::TypeAlias && s.is_public));
        assert!(out.symbols.iter().any(|s| s.qualified_name == "Server.Start" && s.kind == SymbolKind::Method && s.is_public));
        assert!(out.symbols.iter().any(|s| s.name == "MaxConns" && s.kind == SymbolKind::Const && s.is_public));
        assert!(out.symbols.iter().any(|s| s.name == "defaultPort" && s.kind == SymbolKind::Const && !s.is_public));
        assert!(!out.symbols.iter().any(|s| s.name == "_"));
    }

    #[test]
    fn parses_csharp_java_kotlin_swift_php_and_dart() {
        let cs = r#"
using System;
using Alias = MyApp.Core.Helper;

namespace MyApp.Services
{
    public record struct Point(int X, int Y);

    public class Worker
    {
        public Worker(int id) {}
        public async Task RunAsync() => await Task.Yield();
        private void Secret() {}
        public static void Main(string[] args) {}
    }
}
"#;
        let cs_out = parse_go_jvm_cs("Worker.cs", cs, Language::CSharp);
        assert!(cs_out.is_entry_point);
        assert!(cs_out.imports.iter().any(|i| i.raw_target == "System"));
        assert!(cs_out.imports.iter().any(|i| i.raw_target == "MyApp.Core.Helper"));
        assert!(cs_out.symbols.iter().any(|s| s.name == "Point" && s.kind == SymbolKind::Struct));
        assert!(cs_out.symbols.iter().any(|s| s.qualified_name == "MyApp.Services.Worker.RunAsync" && s.is_public));
        assert!(cs_out.symbols.iter().any(|s| s.qualified_name == "MyApp.Services.Worker.Secret" && !s.is_public));

        let kt = r#"
package com.example
import kotlinx.coroutines.*

data class User(val id: Int)

class Repo {
    companion object {
        fun create(): Repo = Repo()
    }
    private fun internalCheck() {}
}

fun String.slug(): String = lowercase()
fun main() {}
"#;
        let kt_out = parse_go_jvm_cs("Repo.kt", kt, Language::Kotlin);
        assert!(kt_out.is_entry_point);
        assert!(kt_out.imports.iter().any(|i| i.raw_target == "kotlinx.coroutines.*"));
        assert!(kt_out.symbols.iter().any(|s| s.name == "User" && s.kind == SymbolKind::Class));
        assert!(kt_out.symbols.iter().any(|s| s.qualified_name == "Repo.Companion.create" && s.is_public));
        assert!(kt_out.symbols.iter().any(|s| s.qualified_name == "Repo.internalCheck" && !s.is_public));
        assert!(kt_out.symbols.iter().any(|s| s.qualified_name == "String.slug" && s.kind == SymbolKind::Method));

        let dart = r#"
import 'package:flutter/material.dart';

mixin class CacheMixin {
  void clear() {}
}

class Box {
  Box.named();
  int _hidden() => 0;
}

extension StringExt on String {
  String cap() => this;
}
"#;
        let dart_out = parse_go_jvm_cs("lib/box.dart", dart, Language::Dart);
        assert!(dart_out.imports.iter().any(|i| i.raw_target == "package:flutter/material.dart"));
        assert!(dart_out.symbols.iter().any(|s| s.name == "CacheMixin" && s.kind == SymbolKind::Trait));
        assert!(dart_out.symbols.iter().any(|s| s.qualified_name == "Box.named" && s.is_public));
        assert!(dart_out.symbols.iter().any(|s| s.qualified_name == "Box._hidden" && !s.is_public));
        assert!(dart_out.symbols.iter().any(|s| s.name == "StringExt" && s.kind == SymbolKind::Impl));

        let php = r#"<?php
namespace App\Http;
use App\Models\User;
require_once 'boot.php';

readonly class Controller {
    public function index() {}
    private function guard() {}
}
"#;
        let php_out = parse_go_jvm_cs("Controller.php", php, Language::Php);
        assert!(php_out.imports.iter().any(|i| i.raw_target == r"App\Models\User"));
        assert!(php_out.imports.iter().any(|i| i.raw_target == "boot.php"));
        assert!(php_out.symbols.iter().any(|s| s.name == "Controller" && s.kind == SymbolKind::Class));
        assert!(php_out.symbols.iter().any(|s| s.qualified_name == "Controller::index" && s.is_public));
        assert!(php_out.symbols.iter().any(|s| s.qualified_name == "Controller::guard" && !s.is_public));

        let swift = r#"
@testable import CoreKit
@main
struct App {
    init() {}
    fileprivate func helper() {}
}
typealias Handler = () -> Void
"#;
        let swift_out = parse_go_jvm_cs("App.swift", swift, Language::Swift);
        assert!(swift_out.is_entry_point);
        assert!(swift_out.imports.iter().any(|i| i.raw_target == "CoreKit"));
        assert!(swift_out.symbols.iter().any(|s| s.name == "App" && s.kind == SymbolKind::Struct));
        assert!(swift_out.symbols.iter().any(|s| s.qualified_name == "App.init" && s.is_public));
        assert!(swift_out.symbols.iter().any(|s| s.qualified_name == "App.helper" && !s.is_public));
        assert!(swift_out.symbols.iter().any(|s| s.name == "Handler" && s.kind == SymbolKind::TypeAlias));
    }
}
