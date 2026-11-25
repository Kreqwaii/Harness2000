use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;

use crate::model::{
    Language, ParseOutput, ParsedImport, ParsedRef, ParsedSymbol, SymbolKind,
};

use super::{
    clean_signature, extract_doc_comment, extract_module_doc, extract_refs,
    find_brace_block_end, is_entry_point_path, mask_strings_and_comments, CommentStyle,
};

const LUAU_KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if",
    "in", "local", "nil", "not", "or", "repeat", "return", "then", "true", "until",
    "while", "continue", "export", "type", "typeof", "self", "print", "warn", "error",
    "assert", "pcall", "xpcall", "pairs", "ipairs", "next", "select", "tonumber",
    "tostring", "require",
];

fn re_masked_require() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\brequire\b").expect("valid regex"))
}

fn re_luau_type() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*(export\s+)?type\s+([A-Za-z_]\w*)(?:<[^>]*>)?\s*=").expect("valid regex")
    })
}

fn re_luau_method() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*function\s+([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)([.:])([A-Za-z_]\w*)\s*(?:<[^>]*>)?\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_luau_func() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*(local\s+)?function\s+([A-Za-z_]\w*)\s*(?:<[^>]*>)?\s*\(")
            .expect("valid regex")
    })
}

fn re_luau_table_func() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r"^\s*([A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*)\.([A-Za-z_]\w*)\s*=\s*function\s*(?:<[^>]*>)?\s*\(",
        )
        .expect("valid regex")
    })
}

fn re_luau_module_table() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"^\s*local\s+([A-Za-z_]\w*)\s*(?::[^=]+)?=\s*\{\s*\}").expect("valid regex")
    })
}

fn re_luau_return_ident() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*return\s+([A-Za-z_]\w*)\b").expect("valid regex"))
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn extract_require_args_from_line(
    orig_line: &str,
    masked_line: &str,
    line_num: u32,
    imports: &mut Vec<ParsedImport>,
) {
    if !re_masked_require().is_match(masked_line) {
        return;
    }

    // Use `masked_line` (which has 1:1 byte alignment with `orig_line` and comments/string bodies
    // replaced by spaces) to locate real `require(...)` / `require "..."` invocations, then slice
    // target text from `orig_line`.
    let mbytes = masked_line.as_bytes();
    let len = mbytes.len();
    if orig_line.len() != len {
        return;
    }
    let mut i = 0usize;

    while i < len {
        if masked_line[i..].starts_with("require") {
            let prev_ok = i == 0
                || (!is_ident_char(mbytes[i - 1])
                    && mbytes[i - 1] != b'.'
                    && mbytes[i - 1] != b':');
            let after = i + 7;
            let next_ok = after >= len || !is_ident_char(mbytes[after]);
            if prev_ok && next_ok {
                let mut j = after;
                while j < len && mbytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < len && mbytes[j] == b'(' {
                    let arg_start = j + 1;
                    let mut p = arg_start;
                    let mut pdepth = 1usize;
                    while p < len && pdepth > 0 {
                        match mbytes[p] {
                            b'(' => pdepth += 1,
                            b')' => {
                                pdepth -= 1;
                                if pdepth == 0 {
                                    break;
                                }
                            }
                            _ => {}
                        }
                        p += 1;
                    }
                    if pdepth == 0 {
                        if let Some(raw_slice) = orig_line.get(arg_start..p) {
                            let raw_arg = raw_slice.trim();
                            let target = strip_outer_quotes(raw_arg);
                            if !target.is_empty() {
                                imports.push(ParsedImport {
                                    raw_target: target.to_string(),
                                    line: line_num,
                                });
                            }
                        }
                        i = p + 1;
                        continue;
                    }
                } else if j < len && (mbytes[j] == b'"' || mbytes[j] == b'\'') {
                    let q = mbytes[j];
                    let s_start = j + 1;
                    let mut p = s_start;
                    while p < len {
                        if mbytes[p] == q {
                            if let Some(raw_slice) = orig_line.get(s_start..p) {
                                let target = raw_slice.trim();
                                if !target.is_empty() {
                                    imports.push(ParsedImport {
                                        raw_target: target.to_string(),
                                        line: line_num,
                                    });
                                }
                            }
                            p += 1;
                            break;
                        }
                        p += 1;
                    }
                    i = p;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn strip_outer_quotes(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        let inner = &s[1..s.len() - 1];
        let q = bytes[0] as char;
        if !inner.contains(q) {
            return inner.trim();
        }
    }
    s
}

#[derive(Clone, PartialEq, Eq)]
enum Tok {
    Word(String),
    Op(String),
}

fn tokenize_luau_masked(line: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && is_ident_char(bytes[i]) {
                i += 1;
            }
            out.push(Tok::Word(line[start..i].to_string()));
            continue;
        }
        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.') {
                i += 1;
            }
            out.push(Tok::Word(line[start..i].to_string()));
            continue;
        }
        if i + 1 < len {
            let two = &line[i..i + 2];
            if matches!(two, ".." | "//" | "==" | "~=" | "<=" | ">=") {
                out.push(Tok::Op(two.to_string()));
                i += 2;
                continue;
            }
        }
        out.push(Tok::Op((b as char).to_string()));
        i += 1;
    }
    out
}

fn is_expr_prev_tok(tok: Option<&Tok>) -> bool {
    match tok {
        None => false,
        Some(Tok::Op(op)) => matches!(
            op.as_str(),
            "=" | "(" | "," | "[" | "{" | "+" | "-" | "*" | "/" | "//" | "%" | "^" | ".."
                | "==" | "~=" | "<" | ">" | "<=" | ">=" | "#"
        ),
        Some(Tok::Word(w)) => matches!(w.as_str(), "return" | "and" | "or" | "not"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LuauBlock {
    End,
    Until,
    InlineIf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IfHeader {
    Statement,
    Else,
    Inline,
}

struct LuauBlockState {
    blocks: Vec<LuauBlock>,
    if_headers: Vec<IfHeader>,
    prev_tok: Option<Tok>,
}

impl LuauBlockState {
    fn new() -> Self {
        Self {
            blocks: Vec::new(),
            if_headers: Vec::new(),
            prev_tok: None,
        }
    }

    fn structural_depth(&self) -> usize {
        self.blocks
            .iter()
            .filter(|b| !matches!(b, LuauBlock::InlineIf))
            .count()
    }

    fn feed_line(&mut self, masked_line: &str) {
        let toks = tokenize_luau_masked(masked_line);
        for tok in toks {
            let after_member_sep = matches!(
                self.prev_tok.as_ref(),
                Some(Tok::Op(op)) if op == "." || op == ":"
            );
            if let Tok::Word(ref w) = tok {
                if !after_member_sep {
                    match w.as_str() {
                        "function" | "do" => self.blocks.push(LuauBlock::End),
                        "repeat" => self.blocks.push(LuauBlock::Until),
                        "if" => {
                            let hdr = if is_expr_prev_tok(self.prev_tok.as_ref()) {
                                IfHeader::Inline
                            } else {
                                IfHeader::Statement
                            };
                            self.if_headers.push(hdr);
                        }
                        "elseif" => self.if_headers.push(IfHeader::Else),
                        "then" => match self.if_headers.pop() {
                            Some(IfHeader::Statement) => self.blocks.push(LuauBlock::End),
                            Some(IfHeader::Inline) => self.blocks.push(LuauBlock::InlineIf),
                            Some(IfHeader::Else) | None => {}
                        },
                        "else" => {
                            if self.blocks.last() == Some(&LuauBlock::InlineIf) {
                                self.blocks.pop();
                            }
                        }
                        "end" => {
                            while self.blocks.last() == Some(&LuauBlock::InlineIf) {
                                self.blocks.pop();
                            }
                            if self.blocks.last() == Some(&LuauBlock::End) {
                                self.blocks.pop();
                            }
                        }
                        "until" => {
                            while self.blocks.last() == Some(&LuauBlock::InlineIf) {
                                self.blocks.pop();
                            }
                            if self.blocks.last() == Some(&LuauBlock::Until) {
                                self.blocks.pop();
                            }
                        }
                        _ => {}
                    }
                }
            }
            self.prev_tok = Some(tok);
        }
    }
}

/// Computes the 0-based inclusive end line index for a Lua/Luau block starting at `start_idx`,
/// tracking `function`, `do`, `then`, `repeat` vs `end`, `until` while handling `elseif` and
/// Luau inline `if ... then ... else ...` expressions accurately.
fn find_luau_block_end(masked_lines: &[&str], start_idx: usize) -> usize {
    let mut state = LuauBlockState::new();
    let mut started = false;

    for (offset, &line) in masked_lines[start_idx..].iter().enumerate() {
        let idx = start_idx + offset;
        let toks = tokenize_luau_masked(line);
        for tok in toks {
            let after_member_sep = matches!(
                state.prev_tok.as_ref(),
                Some(Tok::Op(op)) if op == "." || op == ":"
            );
            if let Tok::Word(ref w) = tok {
                if !after_member_sep {
                    match w.as_str() {
                        "function" => {
                            started = true;
                            state.blocks.push(LuauBlock::End);
                        }
                        "do" if started => state.blocks.push(LuauBlock::End),
                        "repeat" if started => state.blocks.push(LuauBlock::Until),
                        "if" if started => {
                            let hdr = if is_expr_prev_tok(state.prev_tok.as_ref()) {
                                IfHeader::Inline
                            } else {
                                IfHeader::Statement
                            };
                            state.if_headers.push(hdr);
                        }
                        "elseif" if started => state.if_headers.push(IfHeader::Else),
                        "then" if started => match state.if_headers.pop() {
                            Some(IfHeader::Statement) => state.blocks.push(LuauBlock::End),
                            Some(IfHeader::Inline) => state.blocks.push(LuauBlock::InlineIf),
                            Some(IfHeader::Else) | None => {}
                        },
                        "else" if started => {
                            if state.blocks.last() == Some(&LuauBlock::InlineIf) {
                                state.blocks.pop();
                            }
                        }
                        "end" if started => {
                            while state.blocks.last() == Some(&LuauBlock::InlineIf) {
                                state.blocks.pop();
                            }
                            if state.blocks.last() == Some(&LuauBlock::End) {
                                state.blocks.pop();
                            }
                            if state.structural_depth() == 0 {
                                return idx;
                            }
                        }
                        "until" if started => {
                            while state.blocks.last() == Some(&LuauBlock::InlineIf) {
                                state.blocks.pop();
                            }
                            if state.blocks.last() == Some(&LuauBlock::Until) {
                                state.blocks.pop();
                            }
                            if state.structural_depth() == 0 {
                                return idx;
                            }
                        }
                        _ => {}
                    }
                }
            }
            state.prev_tok = Some(tok);
        }
    }
    start_idx
}

fn find_luau_type_end(masked_lines: &[&str], start_idx: usize) -> usize {
    let line = masked_lines[start_idx];
    if line.contains('{')
        || masked_lines
            .get(start_idx + 1)
            .is_some_and(|l| l.trim_start().starts_with('{'))
    {
        return find_brace_block_end(masked_lines, start_idx);
    }
    let mut end = start_idx;
    let limit = masked_lines.len().min(start_idx + 16);
    for (offset, &next_line) in masked_lines[(start_idx + 1)..limit].iter().enumerate() {
        let t = next_line.trim_start();
        if t.starts_with('|') || t.starts_with('&') {
            end = start_idx + 1 + offset;
        } else {
            break;
        }
    }
    end
}

fn is_luau_entry_path(rel_path: &str) -> bool {
    if is_entry_point_path(rel_path, Language::Luau) {
        return true;
    }
    let fname = rel_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(rel_path)
        .to_ascii_lowercase();
    matches!(
        fname.as_str(),
        "init.server.lua" | "init.server.luau" | "init.client.lua" | "init.client.luau"
    )
}

pub fn parse_luau(rel_path: &str, content: &str) -> ParseOutput {
    let masked = mask_strings_and_comments(content, CommentStyle::Lua);
    let orig_lines: Vec<&str> = content.lines().collect();
    let masked_lines: Vec<&str> = masked.lines().collect();
    let line_count = orig_lines.len() as u32;
    let usable_len = orig_lines.len().min(masked_lines.len());

    let module_doc = extract_module_doc(&orig_lines, &["---", "--"]);

    // Pre-scan `return ModuleName` to accurately mark returned `local ModuleName = {}` as public.
    let mut returned_names: HashSet<String> = HashSet::new();
    for &ml in masked_lines.iter().take(usable_len) {
        if let Some(cap) = re_luau_return_ident().captures(ml) {
            returned_names.insert(cap[1].to_string());
        }
    }

    let mut symbols: Vec<ParsedSymbol> = Vec::new();
    let mut imports: Vec<ParsedImport> = Vec::new();

    // Track global block depth so nested closures/locals inside functions aren't treated as top-level.
    let mut block_state = LuauBlockState::new();

    for idx in 0..usable_len {
        let orig_line = orig_lines[idx];
        let masked_line = masked_lines[idx];
        let line_num = (idx + 1) as u32;
        let trimmed_masked = masked_line.trim();

        if !trimmed_masked.is_empty() {
            // 1. Imports
            extract_require_args_from_line(orig_line, masked_line, line_num, &mut imports);

            // 2. Symbols (top-level / structural_depth == 0)
            if block_state.structural_depth() == 0 {
                if let Some(cap) = re_luau_type().captures(masked_line) {
                    let is_public = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let end_idx = find_luau_type_end(&masked_lines, idx);
                    let sig = clean_signature(orig_line, 180);
                    let doc = extract_doc_comment(&orig_lines, idx, &["---", "--"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: name,
                        kind: SymbolKind::TypeAlias,
                        parent: None,
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public,
                    });
                } else if let Some(cap) = re_luau_method().captures(masked_line) {
                    let mod_name = cap[1].to_string();
                    let sep = &cap[2];
                    let func_name = cap[3].to_string();
                    let qname = format!("{mod_name}{sep}{func_name}");
                    let end_idx = find_luau_block_end(&masked_lines, idx);
                    let sig = clean_signature(orig_line, 180);
                    let doc = extract_doc_comment(&orig_lines, idx, &["---", "--"]);
                    symbols.push(ParsedSymbol {
                        name: func_name,
                        qualified_name: qname,
                        kind: SymbolKind::Method,
                        parent: Some(mod_name),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: true,
                    });
                } else if let Some(cap) = re_luau_func().captures(masked_line) {
                    let is_local = cap.get(1).is_some();
                    let name = cap[2].to_string();
                    let end_idx = find_luau_block_end(&masked_lines, idx);
                    let sig = clean_signature(orig_line, 180);
                    let doc = extract_doc_comment(&orig_lines, idx, &["---", "--"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: name,
                        kind: SymbolKind::Function,
                        parent: None,
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: !is_local,
                    });
                } else if let Some(cap) = re_luau_table_func().captures(masked_line) {
                    let mod_name = cap[1].to_string();
                    let func_name = cap[2].to_string();
                    let qname = format!("{mod_name}.{func_name}");
                    let end_idx = find_luau_block_end(&masked_lines, idx);
                    let sig = clean_signature(orig_line, 180);
                    let doc = extract_doc_comment(&orig_lines, idx, &["---", "--"]);
                    symbols.push(ParsedSymbol {
                        name: func_name,
                        qualified_name: qname,
                        kind: SymbolKind::Method,
                        parent: Some(mod_name),
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: (end_idx + 1) as u32,
                        is_public: true,
                    });
                } else if let Some(cap) = re_luau_module_table().captures(masked_line) {
                    let name = cap[1].to_string();
                    let is_public = returned_names.contains(&name);
                    let sig = clean_signature(orig_line, 180);
                    let doc = extract_doc_comment(&orig_lines, idx, &["---", "--"]);
                    symbols.push(ParsedSymbol {
                        name: name.clone(),
                        qualified_name: name,
                        kind: SymbolKind::Module,
                        parent: None,
                        signature: sig,
                        doc,
                        start_line: line_num,
                        end_line: line_num,
                        is_public,
                    });
                }
            }

            // 3. Advance global Luau block depth
            block_state.feed_line(masked_line);
        }
    }

    let refs: Vec<ParsedRef> = extract_refs(&masked_lines, &symbols, LUAU_KEYWORDS);
    let is_entry_point = is_luau_entry_path(rel_path);

    ParseOutput {
        language: Language::Luau,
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
    fn parses_luau_types_methods_requires_and_inline_if() {
        let src = r#"--- Module summary doc.
local Replicated = require(game:GetService("ReplicatedStorage").Shared.Core)
local Helper = require("./helper")
local Quoted = require './quoted'
-- local Commented = require("./ignored")
local Str = `require("./ignored_interp")`

export type Config = {
    enabled: boolean,
    retries: number,
}

local Module = {}

local function private_fn(x: number): number
    local label = if x > 0 then "pos" else "neg"
    for i = 1, 3 do
        if i == 2 then
            local inner = function() end
        end
    end
    return x
end

function Module:init(cfg: Config)
    local ok = if cfg.enabled then true elseif cfg.retries > 0 then true else false
    if ok then
        private_fn(1)
    end
end

Module.step = function(dt: number)
    Helper.tick(dt)
end

return Module
"#;
        let out = parse_luau("src/init.luau", src);
        assert!(out.is_entry_point);
        assert_eq!(out.module_doc.as_deref(), Some("Module summary doc."));

        let imps: Vec<&str> = out.imports.iter().map(|i| i.raw_target.as_str()).collect();
        assert!(imps.contains(&"game:GetService(\"ReplicatedStorage\").Shared.Core"));
        assert!(imps.contains(&"./helper"));
        assert!(imps.contains(&"./quoted"));
        assert!(!imps.contains(&"./ignored"));
        assert!(!imps.contains(&"./ignored_interp"));

        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Config" && s.kind == SymbolKind::TypeAlias && s.is_public));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "Module" && s.kind == SymbolKind::Module && s.is_public));
        assert!(out
            .symbols
            .iter()
            .any(|s| s.name == "private_fn" && s.kind == SymbolKind::Function && !s.is_public));
        assert!(!out.symbols.iter().any(|s| s.name == "inner"));

        let init_m = out
            .symbols
            .iter()
            .find(|s| s.qualified_name == "Module:init")
            .expect("Module:init");
        assert_eq!(init_m.kind, SymbolKind::Method);
        assert_eq!(init_m.parent.as_deref(), Some("Module"));
        assert_eq!(init_m.end_line - init_m.start_line, 5);

        let step_m = out
            .symbols
            .iter()
            .find(|s| s.qualified_name == "Module.step")
            .expect("Module.step");
        assert_eq!(step_m.kind, SymbolKind::Method);
        assert_eq!(step_m.parent.as_deref(), Some("Module"));
    }
}
