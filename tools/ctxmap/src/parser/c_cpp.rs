use std::sync::OnceLock;

use regex::Regex;

use crate::model::{Language, ParseOutput, ParsedImport, ParsedSymbol, SymbolKind};

use super::{
    clean_signature, extract_doc_comment, extract_module_doc, extract_refs, find_brace_block_end,
    is_entry_point_path, mask_strings_and_comments, CommentStyle,
};

const CPP_KEYWORDS: &[&str] = &[
    "alignas",
    "alignof",
    "and",
    "and_eq",
    "asm",
    "auto",
    "bitand",
    "bitor",
    "bool",
    "break",
    "case",
    "catch",
    "char",
    "char8_t",
    "char16_t",
    "char32_t",
    "class",
    "compl",
    "concept",
    "const",
    "consteval",
    "constexpr",
    "constinit",
    "const_cast",
    "continue",
    "co_await",
    "co_return",
    "co_yield",
    "decltype",
    "default",
    "delete",
    "do",
    "double",
    "dynamic_cast",
    "else",
    "enum",
    "explicit",
    "export",
    "extern",
    "false",
    "float",
    "for",
    "friend",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "mutable",
    "namespace",
    "new",
    "noexcept",
    "not",
    "not_eq",
    "nullptr",
    "operator",
    "or",
    "or_eq",
    "private",
    "protected",
    "public",
    "register",
    "reinterpret_cast",
    "requires",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "static_assert",
    "static_cast",
    "struct",
    "switch",
    "template",
    "this",
    "thread_local",
    "throw",
    "true",
    "try",
    "typedef",
    "typeid",
    "typename",
    "union",
    "unsigned",
    "using",
    "virtual",
    "void",
    "volatile",
    "wchar_t",
    "while",
    "xor",
    "xor_eq",
    "override",
    "final",
    "import",
    "module",
    "NULL",
    "nullptr_t",
    "size_t",
    "ssize_t",
    "ptrdiff_t",
    "int8_t",
    "int16_t",
    "int32_t",
    "int64_t",
    "uint8_t",
    "uint16_t",
    "uint32_t",
    "uint64_t",
    "intptr_t",
    "uintptr_t",
    "defined",
    "include",
    "define",
    "ifdef",
    "ifndef",
    "endif",
    "elif",
    "pragma",
    "undef",
    "error",
    "warning",
];

fn re_masked_include() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*#\s*include(?:_next)?\b").expect("valid include mask regex"))
}

fn re_orig_include() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"#\s*include(?:_next)?\s*(?:"([^"]+)"|<([^>]+)>)"#)
            .expect("valid orig include regex")
    })
}

fn re_masked_define() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*#\s*define\s+([A-Za-z_][A-Za-z0-9_]*)(\()?")
            .expect("valid define regex")
    })
}

fn re_access_spec() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(public|protected|private)\s*:(.*)$").expect("valid access spec regex")
    })
}

fn re_namespace_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:inline\s+)?namespace(?:\s+([A-Za-z_][A-Za-z0-9_]*(?:\s*::\s*(?:inline\s+)?[A-Za-z_][A-Za-z0-9_]*)*))?\s*(?:\{|$)",
        )
        .expect("valid namespace regex")
    })
}

fn re_using_alias() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^using\s+([A-Za-z_][A-Za-z0-9_]*)\s*=").expect("valid using alias regex")
    })
}

fn re_typedef_tag() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^typedef\s+(struct|enum|union)\b(?:\s+([A-Za-z_][A-Za-z0-9_]*))?\s*(.*)$")
            .expect("valid typedef tag regex")
    })
}

fn re_typedef_fnptr() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^typedef\b.*\(\s*(?:[A-Za-z_][A-Za-z0-9_]*\s+)?\*\s*([A-Za-z_][A-Za-z0-9_]*)\s*\)\s*\(",
        )
        .expect("valid typedef fnptr regex")
    })
}

fn re_typedef_simple() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^typedef\b.*?\b([A-Za-z_][A-Za-z0-9_]*)\s*(?:\[[^\]]*\]\s*)*;")
            .expect("valid typedef simple regex")
    })
}

fn re_type_kw() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(class|struct|enum(?:\s+(?:class|struct))?|union)\b")
            .expect("valid type keyword regex")
    })
}

fn re_extern_block() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"^extern(?:\s+(?:"[^"]*"|\s+))?\s*\{"#).expect("valid extern block regex")
    })
}

fn re_template_head() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^template\s*<").expect("valid template head regex"))
}

fn re_operator_suffix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\boperator\s*(\(\s*\)|\[\s*\]|->\*?|<<=?|>>=?|<=>|<=|>=|==|!=|\+=|-=|\*=|/=|%=|\^=|&=|\|=|\+\+|--|&&|\|\||[+\-*/%^&|~!=<>,]|new(?:\s*\[\s*\])?|delete(?:\s*\[\s*\])?|[A-Za-z_][A-Za-z0-9_:]*(?:\s*[*&])?)\s*$",
        )
        .expect("valid operator regex")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeKind {
    Namespace,
    AnonNamespace,
    Class,
    Struct,
    Enum,
    Function,
    Opaque,
}

#[derive(Debug, Clone)]
struct ScopeFrame {
    kind: ScopeKind,
    name: String,
    open_depth: usize,
    access_public: bool,
}

pub fn parse_c_cpp(rel_path: &str, content: &str, lang: Language) -> ParseOutput {
    let orig_lines: Vec<&str> = content.lines().collect();
    let masked = mask_strings_and_comments(content, CommentStyle::CStyle);
    let masked_lines: Vec<&str> = masked.lines().collect();
    let line_count = orig_lines.len() as u32;

    let module_doc = extract_module_doc(&orig_lines, &["///", "//!", "/*!", "/**", "//"]);
    let mut symbols: Vec<ParsedSymbol> = Vec::new();
    let mut imports: Vec<ParsedImport> = Vec::new();
    let mut is_entry_point = is_entry_point_path(rel_path, lang);

    let mut scope_stack: Vec<ScopeFrame> = Vec::new();
    let mut brace_depth: usize = 0;
    let mut pending_template: Option<(usize, String)> = None;

    let n = masked_lines.len();
    let mut idx = 0usize;

    while idx < n {
        let mline = masked_lines[idx];
        let trimmed = mline.trim();

        if trimmed.is_empty() {
            idx += 1;
            continue;
        }

        // Preprocessor directives
        if trimmed.starts_with('#') {
            if re_masked_include().is_match(mline) {
                if let Some(orig) = orig_lines.get(idx) {
                    if let Some(caps) = re_orig_include().captures(orig) {
                        let target = caps
                            .get(1)
                            .or_else(|| caps.get(2))
                            .map(|m| m.as_str().trim().to_string())
                            .unwrap_or_default();
                        if !target.is_empty() {
                            imports.push(ParsedImport {
                                raw_target: target,
                                line: (idx + 1) as u32,
                            });
                        }
                    }
                }
                idx += 1;
                continue;
            }

            if let Some(caps) = re_masked_define().captures(mline) {
                let macro_name = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let is_fn_like = caps.get(2).is_some();
                let end_idx = consume_backslash_continuation(&orig_lines, idx);

                if should_keep_macro(macro_name, is_fn_like, &orig_lines, &masked_lines, idx, end_idx)
                {
                    let raw_sig = join_orig_lines(&orig_lines, idx, end_idx);
                    let doc =
                        extract_doc_comment(&orig_lines, idx, &["///", "//!", "/*!", "/**", "//"]);
                    symbols.push(ParsedSymbol {
                        name: macro_name.to_string(),
                        qualified_name: macro_name.to_string(),
                        kind: SymbolKind::Macro,
                        parent: None,
                        signature: clean_signature(&raw_sig, 200),
                        doc,
                        start_line: (idx + 1) as u32,
                        end_line: (end_idx + 1) as u32,
                        is_public: true,
                    });
                }
                // Do not adjust brace_depth on #define macro bodies (may contain partial blocks).
                pending_template = None;
                idx = end_idx + 1;
                continue;
            }

            let end_idx = consume_backslash_continuation(&orig_lines, idx);
            pending_template = None;
            idx = end_idx + 1;
            continue;
        }

        // If line begins with closing brace(s), update braces and pop closed scopes first.
        if trimmed.starts_with('}') {
            pending_template = None;
            update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
            idx += 1;
            continue;
        }

        // Handle access specifiers inside Class / Struct
        let mut active_trimmed = trimmed;
        if matches!(
            scope_stack.last().map(|s| s.kind),
            Some(ScopeKind::Class | ScopeKind::Struct)
        ) {
            if let Some(caps) = re_access_spec().captures(trimmed) {
                let spec = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let after = caps.get(2).map(|m| m.as_str()).unwrap_or("").trim();
                if let Some(top) = scope_stack.last_mut() {
                    top.access_public = spec == "public";
                }
                if after.is_empty() {
                    update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
                    idx += 1;
                    continue;
                }
                active_trimmed = after;
            }
        }

        // Skip everything inside Function, Enum, or Opaque scopes except brace tracking
        if scope_stack
            .iter()
            .any(|s| matches!(s.kind, ScopeKind::Function | ScopeKind::Enum | ScopeKind::Opaque))
        {
            pending_template = None;
            update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
            idx += 1;
            continue;
        }

        // Template prefix tracking
        if re_template_head().is_match(active_trimmed) {
            if let Some((tmpl_end_idx, rest_trimmed)) = collect_template_prefix(&masked_lines, idx)
            {
                let tmpl_orig = join_orig_lines(&orig_lines, idx, tmpl_end_idx);
                if rest_trimmed.is_empty() {
                    // Only save pending_template if template<...> didn't open braces
                    if count_net_braces(&masked_lines, idx, tmpl_end_idx) == 0 {
                        pending_template = Some((idx, tmpl_orig));
                        idx = tmpl_end_idx + 1;
                        continue;
                    }
                } else {
                    // Template and declaration on the same ending line: parse declaration from rest!
                    let prefix_only = if idx == tmpl_end_idx {
                        let orig_line = orig_lines.get(idx).copied().unwrap_or("");
                        let cut = find_template_end_byte_pos(mline).unwrap_or(orig_line.len());
                        slice_safe_bytes(orig_line, cut).to_string()
                    } else {
                        tmpl_orig
                    };
                    pending_template = Some((idx, prefix_only));
                    if let Some(handled_end) = try_parse_line_after_template(
                        tmpl_end_idx,
                        &rest_trimmed,
                        &orig_lines,
                        &masked_lines,
                        &mut scope_stack,
                        &mut brace_depth,
                        &mut symbols,
                        &mut is_entry_point,
                        &mut pending_template,
                    ) {
                        idx = handled_end + 1;
                        continue;
                    }
                    pending_template = None;
                    for k in idx..=tmpl_end_idx {
                        update_braces_and_pop(masked_lines[k], &mut brace_depth, &mut scope_stack);
                    }
                    idx = tmpl_end_idx + 1;
                    continue;
                }
            }
        }

        // Try parsing normal declaration starting at `idx`
        if let Some(next_idx) = try_parse_declaration(
            idx,
            active_trimmed,
            &orig_lines,
            &masked_lines,
            &mut scope_stack,
            &mut brace_depth,
            &mut symbols,
            &mut is_entry_point,
            &mut pending_template,
        ) {
            idx = next_idx;
            continue;
        }

        // Unrecognized statement/line: clear pending_template unless this was just an attribute line
        if !active_trimmed.starts_with("[[") && !active_trimmed.starts_with("__declspec") {
            pending_template = None;
        }
        update_braces_and_pop(mline, &mut brace_depth, &mut scope_stack);
        idx += 1;
    }

    let refs = extract_refs(&masked_lines, &symbols, CPP_KEYWORDS);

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

#[allow(clippy::too_many_arguments)]
fn try_parse_line_after_template(
    line_idx: usize,
    rest_trimmed: &str,
    orig_lines: &[&str],
    masked_lines: &[&str],
    scope_stack: &mut Vec<ScopeFrame>,
    brace_depth: &mut usize,
    symbols: &mut Vec<ParsedSymbol>,
    is_entry_point: &mut bool,
    pending_template: &mut Option<(usize, String)>,
) -> Option<usize> {
    // Only handle if template lines before `line_idx` had 0 net braces
    if let Some((tmpl_start, _)) = pending_template.as_ref() {
        for k in *tmpl_start..line_idx {
            update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
        }
    }
    let next = try_parse_declaration(
        line_idx,
        rest_trimmed,
        orig_lines,
        masked_lines,
        scope_stack,
        brace_depth,
        symbols,
        is_entry_point,
        pending_template,
    )?;
    Some(next.saturating_sub(1))
}

#[allow(clippy::too_many_arguments)]
fn try_parse_declaration(
    idx: usize,
    trimmed_start: &str,
    orig_lines: &[&str],
    masked_lines: &[&str],
    scope_stack: &mut Vec<ScopeFrame>,
    brace_depth: &mut usize,
    symbols: &mut Vec<ParsedSymbol>,
    is_entry_point: &mut bool,
    pending_template: &mut Option<(usize, String)>,
) -> Option<usize> {
    // 1. extern "C" { ... } linkage block (not a function!)
    if re_extern_block().is_match(trimmed_start) {
        *pending_template = None;
        update_braces_and_pop(masked_lines[idx], brace_depth, scope_stack);
        return Some(idx + 1);
    }

    // 2. namespace
    if let Some(caps) = re_namespace_head().captures(trimmed_start) {
        // Make sure it's not `namespace A = B;`
        if !trimmed_start.contains('=') {
            *pending_template = None;
            let raw_ns = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let ns_name = normalize_namespace_name(raw_ns);
            let (hdr_end, term) = find_header_end_brace_or_semi(masked_lines, idx, 4);
            if term == Some('{') {
                let end_idx = find_brace_block_end(masked_lines, hdr_end);
                if ns_name.is_empty() {
                    let depth_before = *brace_depth;
                    for k in idx..=hdr_end {
                        update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
                    }
                    if end_idx > hdr_end && *brace_depth > depth_before {
                        scope_stack.push(ScopeFrame {
                            kind: ScopeKind::AnonNamespace,
                            name: String::new(),
                            open_depth: *brace_depth,
                            access_public: false,
                        });
                    }
                    return Some(hdr_end + 1);
                } else {
                    let parent = current_parent_name(scope_stack);
                    let qualified_name = join_cpp_scope(scope_stack, &ns_name);
                    let is_public = !in_anon_namespace(scope_stack) && current_access_public(scope_stack);
                    let doc =
                        extract_doc_comment(orig_lines, idx, &["///", "//!", "/*!", "/**", "//"]);
                    let raw_sig = build_signature_orig(orig_lines, masked_lines, idx, hdr_end, term);
                    symbols.push(ParsedSymbol {
                        name: ns_name.clone(),
                        qualified_name,
                        kind: SymbolKind::Namespace,
                        parent,
                        signature: clean_signature(&raw_sig, 180),
                        doc,
                        start_line: (idx + 1) as u32,
                        end_line: (end_idx + 1) as u32,
                        is_public,
                    });

                    let depth_before = *brace_depth;
                    for k in idx..=hdr_end {
                        update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
                    }
                    if end_idx > hdr_end && *brace_depth > depth_before {
                        scope_stack.push(ScopeFrame {
                            kind: ScopeKind::Namespace,
                            name: ns_name,
                            open_depth: *brace_depth,
                            access_public: true,
                        });
                    }
                    return Some(hdr_end + 1);
                }
            }
        }
    }

    // 3. `using Alias = ...;`
    if let Some(caps) = re_using_alias().captures(trimmed_start) {
        let alias = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        if !alias.is_empty() {
            let (def_start, tmpl_prefix) = pending_template
                .take()
                .unwrap_or_else(|| (idx, String::new()));
            let (end_idx, _) = find_statement_semi(masked_lines, idx, 6);
            let parent = current_parent_name(scope_stack);
            let qualified_name = join_cpp_scope(scope_stack, alias);
            let is_public = !in_anon_namespace(scope_stack) && current_access_public(scope_stack);
            let doc =
                extract_doc_comment(orig_lines, def_start, &["///", "//!", "/*!", "/**", "//"]);
            let body_orig = join_orig_lines(orig_lines, idx, end_idx);
            let raw_sig = combine_template_sig(&tmpl_prefix, &body_orig);
            symbols.push(ParsedSymbol {
                name: alias.to_string(),
                qualified_name,
                kind: SymbolKind::TypeAlias,
                parent,
                signature: clean_signature(&raw_sig, 200),
                doc,
                start_line: (def_start + 1) as u32,
                end_line: (end_idx + 1) as u32,
                is_public,
            });
            for k in idx..=end_idx {
                update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
            }
            return Some(end_idx + 1);
        }
    }
    if trimmed_start.starts_with("using ") || trimmed_start.starts_with("using\t") {
        *pending_template = None;
        let (end_idx, _) = find_statement_semi(masked_lines, idx, 4);
        for k in idx..=end_idx {
            update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
        }
        return Some(end_idx + 1);
    }

    // 4. `typedef struct/enum/union [Tag] { ... } Alias;` OR `typedef ... Alias;`
    if trimmed_start.starts_with("typedef ") || trimmed_start.starts_with("typedef\t") {
        *pending_template = None;
        if let Some(caps) = re_typedef_tag().captures(trimmed_start) {
            let kw = caps.get(1).map(|m| m.as_str()).unwrap_or("struct");
            let tag = caps.get(2).map(|m| m.as_str().to_string());
            let after_tag = caps.get(3).map(|m| m.as_str()).unwrap_or("");
            // Check if `{` comes before `;` and there is no `=` or `(` before `{`
            let (hdr_end, term) = find_header_end_brace_or_semi(masked_lines, idx, 4);
            let before_brace_clean = !after_tag.contains('(') && !after_tag.contains('=');
            if term == Some('{') && before_brace_clean {
                let block_end = find_brace_block_end(masked_lines, hdr_end);
                let (stmt_end, alias) = extract_typedef_trailing_alias(masked_lines, block_end);
                let sym_kind = match kw {
                    "enum" => SymbolKind::Enum,
                    _ => SymbolKind::Struct,
                };
                let parent = current_parent_name(scope_stack);
                let is_public =
                    !in_anon_namespace(scope_stack) && current_access_public(scope_stack);
                let doc =
                    extract_doc_comment(orig_lines, idx, &["///", "//!", "/*!", "/**", "//"]);

                if let Some(tag_name) = tag {
                    let qname = join_cpp_scope(scope_stack, &tag_name);
                    let raw_sig = build_signature_orig(orig_lines, masked_lines, idx, hdr_end, term);
                    symbols.push(ParsedSymbol {
                        name: tag_name.clone(),
                        qualified_name: qname,
                        kind: sym_kind,
                        parent: parent.clone(),
                        signature: clean_signature(&raw_sig, 200),
                        doc: doc.clone(),
                        start_line: (idx + 1) as u32,
                        end_line: (stmt_end + 1) as u32,
                        is_public,
                    });
                    if let Some(alias_name) = alias {
                        if alias_name != tag_name {
                            let aq = join_cpp_scope(scope_stack, &alias_name);
                            let asig = join_orig_lines(orig_lines, block_end, stmt_end);
                            symbols.push(ParsedSymbol {
                                name: alias_name,
                                qualified_name: aq,
                                kind: SymbolKind::TypeAlias,
                                parent,
                                signature: clean_signature(&asig, 200),
                                doc: None,
                                start_line: (block_end + 1) as u32,
                                end_line: (stmt_end + 1) as u32,
                                is_public,
                            });
                        }
                    }
                } else if let Some(alias_name) = alias {
                    let qname = join_cpp_scope(scope_stack, &alias_name);
                    let raw_sig = format!("typedef {kw} {alias_name}");
                    symbols.push(ParsedSymbol {
                        name: alias_name,
                        qualified_name: qname,
                        kind: sym_kind,
                        parent,
                        signature: raw_sig,
                        doc,
                        start_line: (idx + 1) as u32,
                        end_line: (stmt_end + 1) as u32,
                        is_public,
                    });
                }

                // Do not inspect inside `typedef struct/enum` unless it's a C struct/union?
                // C typedef struct only contains fields (rarely C++ methods); push Opaque so braces track safely.
                let depth_before = *brace_depth;
                for k in idx..=hdr_end {
                    update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
                }
                if block_end > hdr_end && *brace_depth > depth_before {
                    scope_stack.push(ScopeFrame {
                        kind: ScopeKind::Opaque,
                        name: String::new(),
                        open_depth: *brace_depth,
                        access_public: is_public,
                    });
                }
                return Some(hdr_end + 1);
            }
        }

        // Plain `typedef ... Alias;`
        let (end_idx, combined_masked) = find_statement_semi(masked_lines, idx, 6);
        let collapsed = collapse_ws(&combined_masked);
        let alias = re_typedef_fnptr()
            .captures(&collapsed)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .or_else(|| {
                re_typedef_simple()
                    .captures(&collapsed)
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string())
            });
        if let Some(alias_name) = alias {
            if !is_cpp_keyword(&alias_name) {
                let parent = current_parent_name(scope_stack);
                let qname = join_cpp_scope(scope_stack, &alias_name);
                let is_public =
                    !in_anon_namespace(scope_stack) && current_access_public(scope_stack);
                let doc =
                    extract_doc_comment(orig_lines, idx, &["///", "//!", "/*!", "/**", "//"]);
                let raw_sig = join_orig_lines(orig_lines, idx, end_idx);
                symbols.push(ParsedSymbol {
                    name: alias_name,
                    qualified_name: qname,
                    kind: SymbolKind::TypeAlias,
                    parent,
                    signature: clean_signature(&raw_sig, 200),
                    doc,
                    start_line: (idx + 1) as u32,
                    end_line: (end_idx + 1) as u32,
                    is_public,
                });
            }
        }
        for k in idx..=end_idx {
            update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
        }
        return Some(end_idx + 1);
    }

    // 5. `class` / `struct` / `enum [class|struct]` / `union` definitions
    let stripped_attr = strip_leading_attributes(trimmed_start);
    if let Some(caps) = re_type_kw().captures(stripped_attr) {
        let kw = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let (hdr_end, term) = find_header_end_brace_or_semi(masked_lines, idx, 8);
        if term == Some('{') {
            let masked_hdr = join_masked_up_to_brace(masked_lines, idx, hdr_end, trimmed_start);
            if let Some(type_name) = parse_type_decl_name(&masked_hdr) {
                let (def_start, tmpl_prefix) = pending_template
                    .take()
                    .unwrap_or_else(|| (idx, String::new()));
                let end_idx = find_brace_block_end(masked_lines, hdr_end);
                let (sym_kind, scope_kind, default_public) = if kw.starts_with("enum") {
                    (SymbolKind::Enum, ScopeKind::Enum, true)
                } else if kw == "class" {
                    (SymbolKind::Class, ScopeKind::Class, false)
                } else {
                    (SymbolKind::Struct, ScopeKind::Struct, true)
                };

                let parent = current_parent_name(scope_stack);
                let qualified_name = join_cpp_scope(scope_stack, &type_name);
                let is_public =
                    !in_anon_namespace(scope_stack) && current_access_public(scope_stack);
                let doc = extract_doc_comment(
                    orig_lines,
                    def_start,
                    &["///", "//!", "/*!", "/**", "//"],
                );
                let body_orig = build_signature_orig(orig_lines, masked_lines, idx, hdr_end, term);
                let raw_sig = combine_template_sig(&tmpl_prefix, &body_orig);

                symbols.push(ParsedSymbol {
                    name: type_name.clone(),
                    qualified_name,
                    kind: sym_kind,
                    parent,
                    signature: clean_signature(&raw_sig, 200),
                    doc,
                    start_line: (def_start + 1) as u32,
                    end_line: (end_idx + 1) as u32,
                    is_public,
                });

                let depth_before = *brace_depth;
                for k in idx..=hdr_end {
                    update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
                }
                if end_idx > hdr_end && *brace_depth > depth_before {
                    scope_stack.push(ScopeFrame {
                        kind: scope_kind,
                        name: type_name,
                        open_depth: *brace_depth,
                        access_public: default_public,
                    });
                }
                return Some(hdr_end + 1);
            }
        } else if term == Some(';') {
            // Check if forward declaration like `class Foo;` vs `struct Foo bar(int x);`
            let masked_stmt = join_masked_lines(masked_lines, idx, hdr_end);
            if !masked_stmt.contains('(') {
                *pending_template = None;
                for k in idx..=hdr_end {
                    update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
                }
                return Some(hdr_end + 1);
            }
            // Otherwise `struct Node* make_node(int x);` -> fall through to callable parsing!
        }
    }

    // 6. Functions, methods, constructors, destructors, operators
    if should_skip_callable_start(trimmed_start) {
        *pending_template = None;
        return None;
    }

    if let Some(parsed_fn) =
        try_parse_callable(idx, trimmed_start, masked_lines, scope_stack)
    {
        let (def_start, tmpl_prefix) = pending_template
            .take()
            .unwrap_or_else(|| (idx, String::new()));

        let end_idx = if parsed_fn.is_definition {
            find_brace_block_end(masked_lines, parsed_fn.body_open_line)
        } else {
            parsed_fn.header_end_line
        };

        let enclosing_class = current_class_name(scope_stack);
        let (sym_kind, parent, qualified_name) = if let Some(cls) = enclosing_class {
            (
                SymbolKind::Method,
                Some(cls.to_string()),
                join_cpp_scope(scope_stack, &parsed_fn.name),
            )
        } else if let Some(ref ool_qual) = parsed_fn.out_of_line_qual {
            let parent_short = ool_qual.rsplit("::").next().unwrap_or(ool_qual).to_string();
            let full_local = format!("{ool_qual}::{}", parsed_fn.name);
            (
                SymbolKind::Method,
                Some(parent_short),
                join_cpp_scope(scope_stack, &full_local),
            )
        } else {
            (
                SymbolKind::Function,
                current_parent_name(scope_stack),
                join_cpp_scope(scope_stack, &parsed_fn.name),
            )
        };

        let is_public = if in_anon_namespace(scope_stack) {
            false
        } else if enclosing_class.is_some() {
            current_access_public(scope_stack)
        } else {
            !parsed_fn.is_static
        };

        if sym_kind == SymbolKind::Function
            && matches!(
                parsed_fn.name.as_str(),
                "main" | "wmain" | "WinMain" | "wWinMain" | "DllMain"
            )
        {
            *is_entry_point = true;
        }

        let doc = extract_doc_comment(
            orig_lines,
            def_start,
            &["///", "//!", "/*!", "/**", "//"],
        );

        let term = if parsed_fn.is_definition {
            Some('{')
        } else {
            Some(';')
        };
        let sig_end = if parsed_fn.is_definition {
            parsed_fn.body_open_line
        } else {
            parsed_fn.header_end_line
        };
        let body_orig = build_signature_orig(orig_lines, masked_lines, idx, sig_end, term);
        let raw_sig = combine_template_sig(&tmpl_prefix, &body_orig);

        symbols.push(ParsedSymbol {
            name: parsed_fn.name,
            qualified_name,
            kind: sym_kind,
            parent,
            signature: clean_signature(&raw_sig, 220),
            doc,
            start_line: (def_start + 1) as u32,
            end_line: (end_idx + 1) as u32,
            is_public,
        });

        if parsed_fn.is_definition {
            let depth_before = *brace_depth;
            for k in idx..=parsed_fn.body_open_line {
                update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
            }
            if end_idx > parsed_fn.body_open_line && *brace_depth > depth_before {
                scope_stack.push(ScopeFrame {
                    kind: ScopeKind::Function,
                    name: String::new(),
                    open_depth: *brace_depth,
                    access_public: false,
                });
            }
            return Some(parsed_fn.body_open_line + 1);
        } else {
            for k in idx..=parsed_fn.header_end_line {
                update_braces_and_pop(masked_lines[k], brace_depth, scope_stack);
            }
            return Some(parsed_fn.header_end_line + 1);
        }
    }

    None
}

struct ParsedCallable {
    name: String,
    out_of_line_qual: Option<String>,
    is_static: bool,
    is_definition: bool,
    header_end_line: usize,
    body_open_line: usize,
}

fn should_skip_callable_start(trimmed: &str) -> bool {
    let first_word = trimmed
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    matches!(
        first_word,
        "if" | "else"
            | "for"
            | "while"
            | "switch"
            | "case"
            | "default"
            | "catch"
            | "try"
            | "do"
            | "return"
            | "goto"
            | "break"
            | "continue"
            | "sizeof"
            | "alignof"
            | "static_assert"
            | "delete"
            | "throw"
            | "co_return"
            | "co_yield"
            | "co_await"
            | "friend"
            | "typedef"
            | "using"
            | "namespace"
    ) || trimmed.starts_with('{')
        || trimmed.starts_with('}')
        || trimmed.starts_with(';')
        || trimmed.starts_with(',')
        || trimmed.starts_with(':')
}

fn try_parse_callable(
    start_idx: usize,
    first_trimmed: &str,
    masked_lines: &[&str],
    scope_stack: &[ScopeFrame],
) -> Option<ParsedCallable> {
    // Accumulate lines up to 12 lines to locate the parameter list `(...)` and terminator `;` or `{`
    let max_idx = (start_idx + 12).min(masked_lines.len());
    let mut combined = String::new();
    let mut line_offsets: Vec<(usize, usize, usize)> = Vec::new(); // (line_idx, start_byte, end_byte)

    for (k, &line) in masked_lines.iter().enumerate().take(max_idx).skip(start_idx) {
        let slice = if k == start_idx { first_trimmed } else { line };
        let bstart = combined.len();
        combined.push_str(slice);
        let bend = combined.len();
        line_offsets.push((k, bstart, bend));
        combined.push('\n');
    }

    let bytes = combined.as_bytes();
    let len = bytes.len();

    // Find the function parameter list `(` while skipping attribute parens, decltype(...), operator()
    let mut i = 0usize;
    let mut angle_depth = 0i32;
    let mut bracket_depth = 0i32;
    let mut param_open: Option<usize> = None;

    while i < len {
        let b = bytes[i];
        match b {
            b';' | b'{' if bracket_depth == 0 => {
                // Statement ended or brace opened before any parameter list `(` -> not a function
                return None;
            }
            b'=' if bracket_depth == 0 => {
                // Allow `operator=`, `operator==`, `operator!=`, `operator<=`, `operator>=`, `=>`
                // and allow `=` inside `<...>` default template args if any; otherwise reject `int x = foo();`
                if angle_depth == 0 && !is_operator_equals_context(&combined, i) {
                    return None;
                }
            }
            b'.' if bracket_depth == 0 && angle_depth == 0 => {
                if !is_operator_dot_context(&combined, i) {
                    return None;
                }
            }
            b'-' if i + 1 < len && bytes[i + 1] == b'>' && bracket_depth == 0 && angle_depth == 0 => {
                if !is_operator_arrow_context(&combined, i) {
                    return None;
                }
                i += 2;
                continue;
            }
            b'[' => bracket_depth += 1,
            b']' => {
                if bracket_depth > 0 {
                    bracket_depth -= 1;
                }
            }
            b'<' if bracket_depth == 0 => {
                if !is_operator_angle_context(&combined, i)
                    && !(i + 1 < len && (bytes[i + 1] == b'<' || bytes[i + 1] == b'='))
                {
                    angle_depth += 1;
                } else if i + 1 < len && bytes[i + 1] == b'<' {
                    i += 2;
                    continue;
                }
            }
            b'>' if bracket_depth == 0 => {
                if i > 0 && bytes[i - 1] == b'-' {
                    // `->` already handled above, defensive
                } else if angle_depth > 0 {
                    angle_depth -= 1;
                }
            }
            b'(' if bracket_depth == 0 && angle_depth == 0 => {
                let before = &combined[..i];
                if is_ignorable_paren_prefix(before) {
                    // Skip `__declspec(...)`, `__attribute__((...))`, `alignas(...)`, `decltype(...)`, `operator()`
                    i = skip_balanced_parens(bytes, i)?;
                    continue;
                }
                param_open = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }

    let open_pos = param_open?;
    let after_close_pos = skip_balanced_parens(bytes, open_pos)?;
    let close_pos = after_close_pos - 1;

    let before_paren = combined[..open_pos].trim();
    let inside_paren = combined[open_pos + 1..close_pos].trim();

    let enclosing_class = current_class_name(scope_stack);
    let parsed_name = parse_before_paren(before_paren, enclosing_class)?;

    // Scan after `)` for `;`, `{`, or `: init_list {`
    let mut j = after_close_pos;
    let mut post_paren_depth = 0i32;
    let mut post_bracket_depth = 0i32;
    let mut in_init_list = false;
    let mut is_definition = false;
    let mut terminator_pos: Option<usize> = None;
    let mut has_trailing_return = false;

    while j < len {
        let b = bytes[j];
        if post_paren_depth > 0 {
            if b == b'(' {
                post_paren_depth += 1;
            } else if b == b')' {
                post_paren_depth -= 1;
            }
            j += 1;
            continue;
        }
        if post_bracket_depth > 0 {
            if b == b'[' {
                post_bracket_depth += 1;
            } else if b == b']' {
                post_bracket_depth -= 1;
            }
            j += 1;
            continue;
        }

        match b {
            b'(' => post_paren_depth += 1,
            b'[' => post_bracket_depth += 1,
            b'-' if j + 1 < len && bytes[j + 1] == b'>' => {
                has_trailing_return = true;
                j += 2;
                continue;
            }
            b':' => {
                if j + 1 < len && bytes[j + 1] == b':' {
                    j += 2;
                    continue;
                }
                in_init_list = true;
            }
            b';' => {
                is_definition = false;
                terminator_pos = Some(j);
                break;
            }
            b'{' => {
                if in_init_list {
                    // In C++ ctor `: m_a{1}, m_b{2} {`, check if this `{` is an initializer braced-init
                    // followed later by `,` or another `{`. If skipping balanced `{...}` leads directly
                    // to `,` or another `{` before EOF/statement, it was an init expression!
                    if let Some(after_brace) = skip_balanced_braces(bytes, j) {
                        let rest = combined[after_brace..].trim_start();
                        if rest.starts_with(',') || rest.starts_with('{') {
                            j = after_brace;
                            continue;
                        }
                    }
                }
                is_definition = true;
                terminator_pos = Some(j);
                break;
            }
            _ => {}
        }
        j += 1;
    }

    let term_pos = terminator_pos?;

    // Must have return type (or trailing return `-> Ret`) unless constructor/destructor/operator
    if !parsed_name.has_return_type
        && !has_trailing_return
        && !parsed_name.is_ctor_or_dtor
        && !parsed_name.is_operator
    {
        return None;
    }

    // For prototypes (`;`-terminated), verify parameter list looks like C/C++ parameters
    // to reject variable constructions like `std::lock_guard<std::mutex> lock(mtx);`
    if !is_definition && !parsed_name.is_ctor_or_dtor && !looks_like_c_param_list(inside_paren) {
        return None;
    }

    let term_line = byte_offset_to_line(&line_offsets, term_pos)?;

    Some(ParsedCallable {
        name: parsed_name.name,
        out_of_line_qual: parsed_name.out_of_line_qual,
        is_static: parsed_name.is_static,
        is_definition,
        header_end_line: term_line,
        body_open_line: term_line,
    })
}

struct ParsedCallableName {
    name: String,
    out_of_line_qual: Option<String>,
    has_return_type: bool,
    is_ctor_or_dtor: bool,
    is_operator: bool,
    is_static: bool,
}

fn parse_before_paren(before: &str, enclosing_class: Option<&str>) -> Option<ParsedCallableName> {
    let trimmed = before.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Check operator overload first
    if let Some(m) = re_operator_suffix().find(trimmed) {
        let op_raw = trimmed[m.start()..].trim();
        let name = normalize_operator_name(op_raw);
        let left = trimmed[..m.start()].trim_end();
        let (qual, prefix) = split_qual_and_prefix(left);
        let (has_ret, is_static) = analyze_prefix(prefix);
        return Some(ParsedCallableName {
            name,
            out_of_line_qual: qual,
            has_return_type: has_ret,
            is_ctor_or_dtor: false,
            is_operator: true,
            is_static,
        });
    }

    // Standard identifier (or ~Destructor) at the end of `before`
    let b = trimmed.as_bytes();
    let mut end = b.len();
    while end > 0 && b[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && (b[start - 1].is_ascii_alphanumeric() || b[start - 1] == b'_') {
        start -= 1;
    }
    if start == end {
        return None;
    }
    let ident = &trimmed[start..end];
    if ident.as_bytes()[0].is_ascii_digit() || is_cpp_keyword(ident) {
        return None;
    }

    // Optional `~` immediately before `ident`
    let mut name_start = start;
    let is_dtor = if name_start > 0 && b[name_start - 1] == b'~' {
        name_start -= 1;
        true
    } else {
        false
    };
    let name = trimmed[name_start..end].to_string();

    let left = trimmed[..name_start].trim_end();
    let (qual, prefix) = split_qual_and_prefix(left);
    let (has_ret, is_static) = analyze_prefix(prefix);

    let qual_matches_name = qual
        .as_deref()
        .and_then(|q| q.rsplit("::").next())
        .is_some_and(|last| last == ident);
    let enclosing_matches = enclosing_class.is_some_and(|c| c == ident);

    let is_ctor_or_dtor = is_dtor || qual_matches_name || enclosing_matches;

    Some(ParsedCallableName {
        name,
        out_of_line_qual: qual,
        has_return_type: has_ret,
        is_ctor_or_dtor,
        is_operator: false,
        is_static,
    })
}

fn split_qual_and_prefix(left: &str) -> (Option<String>, &str) {
    // If `left` ends with `::`, scan backwards across `Segment<...>::` chains
    let mut s = left.trim_end();
    if !s.ends_with("::") {
        return (None, s);
    }

    let mut segments: Vec<String> = Vec::new();
    while s.ends_with("::") {
        s = s[..s.len() - 2].trim_end();
        if s.ends_with('>') {
            // Skip balanced `<...>` backwards
            let mut depth = 0i32;
            let bytes = s.as_bytes();
            let mut pos = bytes.len();
            while pos > 0 {
                pos -= 1;
                if bytes[pos] == b'>' {
                    depth += 1;
                } else if bytes[pos] == b'<' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            if depth != 0 {
                break;
            }
            s = s[..pos].trim_end();
        }
        let bytes = s.as_bytes();
        let mut start = bytes.len();
        while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
            start -= 1;
        }
        if start == bytes.len() {
            break;
        }
        let seg = &s[start..];
        segments.push(seg.to_string());
        s = s[..start].trim_end();
    }

    if segments.is_empty() {
        return (None, left.trim_end());
    }
    segments.reverse();
    (Some(segments.join("::")), s)
}

fn analyze_prefix(prefix: &str) -> (bool, bool) {
    let mut is_static = false;
    let mut has_ret = false;

    // Strip `__declspec(...)`, `__attribute__((...))`, `[[...]]` before tokenizing
    let cleaned = strip_all_attributes(prefix);
    for tok in cleaned.split(|c: char| c.is_ascii_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        match tok {
            "static" => is_static = true,
            "inline" | "__inline" | "__forceinline" | "virtual" | "constexpr" | "consteval"
            | "constinit" | "extern" | "explicit" | "WINAPI" | "APIENTRY" | "CALLBACK"
            | "STDMETHODCALLTYPE" | "__cdecl" | "__stdcall" | "__fastcall" | "__thiscall"
            | "__vectorcall" => {}
            _ if tok.starts_with('"') && tok.ends_with('"') => {}
            _ => {
                // Note: if `extern "C"` was masked to `extern "   "` or `extern    `, quotes alone are ignored
                let stripped = tok.trim_matches('"');
                if !stripped.is_empty() {
                    has_ret = true;
                }
            }
        }
    }
    (has_ret, is_static)
}

fn looks_like_c_param_list(inside: &str) -> bool {
    let trimmed = inside.trim();
    if trimmed.is_empty() || trimmed == "void" {
        return true;
    }

    // Split top-level commas (outside `<>`, `()`, `[]`)
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut depth_angle = 0i32;
    let mut depth_paren = 0i32;
    let mut depth_bracket = 0i32;

    for (i, ch) in trimmed.char_indices() {
        match ch {
            '<' => depth_angle += 1,
            '>' => depth_angle = (depth_angle - 1).max(0),
            '(' => depth_paren += 1,
            ')' => depth_paren = (depth_paren - 1).max(0),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = (depth_bracket - 1).max(0),
            ',' if depth_angle == 0 && depth_paren == 0 && depth_bracket == 0 => {
                parts.push(trimmed[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(trimmed[start..].trim());

    for part in parts {
        if part.is_empty() {
            return false;
        }
        if part == "..." {
            continue;
        }
        // Only examine before default argument `=`
        let before_eq = part.split('=').next().unwrap_or(part).trim();
        if before_eq.is_empty() {
            return false;
        }
        // Reject arithmetic/string/number literals in parameter position (like `Foo x(10);` or `Foo x(a + b);`)
        if before_eq.contains('+')
            || before_eq.contains('/')
            || before_eq.contains('%')
            || before_eq.contains('"')
            || before_eq.contains('\'')
            || before_eq.as_bytes()[0].is_ascii_digit()
        {
            return false;
        }
        // If multi-token (`int x`, `const Foo&`), pointer/ref (`Foo*`, `T&`), template (`Vec<int>`),
        // scoped (`std::string`), array (`int a[]`), or single-token type (`int`, `MyType`, `uint32_t`): accept!
        if before_eq.contains('*')
            || before_eq.contains('&')
            || before_eq.contains("::")
            || before_eq.contains('<')
            || before_eq.contains('[')
            || before_eq.split_whitespace().count() >= 2
        {
            continue;
        }
        let single = before_eq;
        let is_known_type = is_c_primitive_type(single)
            || single.ends_with("_t")
            || single.starts_with(|c: char| c.is_ascii_uppercase());
        if !is_known_type {
            return false;
        }
    }
    true
}

fn is_c_primitive_type(s: &str) -> bool {
    matches!(
        s,
        "void"
            | "bool"
            | "char"
            | "short"
            | "int"
            | "long"
            | "float"
            | "double"
            | "signed"
            | "unsigned"
            | "wchar_t"
            | "char8_t"
            | "char16_t"
            | "char32_t"
            | "auto"
            | "size_t"
            | "ssize_t"
            | "ptrdiff_t"
            | "intptr_t"
            | "uintptr_t"
    )
}

fn normalize_operator_name(raw: &str) -> String {
    let collapsed = collapse_ws(raw);
    if let Some(rest) = collapsed.strip_prefix("operator") {
        let r = rest.trim();
        if r.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            format!("operator {r}")
        } else {
            let compact: String = r.chars().filter(|c| !c.is_ascii_whitespace()).collect();
            format!("operator{compact}")
        }
    } else {
        collapsed
    }
}

fn is_ignorable_paren_prefix(before: &str) -> bool {
    let t = before.trim_end();
    if t.ends_with("__declspec")
        || t.ends_with("__attribute__")
        || t.ends_with("alignas")
        || t.ends_with("decltype")
        || t.ends_with("typeof")
        || t.ends_with("__typeof__")
        || t.ends_with("operator")
    {
        // Make sure it's a whole keyword, not `my_decltype`
        let kw = t
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or("");
        return matches!(
            kw,
            "__declspec"
                | "__attribute__"
                | "alignas"
                | "decltype"
                | "typeof"
                | "__typeof__"
                | "operator"
        );
    }
    // Check `((` inside `__attribute__((...))`
    if t.ends_with('(') {
        return true;
    }
    false
}

fn is_operator_equals_context(s: &str, pos: usize) -> bool {
    let bytes = s.as_bytes();
    if pos + 1 < bytes.len() && bytes[pos + 1] == b'>' {
        return true;
    }
    // Check `operator` nearby before `pos`
    let before = s[..pos].trim_end();
    let trimmed = before.trim_end_matches(|c| matches!(c, '=' | '!' | '<' | '>' | '+' | '-' | '*' | '/' | '%' | '^' | '&' | '|'));
    let last_word = trimmed
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    last_word == "operator"
}

fn is_operator_dot_context(s: &str, pos: usize) -> bool {
    // Allow `...` varargs or `operator.`
    let bytes = s.as_bytes();
    if pos + 2 < bytes.len() && bytes[pos + 1] == b'.' && bytes[pos + 2] == b'.' {
        return true;
    }
    s[..pos].trim_end().ends_with("operator")
}

fn is_operator_arrow_context(s: &str, pos: usize) -> bool {
    let before = s[..pos].trim_end();
    before.ends_with("operator")
}

fn is_operator_angle_context(s: &str, pos: usize) -> bool {
    let before = s[..pos].trim_end();
    let trimmed = before.trim_end_matches('<');
    let last_word = trimmed
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    last_word == "operator"
}

fn skip_balanced_parens(bytes: &[u8], open_pos: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open_pos;
    while i < bytes.len() {
        if bytes[i] == b'(' {
            depth += 1;
        } else if bytes[i] == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn skip_balanced_braces(bytes: &[u8], open_pos: usize) -> Option<usize> {
    let mut depth = 0i32;
    let mut i = open_pos;
    while i < bytes.len() {
        if bytes[i] == b'{' {
            depth += 1;
        } else if bytes[i] == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

fn byte_offset_to_line(offsets: &[(usize, usize, usize)], pos: usize) -> Option<usize> {
    for &(line_idx, start, end) in offsets {
        if pos >= start && pos <= end {
            return Some(line_idx);
        }
    }
    offsets.last().map(|x| x.0)
}

fn parse_type_decl_name(masked_hdr: &str) -> Option<String> {
    // Reject if `=`, `(`, `*`, `&` appear outside attributes / `<>` before `{`
    let before_brace = masked_hdr.split('{').next().unwrap_or(masked_hdr);
    let cleaned = strip_all_attributes(before_brace);
    let no_angles = strip_balanced_angles(&cleaned);

    if no_angles.contains('=')
        || no_angles.contains('(')
        || no_angles.contains('*')
        || no_angles.contains('&')
    {
        return None;
    }

    // Take everything before single `:` (inheritance or enum underlying type), preserving `::`
    let head = split_before_single_colon(&no_angles);
    let mut words: Vec<&str> = Vec::new();
    for tok in head.split_whitespace() {
        let clean_tok = tok.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != ':');
        if !clean_tok.is_empty() {
            words.push(clean_tok);
        }
    }

    // Skip the leading keyword(s): class / struct / union / enum / enum class / enum struct
    let mut skip = 1usize;
    if words.first().copied() == Some("enum")
        && matches!(words.get(1).copied(), Some("class") | Some("struct"))
    {
        skip = 2;
    }
    if words.len() <= skip {
        return None;
    }
    let mut rest = &words[skip..];
    if rest.len() > 1 && rest.last().copied() == Some("final") {
        rest = &rest[..rest.len() - 1];
    }
    let raw_name = rest.last().copied()?;
    let short = raw_name.rsplit("::").next().unwrap_or(raw_name);
    if short.is_empty() || is_cpp_keyword(short) {
        return None;
    }
    Some(short.to_string())
}

fn split_before_single_colon(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b':' {
            if i + 1 < bytes.len() && bytes[i + 1] == b':' {
                i += 2;
                continue;
            }
            return &s[..i];
        }
        i += 1;
    }
    s
}

fn strip_leading_attributes(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if s.starts_with("[[") {
            if let Some(end) = s.find("]]") {
                s = &s[end + 2..];
                continue;
            }
        }
        for kw in ["__declspec", "__attribute__", "alignas"] {
            if s.starts_with(kw) {
                let after = s[kw.len()..].trim_start();
                if after.starts_with('(') {
                    if let Some(rel_end) = skip_balanced_parens(after.as_bytes(), 0) {
                        s = &after[rel_end..];
                        continue;
                    }
                }
            }
        }
        break;
    }
    s
}

fn strip_all_attributes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'[' && bytes[i + 1] == b'[' {
            if let Some(rel_end) = s[i..].find("]]") {
                i += rel_end + 2;
                out.push(' ');
                continue;
            }
        }
        let rem = &s[i..];
        let mut matched_kw = false;
        for kw in ["__declspec", "__attribute__", "alignas", "decltype"] {
            if rem.starts_with(kw)
                && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
            {
                let after = &rem[kw.len()..];
                let ws_len = after.len() - after.trim_start().len();
                if after.trim_start().starts_with('(') {
                    if let Some(rel_end) =
                        skip_balanced_parens(after.as_bytes(), ws_len)
                    {
                        i += kw.len() + rel_end;
                        out.push(' ');
                        matched_kw = true;
                        break;
                    }
                }
            }
        }
        if matched_kw {
            continue;
        }
        let ch = rem.chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_balanced_angles(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0i32;
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '<' {
            depth += 1;
        } else if ch == '>' {
            if i > 0 && chars[i - 1] == '-' {
                if depth == 0 {
                    out.push(ch);
                }
            } else if depth > 0 {
                depth -= 1;
            }
        } else if depth == 0 {
            out.push(ch);
        }
        i += 1;
    }
    out
}

fn collect_template_prefix(masked_lines: &[&str], start_idx: usize) -> Option<(usize, String)> {
    let max_idx = (start_idx + 6).min(masked_lines.len());
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut seen_open = false;

    for (k, &line) in masked_lines.iter().enumerate().take(max_idx).skip(start_idx) {
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        for idx_c in 0..chars.len() {
            let (byte_pos, ch) = chars[idx_c];
            match ch {
                '(' => paren += 1,
                ')' => paren = (paren - 1).max(0),
                '<' if paren == 0 => {
                    seen_open = true;
                    angle += 1;
                }
                '>' if paren == 0 && seen_open => {
                    if idx_c > 0 && chars[idx_c - 1].1 == '-' {
                        continue;
                    }
                    angle -= 1;
                    if angle == 0 {
                        let rest = line[byte_pos + ch.len_utf8()..].trim().to_string();
                        return Some((k, rest));
                    }
                }
                ';' | '{' if !seen_open => return None,
                _ => {}
            }
        }
    }
    None
}

fn find_template_end_byte_pos(line: &str) -> Option<usize> {
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut seen_open = false;
    let mut prev = '\0';
    for (byte_pos, ch) in line.char_indices() {
        match ch {
            '(' => paren += 1,
            ')' => paren = (paren - 1).max(0),
            '<' if paren == 0 => {
                seen_open = true;
                angle += 1;
            }
            '>' if paren == 0 && seen_open && prev != '-' => {
                angle -= 1;
                if angle == 0 {
                    return Some(byte_pos + ch.len_utf8());
                }
            }
            _ => {}
        }
        prev = ch;
    }
    None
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

fn extract_typedef_trailing_alias(masked_lines: &[&str], block_end: usize) -> (usize, Option<String>) {
    let max_idx = (block_end + 3).min(masked_lines.len());
    let mut buf = String::new();
    let mut end_idx = block_end;
    let mut found_rbrace = false;

    for (k, &line) in masked_lines.iter().enumerate().take(max_idx).skip(block_end) {
        let slice = if !found_rbrace {
            if let Some(pos) = line.rfind('}') {
                found_rbrace = true;
                &line[pos + 1..]
            } else {
                ""
            }
        } else {
            line
        };
        buf.push_str(slice);
        buf.push(' ');
        end_idx = k;
        if slice.contains(';') {
            break;
        }
    }

    let before_semi = buf.split(';').next().unwrap_or(&buf);
    // Take first declarator before `,`, strip pointers `*` and arrays `[...]`
    let first_decl = before_semi.split(',').next().unwrap_or(before_semi);
    let before_arr = first_decl.split('[').next().unwrap_or(first_decl);
    let alias = before_arr
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .rfind(|t| !t.is_empty())
        .map(|s| s.to_string());
    (end_idx, alias)
}

fn find_header_end_brace_or_semi(
    masked_lines: &[&str],
    start_idx: usize,
    max_lookahead: usize,
) -> (usize, Option<char>) {
    let end = (start_idx + max_lookahead).min(masked_lines.len());
    let mut paren = 0i32;
    for (k, &line) in masked_lines.iter().enumerate().take(end).skip(start_idx) {
        for ch in line.chars() {
            match ch {
                '(' => paren += 1,
                ')' => paren = (paren - 1).max(0),
                '{' if paren == 0 => return (k, Some('{')),
                ';' if paren == 0 => return (k, Some(';')),
                _ => {}
            }
        }
    }
    (start_idx, None)
}

fn find_statement_semi(
    masked_lines: &[&str],
    start_idx: usize,
    max_lookahead: usize,
) -> (usize, String) {
    let end = (start_idx + max_lookahead).min(masked_lines.len());
    let mut acc = String::new();
    let mut brace = 0i32;
    let mut paren = 0i32;

    for (k, &line) in masked_lines.iter().enumerate().take(end).skip(start_idx) {
        acc.push_str(line);
        acc.push(' ');
        for ch in line.chars() {
            match ch {
                '(' => paren += 1,
                ')' => paren = (paren - 1).max(0),
                '{' => brace += 1,
                '}' => brace = (brace - 1).max(0),
                ';' if brace == 0 && paren == 0 => return (k, acc),
                _ => {}
            }
        }
    }
    (start_idx, acc)
}

fn consume_backslash_continuation(orig_lines: &[&str], start_idx: usize) -> usize {
    let mut idx = start_idx;
    while idx < orig_lines.len() {
        let trimmed = orig_lines[idx].trim_end();
        if trimmed.ends_with('\\') && idx + 1 < orig_lines.len() {
            idx += 1;
        } else {
            break;
        }
    }
    idx
}

fn should_keep_macro(
    name: &str,
    is_fn_like: bool,
    orig_lines: &[&str],
    masked_lines: &[&str],
    start_idx: usize,
    end_idx: usize,
) -> bool {
    if name.len() < 2 && !is_fn_like {
        return false;
    }
    if is_fn_like {
        return true;
    }

    // Must be uppercase macro (no ASCII lowercase letters, at least one uppercase letter)
    let has_upper = name.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = name.chars().any(|c| c.is_ascii_lowercase());
    if !has_upper || has_lower {
        return false;
    }

    // Extract macro body (after `#define NAME`) on first line / continued lines
    let body = extract_define_body(orig_lines, masked_lines, start_idx, end_idx, name);
    let prev_non_empty = (0..start_idx)
        .rev()
        .find_map(|k| {
            let t = masked_lines.get(k).copied()?.trim();
            if t.is_empty() { None } else { Some(t) }
        });

    !is_header_guard(name, &body, prev_non_empty)
}

fn extract_define_body(
    orig_lines: &[&str],
    _masked_lines: &[&str],
    start_idx: usize,
    end_idx: usize,
    name: &str,
) -> String {
    if end_idx > start_idx {
        return "multi".to_string();
    }
    let oline = orig_lines.get(start_idx).copied().unwrap_or("");
    let source = strip_line_comment(oline);
    if let Some(pos) = source.find(name) {
        source[pos + name.len()..].trim().to_string()
    } else {
        String::new()
    }
}

fn is_header_guard(name: &str, body: &str, prev_non_empty: Option<&str>) -> bool {
    let trivial_body = body.is_empty() || body == "1";
    if !trivial_body {
        return false;
    }
    let trimmed_name = name.trim_end_matches('_');
    let has_guard_suffix = trimmed_name.ends_with("_H")
        || trimmed_name.ends_with("_HH")
        || trimmed_name.ends_with("_HPP")
        || trimmed_name.ends_with("_HXX")
        || trimmed_name.ends_with("_INCLUDED")
        || trimmed_name.ends_with("_GUARD")
        || trimmed_name.ends_with("_INC")
        || name.starts_with("INCLUDED_");
    if has_guard_suffix {
        return true;
    }
    if let Some(prev) = prev_non_empty {
        if prev.starts_with("#ifndef") || prev.contains("!defined") {
            return contains_ident(prev, name);
        }
    }
    false
}

fn contains_ident(haystack: &str, ident: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|w| w == ident)
}

fn normalize_namespace_name(raw: &str) -> String {
    raw.split("::")
        .map(|part| {
            let p = part.trim();
            p.strip_prefix("inline")
                .map(|rest| rest.trim())
                .unwrap_or(p)
        })
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("::")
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

fn count_net_braces(masked_lines: &[&str], start: usize, end: usize) -> isize {
    let mut net = 0isize;
    for line in masked_lines.iter().take(end + 1).skip(start) {
        for ch in line.chars() {
            if ch == '{' {
                net += 1;
            } else if ch == '}' {
                net -= 1;
            }
        }
    }
    net
}

fn current_class_name(stack: &[ScopeFrame]) -> Option<&str> {
    stack.last().and_then(|s| match s.kind {
        ScopeKind::Class | ScopeKind::Struct => Some(s.name.as_str()),
        _ => None,
    })
}

fn current_parent_name(stack: &[ScopeFrame]) -> Option<String> {
    stack
        .iter()
        .rev()
        .find(|s| !s.name.is_empty() && matches!(s.kind, ScopeKind::Namespace | ScopeKind::Class | ScopeKind::Struct))
        .map(|s| s.name.clone())
}

fn join_cpp_scope(stack: &[ScopeFrame], name: &str) -> String {
    let mut parts: Vec<&str> = stack
        .iter()
        .filter(|s| !s.name.is_empty() && matches!(s.kind, ScopeKind::Namespace | ScopeKind::Class | ScopeKind::Struct))
        .map(|s| s.name.as_str())
        .collect();
    parts.push(name);
    parts.join("::")
}

fn in_anon_namespace(stack: &[ScopeFrame]) -> bool {
    stack.iter().any(|s| s.kind == ScopeKind::AnonNamespace)
}

fn current_access_public(stack: &[ScopeFrame]) -> bool {
    for s in stack.iter().rev() {
        if matches!(s.kind, ScopeKind::Class | ScopeKind::Struct) {
            return s.access_public;
        }
    }
    true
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
        let cleaned = strip_line_comment(line).trim_end().trim_end_matches('\\').trim();
        out.push_str(cleaned);
    }
    out
}

fn join_masked_lines(masked_lines: &[&str], start_idx: usize, end_idx: usize) -> String {
    let mut out = String::new();
    for (k, &line) in masked_lines
        .iter()
        .enumerate()
        .take(end_idx + 1)
        .skip(start_idx)
    {
        if k > start_idx {
            out.push(' ');
        }
        out.push_str(line.trim());
    }
    out
}

fn join_masked_up_to_brace(
    masked_lines: &[&str],
    start_idx: usize,
    hdr_end: usize,
    first_trimmed: &str,
) -> String {
    let mut out = String::new();
    for k in start_idx..=hdr_end {
        if k > start_idx {
            out.push(' ');
        }
        let slice = if k == start_idx {
            first_trimmed
        } else {
            masked_lines[k]
        };
        if k == hdr_end {
            out.push_str(slice.split('{').next().unwrap_or(slice).trim());
        } else {
            out.push_str(slice.trim());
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
            // Find the body `{` byte position from masked line (byte offsets match 1:1)
            let mline = masked_lines.get(k).copied().unwrap_or("");
            if let Some(byte_idx) = body_brace_byte_idx(mline) {
                let cut = slice_safe_bytes(stripped, byte_idx);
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
    for (bi, ch) in mline.char_indices() {
        match ch {
            '(' => paren += 1,
            ')' => paren = (paren - 1).max(0),
            '{' if paren == 0 => {
                // Verify it's not an initializer `{...}` before another `{` on the same line
                let rest = &mline[bi + 1..];
                if !rest.contains('{') {
                    return Some(bi);
                }
            }
            _ => {}
        }
    }
    mline.find('{')
}

fn combine_template_sig(tmpl_prefix: &str, body: &str) -> String {
    if tmpl_prefix.is_empty() {
        body.to_string()
    } else {
        format!("{tmpl_prefix} {body}")
    }
}

fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut in_double = false;
    let mut in_single = false;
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
        } else if in_single {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_single = false;
            }
        } else if b == b'"' {
            in_double = true;
        } else if b == b'\'' {
            in_single = true;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_cpp_keyword(ident: &str) -> bool {
    CPP_KEYWORDS.contains(&ident)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cpp_classes_namespaces_templates_and_methods() {
        let src = r#"
#ifndef ENGINE_HPP
#define ENGINE_HPP

#include <vector>
#include "core/types.h"

#define MAX_ENTITIES 1024
#define CLAMP(v, lo, hi) (((v) < (lo)) ? (lo) : (((v) > (hi)) ? (hi) : (v)))

namespace app::net {

using PacketId = uint32_t;

/// TCP server wrapper.
class __declspec(dllexport) Server final : public Base {
public:
    explicit Server(int port);
    ~Server() noexcept;

    template <typename T>
    void send_packet(const T& pkt) {
        if (pkt.size() > 0) {
            for (int i = 0; i < 3; ++i) {}
        }
    }

private:
    void internal_tick(float dt);
};

template <typename T>
void Server::broadcast(
    const T& msg,
    bool reliable
) {
    return;
}

} // namespace app::net

int main(int argc, char** argv) {
    return 0;
}
"#;
        let out = parse_c_cpp("src/server.cpp", src, Language::Cpp);
        assert!(out.is_entry_point);
        assert_eq!(out.imports.len(), 2);
        assert_eq!(out.imports[0].raw_target, "vector");
        assert_eq!(out.imports[1].raw_target, "core/types.h");

        // Header guard ENGINE_HPP must be skipped; MAX_ENTITIES and CLAMP kept
        assert!(!out.symbols.iter().any(|s| s.name == "ENGINE_HPP"));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "MAX_ENTITIES" && s.kind == SymbolKind::Macro));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "CLAMP" && s.kind == SymbolKind::Macro));

        let ns = out
            .symbols
            .iter()
            .find(|s| s.name == "app::net" && s.kind == SymbolKind::Namespace)
            .expect("namespace");
        assert_eq!(ns.qualified_name, "app::net");

        let alias = out
            .symbols
            .iter()
            .find(|s| s.name == "PacketId")
            .expect("using alias");
        assert_eq!(alias.kind, SymbolKind::TypeAlias);
        assert_eq!(alias.qualified_name, "app::net::PacketId");

        let srv = out
            .symbols
            .iter()
            .find(|s| s.name == "Server" && s.kind == SymbolKind::Class)
            .expect("Server class");
        assert_eq!(srv.qualified_name, "app::net::Server");
        assert_eq!(srv.parent.as_deref(), Some("app::net"));

        let send = out
            .symbols
            .iter()
            .find(|s| s.name == "send_packet")
            .expect("send_packet");
        assert_eq!(send.kind, SymbolKind::Method);
        assert_eq!(send.parent.as_deref(), Some("Server"));
        assert_eq!(send.qualified_name, "app::net::Server::send_packet");
        assert!(send.is_public);

        let tick = out
            .symbols
            .iter()
            .find(|s| s.name == "internal_tick")
            .expect("internal_tick");
        assert_eq!(tick.kind, SymbolKind::Method);
        assert!(!tick.is_public);

        let bcast = out
            .symbols
            .iter()
            .find(|s| s.name == "broadcast")
            .expect("broadcast");
        assert_eq!(bcast.kind, SymbolKind::Method);
        assert_eq!(bcast.parent.as_deref(), Some("Server"));
        assert_eq!(bcast.qualified_name, "app::net::Server::broadcast");

        // Control flow must not become symbols
        assert!(!out
            .symbols
            .iter()
            .any(|s| matches!(s.name.as_str(), "if" | "for" | "return")));
    }

    #[test]
    fn parses_c_typedefs_and_structs() {
        let src = r#"
typedef struct Node {
    int value;
    struct Node* next;
} Node_t;

typedef struct {
    float x;
    float y;
} Vec2;

struct Node* create_node(int val) {
    return 0;
}

static void helper(void) {}
"#;
        let out = parse_c_cpp("src/list.c", src, Language::C);
        assert!(!out.is_entry_point);
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Node" && s.kind == SymbolKind::Struct));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Node_t" && s.kind == SymbolKind::TypeAlias));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Vec2" && s.kind == SymbolKind::Struct));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "create_node" && s.kind == SymbolKind::Function && s.is_public));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "helper" && s.kind == SymbolKind::Function && !s.is_public));
    }

    #[test]
    fn parses_ctors_operators_and_utf8_comments() {
        let src = r#"
class Box {
    int m_v;
public: int value() const { return m_v; }
    Box(int v) : m_v{v} { /* привет */ }
    bool operator==(const Box& o) const { return m_v == o.m_v; }
};
"#;
        let out = parse_c_cpp("include/box.hpp", src, Language::Cpp);
        let val = out.symbols.iter().find(|s| s.name == "value").expect("value");
        assert!(val.is_public);
        assert_eq!(val.kind, SymbolKind::Method);

        let ctor = out
            .symbols
            .iter()
            .find(|s| s.name == "Box" && s.kind == SymbolKind::Method)
            .expect("Box ctor");
        assert!(ctor.is_public);

        let op = out
            .symbols
            .iter()
            .find(|s| s.name == "operator==")
            .expect("operator==");
        assert_eq!(op.kind, SymbolKind::Method);
    }
}
