use std::sync::OnceLock;

use regex::Regex;

use crate::model::{Language, ParseOutput, ParsedImport, ParsedSymbol, SymbolKind};

use super::{
    clean_signature, extract_doc_comment, extract_module_doc, extract_refs, find_brace_block_end,
    is_entry_point_path, mask_strings_and_comments, CommentStyle,
};

const RUST_KEYWORDS: &[&str] = &[
    "as",
    "async",
    "await",
    "break",
    "const",
    "continue",
    "crate",
    "dyn",
    "else",
    "enum",
    "extern",
    "false",
    "fn",
    "for",
    "if",
    "impl",
    "in",
    "let",
    "loop",
    "match",
    "mod",
    "move",
    "mut",
    "pub",
    "ref",
    "return",
    "self",
    "Self",
    "static",
    "struct",
    "super",
    "trait",
    "true",
    "type",
    "unsafe",
    "use",
    "where",
    "while",
    "abstract",
    "become",
    "box",
    "do",
    "final",
    "macro",
    "override",
    "priv",
    "try",
    "typeof",
    "unsized",
    "virtual",
    "yield",
    "union",
    "macro_rules",
    "bool",
    "char",
    "str",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
    "isize",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
    "f32",
    "f64",
];

fn re_visibility() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^pub(?:\s*\(([^)]*)\))?\s+").expect("valid rust visibility regex")
    })
}

fn re_use_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^use\s+").expect("valid rust use regex"))
}

fn re_extern_crate() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^extern\s+crate\s+([A-Za-z_][A-Za-z0-9_]*)\b")
            .expect("valid rust extern crate regex")
    })
}

fn re_mod_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^mod\s+([A-Za-z_][A-Za-z0-9_]*)\b").expect("valid rust mod regex")
    })
}

fn re_fn_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"^(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern(?:\s+(?:"[^"]*"|\s+))?\s+)?fn\s+([A-Za-z_][A-Za-z0-9_]*)\b"#,
        )
        .expect("valid rust fn regex")
    })
}

fn re_struct_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^struct\s+([A-Za-z_][A-Za-z0-9_]*)\b").expect("valid rust struct regex")
    })
}

fn re_enum_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^enum\s+([A-Za-z_][A-Za-z0-9_]*)\b").expect("valid rust enum regex")
    })
}

fn re_trait_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:unsafe\s+)?trait\s+([A-Za-z_][A-Za-z0-9_]*)\b")
            .expect("valid rust trait regex")
    })
}

fn re_impl_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:unsafe\s+)?impl\b").expect("valid rust impl regex"))
}

fn re_type_alias() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^type\s+([A-Za-z_][A-Za-z0-9_]*)\b").expect("valid rust type regex")
    })
}

fn re_const_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^const\s+([A-Za-z_][A-Za-z0-9_]*)\s*:").expect("valid rust const regex")
    })
}

fn re_static_decl() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^static\s+(?:mut\s+)?([A-Za-z_][A-Za-z0-9_]*)\s*:")
            .expect("valid rust static regex")
    })
}

fn re_macro_rules() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^macro_rules!\s+([A-Za-z_][A-Za-z0-9_]*)")
            .expect("valid rust macro_rules regex")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Module,
    Trait,
    Impl,
    Function,
    Opaque,
}

#[derive(Debug, Clone)]
struct ScopeFrame {
    kind: ScopeKind,
    name: String,
    open_depth: usize,
    is_public: bool,
}

pub fn parse_rust(rel_path: &str, content: &str) -> ParseOutput {
    let orig_lines: Vec<&str> = content.lines().collect();
    let masked = mask_strings_and_comments(content, CommentStyle::CStyle);
    let masked_lines: Vec<&str> = masked.lines().collect();
    let line_count = orig_lines.len() as u32;

    let module_doc = extract_module_doc(&orig_lines, &["//!"]);
    let mut symbols: Vec<ParsedSymbol> = Vec::new();
    let mut imports: Vec<ParsedImport> = Vec::new();
    let mut is_entry_point = is_entry_point_path(rel_path, Language::Rust);

    let mut scope_stack: Vec<ScopeFrame> = Vec::new();
    let mut brace_depth: usize = 0;

    let n = masked_lines.len();
    let mut idx = 0usize;

    while idx < n {
        let mline = masked_lines[idx];
        let trimmed = mline.trim();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
            idx += 1;
            continue;
        }

        if trimmed.starts_with('}') {
            update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
            idx += 1;
            continue;
        }

        let (has_pub, rest) = parse_visibility(trimmed);

        // Extract `use ...;` even inside functions
        if re_use_decl().is_match(rest) {
            let (end_idx, collected) = collect_until_semi(&masked_lines, idx, 20);
            if let Some(tree) = extract_use_tree_str(&collected) {
                let mut targets = Vec::new();
                expand_use_tree("", &tree, &mut targets);
                for raw_target in targets {
                    if !raw_target.is_empty() {
                        imports.push(ParsedImport {
                            raw_target,
                            line: (idx + 1) as u32,
                        });
                    }
                }
            }
            for k in idx..=end_idx {
                update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
            }
            idx = end_idx + 1;
            continue;
        }

        if let Some(caps) = re_extern_crate().captures(rest) {
            if let Some(m) = caps.get(1) {
                imports.push(ParsedImport {
                    raw_target: m.as_str().to_string(),
                    line: (idx + 1) as u32,
                });
            }
            update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
            idx += 1;
            continue;
        }

        // Skip item parsing inside function bodies, struct/enum fields, or macro_rules! bodies
        if scope_stack
            .iter()
            .any(|s| matches!(s.kind, ScopeKind::Function | ScopeKind::Opaque))
        {
            update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
            idx += 1;
            continue;
        }

        // `mod foo;` (external module import) OR `mod foo { ... }` (inline module symbol)
        if let Some(caps) = re_mod_decl().captures(rest) {
            let mod_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let (hdr_end, term) = collect_rust_header(&masked_lines, idx, 4);
            if term == Some(';') {
                imports.push(ParsedImport {
                    raw_target: mod_name,
                    line: (idx + 1) as u32,
                });
                for k in idx..=hdr_end {
                    update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
                }
                idx = hdr_end + 1;
                continue;
            } else if term == Some('{') {
                let end_idx = find_brace_block_end(&masked_lines, hdr_end);
                let parent = current_parent_name(&scope_stack);
                let qualified_name = join_rust_scope(&scope_stack, &mod_name);
                let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
                let raw_sig = build_signature_orig(&orig_lines, &masked_lines, idx, hdr_end, term);

                symbols.push(ParsedSymbol {
                    name: mod_name.clone(),
                    qualified_name,
                    kind: SymbolKind::Module,
                    parent,
                    signature: clean_signature(&raw_sig, 180),
                    doc,
                    start_line: (idx + 1) as u32,
                    end_line: (end_idx + 1) as u32,
                    is_public: has_pub,
                });

                let depth_before = brace_depth;
                for k in idx..=hdr_end {
                    update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
                }
                if end_idx > hdr_end && brace_depth > depth_before {
                    scope_stack.push(ScopeFrame {
                        kind: ScopeKind::Module,
                        name: mod_name,
                        open_depth: brace_depth,
                        is_public: has_pub,
                    });
                }
                idx = hdr_end + 1;
                continue;
            }
        }

        // `macro_rules! name { ... }` / `( ... );` / `[ ... ];`
        if let Some(caps) = re_macro_rules().captures(rest) {
            let macro_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let end_idx = find_macro_rules_end(&masked_lines, idx);
            let is_public = has_macro_export(&orig_lines, idx);
            let parent = current_parent_name(&scope_stack);
            let qualified_name = join_rust_scope(&scope_stack, &macro_name);
            let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
            let sig = format!("macro_rules! {macro_name}");

            symbols.push(ParsedSymbol {
                name: macro_name,
                qualified_name,
                kind: SymbolKind::Macro,
                parent,
                signature: sig,
                doc,
                start_line: (idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                is_public,
            });

            // Advance across the entire macro_rules! block cleanly (its braces are balanced)
            for k in idx..=end_idx {
                update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
            }
            idx = end_idx + 1;
            continue;
        }

        // `[pub] [default] [const] [async] [unsafe] [extern "C"] fn name(...)`
        // Checked BEFORE `const` so `const fn` is parsed as Function/Method!
        if let Some(caps) = re_fn_decl().captures(rest) {
            let fn_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let (hdr_end, term) = collect_rust_header(&masked_lines, idx, 14);
            let end_idx = if term == Some('{') {
                find_brace_block_end(&masked_lines, hdr_end)
            } else {
                hdr_end
            };

            let (kind, parent, qualified_name, item_public) = match scope_stack.last() {
                Some(frame) if frame.kind == ScopeKind::Impl => (
                    SymbolKind::Method,
                    Some(frame.name.clone()),
                    join_rust_scope(&scope_stack, &fn_name),
                    has_pub,
                ),
                Some(frame) if frame.kind == ScopeKind::Trait => (
                    SymbolKind::Method,
                    Some(frame.name.clone()),
                    join_rust_scope(&scope_stack, &fn_name),
                    frame.is_public,
                ),
                _ => (
                    SymbolKind::Function,
                    current_parent_name(&scope_stack),
                    join_rust_scope(&scope_stack, &fn_name),
                    has_pub,
                ),
            };

            if kind == SymbolKind::Function && fn_name == "main" && parent.is_none() {
                is_entry_point = true;
            }

            let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
            let raw_sig = build_signature_orig(&orig_lines, &masked_lines, idx, hdr_end, term);

            symbols.push(ParsedSymbol {
                name: fn_name,
                qualified_name,
                kind,
                parent,
                signature: clean_signature(&raw_sig, 220),
                doc,
                start_line: (idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                is_public: item_public,
            });

            let depth_before = brace_depth;
            for k in idx..=hdr_end {
                update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
            }
            if term == Some('{') && end_idx > hdr_end && brace_depth > depth_before {
                scope_stack.push(ScopeFrame {
                    kind: ScopeKind::Function,
                    name: String::new(),
                    open_depth: brace_depth,
                    is_public: false,
                });
            }
            idx = hdr_end + 1;
            continue;
        }

        // `[unsafe] impl [Trait for] Type { ... }`
        if re_impl_decl().is_match(rest) {
            let (hdr_end, term) = collect_rust_header(&masked_lines, idx, 10);
            if term == Some('{') {
                let end_idx = find_brace_block_end(&masked_lines, hdr_end);
                let masked_hdr = join_masked_up_to_brace(&masked_lines, idx, hdr_end);
                let (sym_name, scope_type_name) = parse_impl_target(&masked_hdr);

                let parent = current_parent_name(&scope_stack);
                let qualified_name = join_rust_scope(&scope_stack, &sym_name);
                let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
                let raw_sig = build_signature_orig(&orig_lines, &masked_lines, idx, hdr_end, term);

                symbols.push(ParsedSymbol {
                    name: sym_name,
                    qualified_name,
                    kind: SymbolKind::Impl,
                    parent,
                    signature: clean_signature(&raw_sig, 200),
                    doc,
                    start_line: (idx + 1) as u32,
                    end_line: (end_idx + 1) as u32,
                    is_public: false,
                });

                let depth_before = brace_depth;
                for k in idx..=hdr_end {
                    update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
                }
                if end_idx > hdr_end && brace_depth > depth_before {
                    scope_stack.push(ScopeFrame {
                        kind: ScopeKind::Impl,
                        name: scope_type_name,
                        open_depth: brace_depth,
                        is_public: false,
                    });
                }
                idx = hdr_end + 1;
                continue;
            }
        }

        // `[pub] [unsafe] trait Name { ... }`
        if let Some(caps) = re_trait_decl().captures(rest) {
            let trait_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let (hdr_end, term) = collect_rust_header(&masked_lines, idx, 10);
            if term == Some('{') {
                let end_idx = find_brace_block_end(&masked_lines, hdr_end);
                let parent = current_parent_name(&scope_stack);
                let qualified_name = join_rust_scope(&scope_stack, &trait_name);
                let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
                let raw_sig = build_signature_orig(&orig_lines, &masked_lines, idx, hdr_end, term);

                symbols.push(ParsedSymbol {
                    name: trait_name.clone(),
                    qualified_name,
                    kind: SymbolKind::Trait,
                    parent,
                    signature: clean_signature(&raw_sig, 200),
                    doc,
                    start_line: (idx + 1) as u32,
                    end_line: (end_idx + 1) as u32,
                    is_public: has_pub,
                });

                let depth_before = brace_depth;
                for k in idx..=hdr_end {
                    update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
                }
                if end_idx > hdr_end && brace_depth > depth_before {
                    scope_stack.push(ScopeFrame {
                        kind: ScopeKind::Trait,
                        name: trait_name,
                        open_depth: brace_depth,
                        is_public: has_pub,
                    });
                }
                idx = hdr_end + 1;
                continue;
            }
        }

        // `[pub] struct Name ...`
        if let Some(caps) = re_struct_decl().captures(rest) {
            let struct_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let (hdr_end, term) = collect_rust_header(&masked_lines, idx, 10);
            let end_idx = if term == Some('{') {
                find_brace_block_end(&masked_lines, hdr_end)
            } else {
                hdr_end
            };

            let parent = current_parent_name(&scope_stack);
            let qualified_name = join_rust_scope(&scope_stack, &struct_name);
            let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
            let raw_sig = build_signature_orig(&orig_lines, &masked_lines, idx, hdr_end, term);

            symbols.push(ParsedSymbol {
                name: struct_name,
                qualified_name,
                kind: SymbolKind::Struct,
                parent,
                signature: clean_signature(&raw_sig, 200),
                doc,
                start_line: (idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                is_public: has_pub,
            });

            let depth_before = brace_depth;
            for k in idx..=hdr_end {
                update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
            }
            if term == Some('{') && end_idx > hdr_end && brace_depth > depth_before {
                scope_stack.push(ScopeFrame {
                    kind: ScopeKind::Opaque,
                    name: String::new(),
                    open_depth: brace_depth,
                    is_public: false,
                });
            }
            idx = hdr_end + 1;
            continue;
        }

        // `[pub] enum Name ...`
        if let Some(caps) = re_enum_decl().captures(rest) {
            let enum_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let (hdr_end, term) = collect_rust_header(&masked_lines, idx, 10);
            let end_idx = if term == Some('{') {
                find_brace_block_end(&masked_lines, hdr_end)
            } else {
                hdr_end
            };

            let parent = current_parent_name(&scope_stack);
            let qualified_name = join_rust_scope(&scope_stack, &enum_name);
            let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
            let raw_sig = build_signature_orig(&orig_lines, &masked_lines, idx, hdr_end, term);

            symbols.push(ParsedSymbol {
                name: enum_name,
                qualified_name,
                kind: SymbolKind::Enum,
                parent,
                signature: clean_signature(&raw_sig, 200),
                doc,
                start_line: (idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                is_public: has_pub,
            });

            let depth_before = brace_depth;
            for k in idx..=hdr_end {
                update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
            }
            if term == Some('{') && end_idx > hdr_end && brace_depth > depth_before {
                scope_stack.push(ScopeFrame {
                    kind: ScopeKind::Opaque,
                    name: String::new(),
                    open_depth: brace_depth,
                    is_public: false,
                });
            }
            idx = hdr_end + 1;
            continue;
        }

        // `[pub] type Name ...;`
        if let Some(caps) = re_type_alias().captures(rest) {
            let type_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let (end_idx, _) = collect_until_semi(&masked_lines, idx, 6);
            let (parent, item_public) = item_parent_and_vis(&scope_stack, has_pub);
            let qualified_name = join_rust_scope(&scope_stack, &type_name);
            let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
            let raw_sig = join_orig_lines(&orig_lines, idx, end_idx);

            symbols.push(ParsedSymbol {
                name: type_name,
                qualified_name,
                kind: SymbolKind::TypeAlias,
                parent,
                signature: clean_signature(&raw_sig, 200),
                doc,
                start_line: (idx + 1) as u32,
                end_line: (end_idx + 1) as u32,
                is_public: item_public,
            });

            for k in idx..=end_idx {
                update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
            }
            idx = end_idx + 1;
            continue;
        }

        // `[pub] const NAME: Type = ...;` or `[pub] static [mut] NAME: Type = ...;`
        if let Some(caps) = re_const_decl()
            .captures(rest)
            .or_else(|| re_static_decl().captures(rest))
        {
            let const_name = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            let (end_idx, _) = collect_until_semi(&masked_lines, idx, 8);
            if const_name != "_" {
                let (parent, item_public) = item_parent_and_vis(&scope_stack, has_pub);
                let qualified_name = join_rust_scope(&scope_stack, &const_name);
                let doc = extract_doc_comment(&orig_lines, idx, &["///", "/**"]);
                let raw_sig = join_orig_lines(&orig_lines, idx, end_idx);

                symbols.push(ParsedSymbol {
                    name: const_name,
                    qualified_name,
                    kind: SymbolKind::Const,
                    parent,
                    signature: clean_signature(&raw_sig, 200),
                    doc,
                    start_line: (idx + 1) as u32,
                    end_line: (end_idx + 1) as u32,
                    is_public: item_public,
                });
            }

            for k in idx..=end_idx {
                update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
            }
            idx = end_idx + 1;
            continue;
        }

        // Fallback: track braces on unhandled lines (e.g. `extern "C" { ... }`)
        update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
        idx += 1;
    }

    let refs = extract_refs(&masked_lines, &symbols, RUST_KEYWORDS);

    ParseOutput {
        language: Language::Rust,
        line_count,
        module_doc,
        symbols,
        imports,
        refs,
        is_entry_point,
    }
}

fn parse_visibility(trimmed: &str) -> (bool, &str) {
    if let Some(m) = re_visibility().captures(trimmed) {
        let whole = m.get(0).unwrap();
        let vis_inner = m.get(1).map(|g| g.as_str().trim()).unwrap_or("");
        let is_public = vis_inner != "self";
        (is_public, trimmed[whole.end()..].trim_start())
    } else {
        (false, trimmed)
    }
}

fn collect_until_semi(masked_lines: &[&str], start_idx: usize, max_lines: usize) -> (usize, String) {
    let end = (start_idx + max_lines).min(masked_lines.len());
    let mut acc = String::new();
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;

    for (k, &line) in masked_lines.iter().enumerate().take(end).skip(start_idx) {
        acc.push_str(line);
        acc.push(' ');
        for ch in line.chars() {
            match ch {
                '(' => paren += 1,
                ')' => paren = (paren - 1).max(0),
                '[' => bracket += 1,
                ']' => bracket = (bracket - 1).max(0),
                '{' => brace += 1,
                '}' => brace = (brace - 1).max(0),
                ';' if paren == 0 && bracket == 0 && brace == 0 => return (k, acc),
                _ => {}
            }
        }
    }
    (start_idx, acc)
}

fn collect_rust_header(
    masked_lines: &[&str],
    start_idx: usize,
    max_lines: usize,
) -> (usize, Option<char>) {
    let end = (start_idx + max_lines).min(masked_lines.len());
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut angle = 0i32;
    let mut brace = 0i32;

    for (k, &line) in masked_lines.iter().enumerate().take(end).skip(start_idx) {
        let chars: Vec<char> = line.chars().collect();
        for ci in 0..chars.len() {
            let ch = chars[ci];
            let next = chars.get(ci + 1).copied();
            let prev = if ci > 0 { chars.get(ci - 1).copied() } else { None };
            match ch {
                '(' => paren += 1,
                ')' => paren = (paren - 1).max(0),
                '[' => bracket += 1,
                ']' => bracket = (bracket - 1).max(0),
                '<' if paren == 0 && bracket == 0 && next != Some('<') && next != Some('=') => {
                    angle += 1;
                }
                '>' if paren == 0
                    && bracket == 0
                    && prev != Some('-')
                    && prev != Some('=')
                    && next != Some('>') =>
                {
                    if angle > 0 {
                        angle -= 1;
                    }
                }
                '{' if paren == 0 && bracket == 0 && angle == 0 && brace == 0 => {
                    return (k, Some('{'));
                }
                '{' => brace += 1,
                '}' => brace = (brace - 1).max(0),
                ';' if paren == 0 && bracket == 0 && angle == 0 && brace == 0 => {
                    return (k, Some(';'));
                }
                _ => {}
            }
        }
    }
    (start_idx, None)
}

fn extract_use_tree_str(collected: &str) -> Option<String> {
    let trimmed = collected.trim();
    // Strip optional `pub(...)` and `use`
    let (_, after_vis) = parse_visibility(trimmed);
    let after_use = after_vis.strip_prefix("use")?.trim_start();
    let before_semi = after_use.split(';').next().unwrap_or(after_use).trim();
    if before_semi.is_empty() {
        None
    } else {
        Some(before_semi.to_string())
    }
}

fn expand_use_tree(prefix: &str, tree: &str, out: &mut Vec<String>) {
    let mut depth = 0i32;
    let mut start = 0usize;
    let mut parts = Vec::new();

    for (i, ch) in tree.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = (depth - 1).max(0),
            ',' if depth == 0 => {
                parts.push(&tree[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&tree[start..]);

    for raw_part in parts {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some(open_idx) = part.find('{') {
            if let Some(close_idx) = part.rfind('}') {
                let sub_prefix_raw = part[..open_idx].trim().trim_end_matches("::").trim();
                let clean_sub = collapse_path_ws(sub_prefix_raw);
                let next_prefix = join_use_path(prefix, &clean_sub);
                let inner = &part[open_idx + 1..close_idx];
                expand_use_tree(&next_prefix, inner, out);
                continue;
            }
        }

        // Leaf node: strip ` as Alias`
        let without_alias = split_as_alias(part);
        let clean_leaf = collapse_path_ws(without_alias);
        if clean_leaf.is_empty() {
            continue;
        }
        if clean_leaf == "self" {
            if !prefix.is_empty() {
                out.push(prefix.to_string());
            }
        } else {
            let full = join_use_path(prefix, &clean_leaf);
            if !full.is_empty() {
                out.push(full);
            }
        }
    }
}

fn split_as_alias(leaf: &str) -> &str {
    // Find ` as ` whitespace-bounded
    let tokens: Vec<&str> = leaf.split_whitespace().collect();
    if let Some(pos) = tokens.iter().position(|&t| t == "as") {
        // Reconstruct prefix before `as`
        let as_byte = leaf
            .match_indices("as")
            .find(|&(idx, _)| {
                let before_ok = idx == 0 || leaf[..idx].ends_with(char::is_whitespace);
                let after = &leaf[idx + 2..];
                let after_ok = after.is_empty() || after.starts_with(char::is_whitespace);
                before_ok && after_ok && pos > 0
            })
            .map(|(idx, _)| idx);
        if let Some(b) = as_byte {
            return leaf[..b].trim();
        }
    }
    leaf.trim()
}

fn collapse_path_ws(s: &str) -> String {
    s.split_whitespace().collect::<String>()
}

fn join_use_path(prefix: &str, leaf: &str) -> String {
    let p = prefix.trim().trim_end_matches("::");
    let l = leaf.trim().trim_start_matches("::");
    match (p.is_empty(), l.is_empty()) {
        (true, true) => String::new(),
        (true, false) => l.to_string(),
        (false, true) => p.to_string(),
        (false, false) => format!("{p}::{l}"),
    }
}

fn parse_impl_target(masked_hdr: &str) -> (String, String) {
    let mut s = masked_hdr.trim();
    if let Some(rest) = s.strip_prefix("unsafe") {
        if rest.starts_with(char::is_whitespace) {
            s = rest.trim_start();
        }
    }
    if let Some(rest) = s.strip_prefix("impl") {
        s = rest.trim_start();
    }

    // Strip leading generic parameter list `<...>` right after `impl`
    if s.starts_with('<') {
        s = skip_balanced_angles_prefix(s).trim_start();
    }

    // Strip trailing `where ...` at top level
    s = strip_top_level_where(s).trim();

    // Split at top-level ` for `
    if let Some((trait_part, type_part)) = split_top_level_for(s) {
        let trait_short = extract_short_type_ident(trait_part);
        let type_short = extract_short_type_ident(type_part);
        let sym_name = if trait_short.is_empty() {
            type_short.clone()
        } else {
            format!("{trait_short} for {type_short}")
        };
        (sym_name, type_short)
    } else {
        let type_short = extract_short_type_ident(s);
        (type_short.clone(), type_short)
    }
}

fn skip_balanced_angles_prefix(s: &str) -> &str {
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    for ci in 0..chars.len() {
        let (byte_pos, ch) = chars[ci];
        let prev = if ci > 0 { Some(chars[ci - 1].1) } else { None };
        match ch {
            '(' => paren += 1,
            ')' => paren = (paren - 1).max(0),
            '[' => bracket += 1,
            ']' => bracket = (bracket - 1).max(0),
            '<' if paren == 0 && bracket == 0 => angle += 1,
            '>' if paren == 0 && bracket == 0 && prev != Some('-') && prev != Some('=') => {
                angle -= 1;
                if angle == 0 {
                    return &s[byte_pos + ch.len_utf8()..];
                }
            }
            _ => {}
        }
    }
    s
}

fn strip_top_level_where(s: &str) -> &str {
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'(' => paren += 1,
            b')' => paren = (paren - 1).max(0),
            b'[' => bracket += 1,
            b']' => bracket = (bracket - 1).max(0),
            b'<' if paren == 0 && bracket == 0 => angle += 1,
            b'>' if paren == 0 && bracket == 0 => {
                if i == 0 || (bytes[i - 1] != b'-' && bytes[i - 1] != b'=') {
                    angle = (angle - 1).max(0);
                }
            }
            b'w' if angle == 0 && paren == 0 && bracket == 0 => {
                let prev_ok = i == 0 || bytes[i - 1].is_ascii_whitespace();
                if prev_ok && s[i..].starts_with("where") {
                    let after = &s[i + 5..];
                    if after.is_empty() || after.starts_with(char::is_whitespace) {
                        return &s[..i];
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    s
}

fn split_top_level_for(s: &str) -> Option<(&str, &str)> {
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'(' => paren += 1,
            b')' => paren = (paren - 1).max(0),
            b'[' => bracket += 1,
            b']' => bracket = (bracket - 1).max(0),
            b'<' if paren == 0 && bracket == 0 => angle += 1,
            b'>' if paren == 0 && bracket == 0 => {
                if i == 0 || (bytes[i - 1] != b'-' && bytes[i - 1] != b'=') {
                    angle = (angle - 1).max(0);
                }
            }
            b'f' if angle == 0 && paren == 0 && bracket == 0 => {
                let prev_ok = i > 0 && bytes[i - 1].is_ascii_whitespace();
                if prev_ok && s[i..].starts_with("for") {
                    let after = &s[i + 3..];
                    if after.starts_with(char::is_whitespace) {
                        return Some((s[..i].trim(), after.trim()));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn extract_short_type_ident(raw: &str) -> String {
    let mut s = raw.trim();
    s = s.trim_start_matches('!').trim();
    // Strip top-level `<...>` segments
    let mut without_angles = String::with_capacity(s.len());
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut prev = '\0';
    for ch in s.chars() {
        match ch {
            '(' => {
                paren += 1;
                if angle == 0 {
                    without_angles.push(ch);
                }
            }
            ')' => {
                paren = (paren - 1).max(0);
                if angle == 0 {
                    without_angles.push(ch);
                }
            }
            '<' if paren == 0 => angle += 1,
            '>' if paren == 0 && prev != '-' && prev != '=' => angle = (angle - 1).max(0),
            _ if angle == 0 => without_angles.push(ch),
            _ => {}
        }
        prev = ch;
    }

    let cleaned = without_angles.trim();
    // Take last `::` segment and extract valid identifier
    let last_seg = cleaned.rsplit("::").next().unwrap_or(cleaned).trim();
    let ident: String = last_seg
        .trim_start_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if ident.is_empty() {
        cleaned.to_string()
    } else {
        ident
    }
}

fn find_macro_rules_end(masked_lines: &[&str], start_idx: usize) -> usize {
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut brace = 0i32;
    let mut started = false;

    for (k, &line) in masked_lines.iter().enumerate().skip(start_idx) {
        let slice = if k == start_idx {
            // Start scanning delimiters after `macro_rules! name`
            let t = line.trim_start();
            if let Some(m) = re_macro_rules().find(t) {
                &t[m.end()..]
            } else {
                line
            }
        } else {
            line
        };
        for ch in slice.chars() {
            match ch {
                '(' => {
                    started = true;
                    paren += 1;
                }
                ')' => paren = (paren - 1).max(0),
                '[' => {
                    started = true;
                    bracket += 1;
                }
                ']' => bracket = (bracket - 1).max(0),
                '{' => {
                    started = true;
                    brace += 1;
                }
                '}' => brace = (brace - 1).max(0),
                _ => {}
            }
            if started && paren == 0 && bracket == 0 && brace == 0 {
                return k;
            }
        }
    }
    find_brace_block_end(masked_lines, start_idx)
}

fn has_macro_export(orig_lines: &[&str], def_idx: usize) -> bool {
    let mut k = def_idx;
    while k > 0 {
        k -= 1;
        let t = orig_lines[k].trim();
        if t.is_empty() {
            break;
        }
        if t.starts_with("#[") {
            if t.contains("macro_export") {
                return true;
            }
            continue;
        }
        if t.starts_with("///") || t.starts_with("//") {
            continue;
        }
        break;
    }
    false
}

fn update_braces_and_pop(mline: &str, brace_depth: &mut usize, scope_stack: &mut Vec<ScopeFrame>) {
    for ch in mline.chars() {
        if ch == '{' {
            *brace_depth += 1;
        } else if ch == '}' {
            *brace_depth = brace_depth.saturating_sub(1);
            while let Some(top) = scope_stack.last() {
                if *brace_depth < top.open_depth {
                    scope_stack.pop();
                } else {
                    break;
                }
            }
        }
    }
}

fn current_parent_name(stack: &[ScopeFrame]) -> Option<String> {
    stack
        .iter()
        .rev()
        .find(|s| !s.name.is_empty() && matches!(s.kind, ScopeKind::Module | ScopeKind::Trait | ScopeKind::Impl))
        .map(|s| s.name.clone())
}

fn item_parent_and_vis(stack: &[ScopeFrame], has_pub: bool) -> (Option<String>, bool) {
    match stack.last() {
        Some(f) if f.kind == ScopeKind::Trait => (Some(f.name.clone()), f.is_public),
        Some(f) if f.kind == ScopeKind::Impl => (Some(f.name.clone()), has_pub),
        _ => (current_parent_name(stack), has_pub),
    }
}

fn join_rust_scope(stack: &[ScopeFrame], name: &str) -> String {
    let mut parts: Vec<&str> = stack
        .iter()
        .filter(|s| {
            !s.name.is_empty()
                && matches!(
                    s.kind,
                    ScopeKind::Module | ScopeKind::Trait | ScopeKind::Impl
                )
        })
        .map(|s| s.name.as_str())
        .collect();
    parts.push(name);
    parts.join("::")
}

fn join_orig_lines(orig_lines: &[&str], start_idx: usize, end_idx: usize) -> String {
    let mut out = String::new();
    for (k, &line) in orig_lines
        .iter()
        .enumerate()
        .take(end_idx + 1)
        .skip(start_idx)
    {
        if k > start_idx {
            out.push(' ');
        }
        out.push_str(strip_line_comment(line).trim());
    }
    out
}

fn join_masked_up_to_brace(masked_lines: &[&str], start_idx: usize, hdr_end: usize) -> String {
    let mut out = String::new();
    for (k, &line) in masked_lines
        .iter()
        .enumerate()
        .take(hdr_end + 1)
        .skip(start_idx)
    {
        if k > start_idx {
            out.push(' ');
        }
        if k == hdr_end {
            out.push_str(line.split('{').next().unwrap_or(line).trim());
        } else {
            out.push_str(line.trim());
        }
    }
    out
}

fn build_signature_orig(
    orig_lines: &[&str],
    masked_lines: &[&str],
    start_idx: usize,
    end_idx: usize,
    term: Option<char>,
) -> String {
    let mut out = String::new();
    for k in start_idx..=end_idx {
        if k > start_idx {
            out.push(' ');
        }
        let orig = orig_lines.get(k).copied().unwrap_or("");
        let stripped = strip_line_comment(orig);
        if k == end_idx && term == Some('{') {
            let mline = masked_lines.get(k).copied().unwrap_or("");
            if let Some(bi) = body_brace_byte_idx(mline) {
                let cut = slice_safe_bytes(stripped, bi);
                out.push_str(cut.trim());
            } else {
                out.push_str(stripped.split('{').next().unwrap_or(stripped).trim());
            }
        } else {
            out.push_str(stripped.trim());
        }
    }
    out
}

fn body_brace_byte_idx(mline: &str) -> Option<usize> {
    let mut paren = 0i32;
    let mut bracket = 0i32;
    let mut angle = 0i32;
    let chars: Vec<(usize, char)> = mline.char_indices().collect();
    for ci in 0..chars.len() {
        let (bi, ch) = chars[ci];
        let next = chars.get(ci + 1).map(|x| x.1);
        let prev = if ci > 0 { chars.get(ci - 1).map(|x| x.1) } else { None };
        match ch {
            '(' => paren += 1,
            ')' => paren = (paren - 1).max(0),
            '[' => bracket += 1,
            ']' => bracket = (bracket - 1).max(0),
            '<' if paren == 0 && bracket == 0 && next != Some('<') && next != Some('=') => {
                angle += 1;
            }
            '>' if paren == 0
                && bracket == 0
                && prev != Some('-')
                && prev != Some('=')
                && next != Some('>') =>
            {
                angle = (angle - 1).max(0);
            }
            '{' if paren == 0 && bracket == 0 && angle == 0 => return Some(bi),
            _ => {}
        }
    }
    mline.find('{')
}

fn slice_safe_bytes(s: &str, mut byte_idx: usize) -> &str {
    if byte_idx >= s.len() {
        return s;
    }
    while byte_idx > 0 && !s.is_char_boundary(byte_idx) {
        byte_idx -= 1;
    }
    &s[..byte_idx]
}

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rust_items_scopes_and_imports() {
        let src = r#"//! Module overview doc.

use std::collections::{HashMap, HashSet};
use crate::model::{
    self,
    FileRecord,
    sub::{A, B as AliasB},
};
pub mod submod;

pub const MAX_ITEMS: usize = 64;
static mut COUNTER: u32 = 0;
pub type IdMap = HashMap<u64, String>;

/// A documented struct.
#[derive(Debug, Clone)]
pub struct Engine<T> {
    data: Vec<T>,
}

pub(crate) enum State {
    Idle,
    Running,
}

pub trait Runner {
    fn step(&mut self);
}

impl<T: Clone> Engine<T> {
    /// Creates a new engine.
    #[inline]
    pub fn new(cap: usize) -> Self {
        Self { data: Vec::with_capacity(cap) }
    }

    fn helper(&self) -> usize {
        self.data.len()
    }
}

impl<T: Clone> Runner for Engine<T> {
    fn step(&mut self) {}
}

pub async unsafe extern "C" fn ffi_entry(buf: [u8; 4]) -> i32 {
    0
}

#[macro_export]
macro_rules! make_vec {
    ($($x:expr),*) => {
        vec![$($x),*]
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_works() {
        let _e: Engine<u8> = Engine::new(1);
    }
}

fn main() {}
"#;
        let out = parse_rust("src/engine.rs", src);
        assert!(out.is_entry_point);
        assert_eq!(out.module_doc.as_deref(), Some("Module overview doc."));

        let targets: Vec<&str> = out.imports.iter().map(|i| i.raw_target.as_str()).collect();
        assert!(targets.contains(&"std::collections::HashMap"));
        assert!(targets.contains(&"std::collections::HashSet"));
        assert!(targets.contains(&"crate::model"));
        assert!(targets.contains(&"crate::model::FileRecord"));
        assert!(targets.contains(&"crate::model::sub::A"));
        assert!(targets.contains(&"crate::model::sub::B"));
        assert!(targets.contains(&"submod"));

        let engine = out
            .symbols
            .iter()
            .find(|s| s.name == "Engine" && s.kind == SymbolKind::Struct)
            .expect("Engine struct");
        assert!(engine.is_public);
        assert_eq!(engine.doc.as_deref(), Some("A documented struct."));

        let state = out
            .symbols
            .iter()
            .find(|s| s.name == "State" && s.kind == SymbolKind::Enum)
            .expect("State enum");
        assert!(state.is_public);

        let new_fn = out
            .symbols
            .iter()
            .find(|s| s.name == "new" && s.kind == SymbolKind::Method)
            .expect("Engine::new");
        assert_eq!(new_fn.parent.as_deref(), Some("Engine"));
        assert_eq!(new_fn.qualified_name, "Engine::new");
        assert!(new_fn.is_public);
        assert_eq!(new_fn.doc.as_deref(), Some("Creates a new engine."));

        let helper = out
            .symbols
            .iter()
            .find(|s| s.name == "helper")
            .expect("Engine::helper");
        assert_eq!(helper.kind, SymbolKind::Method);
        assert!(!helper.is_public);

        let step_trait = out
            .symbols
            .iter()
            .find(|s| s.name == "step" && s.parent.as_deref() == Some("Runner"))
            .expect("Runner::step");
        assert!(step_trait.is_public);

        let step_impl = out
            .symbols
            .iter()
            .find(|s| s.name == "step" && s.parent.as_deref() == Some("Engine"))
            .expect("Engine::step");
        assert_eq!(step_impl.qualified_name, "Engine::step");

        let ffi = out
            .symbols
            .iter()
            .find(|s| s.name == "ffi_entry")
            .expect("ffi_entry");
        assert_eq!(ffi.kind, SymbolKind::Function);
        assert!(ffi.is_public);

        let mac = out
            .symbols
            .iter()
            .find(|s| s.name == "make_vec")
            .expect("make_vec");
        assert_eq!(mac.kind, SymbolKind::Macro);
        assert!(mac.is_public);

        let tests_mod = out
            .symbols
            .iter()
            .find(|s| s.name == "tests" && s.kind == SymbolKind::Module)
            .expect("tests mod");
        assert!(!tests_mod.is_public);

        let it_works = out
            .symbols
            .iter()
            .find(|s| s.name == "it_works")
            .expect("tests::it_works");
        assert_eq!(it_works.parent.as_deref(), Some("tests"));
        assert_eq!(it_works.qualified_name, "tests::it_works");
    }

    #[test]
    fn handles_const_fn_anon_const_and_complex_impl() {
        let src = r#"
const _: () = {
    fn hidden() {}
};

pub const fn add_one(x: usize) -> usize { x + 1 }

impl<'a, F: Fn(i32) -> i32> From<F> for crate::wrap::Wrapper<'a, F> /* комментарий */ {
    fn from(f: F) -> Self {
        todo!()
    }
}
"#;
        let out = parse_rust("src/wrap.rs", src);
        assert!(!out.symbols.iter().any(|s| s.name == "_"));
        let add_one = out
            .symbols
            .iter()
            .find(|s| s.name == "add_one")
            .expect("add_one");
        assert_eq!(add_one.kind, SymbolKind::Function);
        assert!(add_one.is_public);

        let from_fn = out
            .symbols
            .iter()
            .find(|s| s.name == "from")
            .expect("Wrapper::from");
        assert_eq!(from_fn.kind, SymbolKind::Method);
        assert_eq!(from_fn.parent.as_deref(), Some("Wrapper"));
        assert_eq!(from_fn.qualified_name, "Wrapper::from");
    }
}
