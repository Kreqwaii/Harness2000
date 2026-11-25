use crate::db::{CacheDb, RefRecord};
use crate::model::{FileRecord, ImportRecord, Language, NoteRecord, SymbolKind, SymbolRecord};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ResolvedTarget {
    File(FileRecord),
    Symbol(SymbolRecord),
    Ambiguous {
        query: String,
        files: Vec<FileRecord>,
        symbols: Vec<SymbolRecord>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactNode {
    pub file_path: String,
    pub symbol_name: Option<String>,
    pub depth: usize,
    pub relation: String,
    pub line: Option<u32>,
    pub rank: f64,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactResult {
    pub root_label: String,
    pub root_file: String,
    pub direct_count: usize,
    pub transitive_count: usize,
    pub nodes: Vec<ImpactNode>,
    pub notes: Vec<NoteRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceHop {
    pub file_path: String,
    pub symbol_name: Option<String>,
    pub via: String,
    pub line: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceResult {
    pub from: String,
    pub to: String,
    pub found: bool,
    pub direction: String,
    pub hops: Vec<TraceHop>,
}

const JS_TS_EXTS: &[&str] = &[
    ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".d.ts",
];
const JS_TS_ENTRIES: &[&str] = &[
    "index.ts",
    "index.tsx",
    "index.mts",
    "index.cts",
    "index.js",
    "index.jsx",
    "index.mjs",
    "index.cjs",
];

const GENERAL_EXTS: &[&str] = &[
    ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".h", ".hpp", ".c", ".cpp", ".rs", ".py",
    ".lua", ".luau",
];

const LUAU_EXTS: &[&str] = &[
    ".luau",
    ".lua",
    ".server.luau",
    ".client.luau",
    ".server.lua",
    ".client.lua",
];

const LUAU_ENTRIES: &[&str] = &[
    "init.luau",
    "init.lua",
    "init.server.luau",
    "init.client.luau",
    "init.server.lua",
    "init.client.lua",
];

const ENTRY_FILENAMES: &[&str] = &[
    "mod.rs",
    "lib.rs",
    "main.rs",
    "index.ts",
    "index.tsx",
    "index.mts",
    "index.cts",
    "index.js",
    "index.jsx",
    "index.mjs",
    "index.cjs",
    "__init__.py",
    "init.luau",
    "init.lua",
    "init.server.luau",
    "init.client.luau",
    "init.server.lua",
    "init.client.lua",
    "index.html",
    "index.css",
    "cmakelists.txt",
];

/// Returns `true` if `path` looks like a test, spec, or stress-testing file.
pub fn is_test_path(path: &str) -> bool {
    let norm = normalize_path(path);
    let lower = norm.to_ascii_lowercase();

    if lower.contains("__tests__")
        || lower.contains("stress_tester")
        || lower.starts_with("tests/")
        || lower.contains("/tests/")
        || lower.starts_with("test/")
        || lower.contains("/test/")
        || lower.starts_with("spec/")
        || lower.contains("/spec/")
    {
        return true;
    }

    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    for &seg in parts.iter().take(parts.len().saturating_sub(1)) {
        let seg_l = seg.to_ascii_lowercase();
        if matches!(
            seg_l.as_str(),
            "test" | "tests" | "spec" | "specs" | "__tests__" | "__test__"
        ) {
            return true;
        }
    }

    if let Some(&fname) = parts.last() {
        let fname_l = fname.to_ascii_lowercase();
        if fname_l.contains(".test.")
            || fname_l.contains(".spec.")
            || fname_l.contains(".tests.")
            || fname_l.contains(".specs.")
            || fname_l.starts_with("test_")
            || fname_l.starts_with("spec_")
            || fname_l.starts_with("tests_")
        {
            return true;
        }
        let stem = strip_file_stem(fname);
        for word in split_camel_and_delims(stem) {
            let wl = word.to_ascii_lowercase();
            if matches!(wl.as_str(), "test" | "tests" | "spec" | "specs") {
                return true;
            }
        }
    }

    false
}

/// Rebuilds resolved import edges and file-level PageRank scores in the database.
pub fn rebuild_graph_metrics(db: &mut CacheDb) -> Result<(), String> {
    let files = db.list_files()?;
    if files.is_empty() {
        return Ok(());
    }

    let raw_imports = db.list_raw_imports()?;
    let symbols = db.list_symbols()?;
    let refs = db.list_all_refs()?;

    let index = RepoIndex::build(&files, &symbols);

    let mut updates: Vec<(i64, Option<i64>)> = Vec::with_capacity(raw_imports.len());
    let mut unique_import_edges: HashSet<(usize, usize)> = HashSet::new();

    for (import_id, from_file_id, _from_path, raw_target, _line) in &raw_imports {
        let resolved_id = index.resolve_import(*from_file_id, raw_target);
        updates.push((*import_id, resolved_id));

        if let Some(to_id) = resolved_id {
            if let (Some(&u), Some(&v)) =
                (index.id_to_idx.get(from_file_id), index.id_to_idx.get(&to_id))
            {
                if u != v {
                    unique_import_edges.insert((u, v));
                }
            }
        }
    }

    db.update_resolved_imports(&updates)?;

    // Build symbol -> defining file indices (deduplicated per symbol name).
    let mut def_files_exact: HashMap<&str, Vec<usize>> = HashMap::new();
    for sym in &symbols {
        if sym.kind == SymbolKind::Impl {
            continue;
        }
        if let Some(&f_idx) = index.id_to_idx.get(&sym.file_id) {
            let list = def_files_exact.entry(sym.name.as_str()).or_default();
            if !list.contains(&f_idx) {
                list.push(f_idx);
            }
        }
    }

    let n = files.len();
    let mut edge_weights: Vec<HashMap<usize, f64>> = vec![HashMap::new(); n];

    for (u, v) in unique_import_edges {
        *edge_weights[u].entry(v).or_insert(0.0) += 2.0;
    }

    let mut seen_file_ref: HashSet<(usize, &str)> = HashSet::new();
    for r in &refs {
        if is_generic_pagerank_ref_name(r.target_name.as_str()) {
            continue;
        }
        let Some(&u) = index.id_to_idx.get(&r.from_file_id) else {
            continue;
        };
        if !seen_file_ref.insert((u, r.target_name.as_str())) {
            continue;
        }
        let Some(def_list) = def_files_exact.get(r.target_name.as_str()) else {
            continue;
        };
        let other_files: Vec<usize> = def_list.iter().copied().filter(|&f| f != u).collect();
        let def_count = other_files.len();
        if (1..=3).contains(&def_count) {
            let w = 0.25 / (def_count as f64);
            for v in other_files {
                *edge_weights[u].entry(v).or_insert(0.0) += w;
            }
        }
    }

    let adj: Vec<Vec<(usize, f64)>> = edge_weights
        .into_iter()
        .map(|m| m.into_iter().collect())
        .collect();
    let out_weight: Vec<f64> = adj
        .iter()
        .map(|edges| edges.iter().map(|&(_, w)| w).sum())
        .collect();

    let damping = 0.85_f64;
    let n_f = n as f64;
    let base_teleport = (1.0 - damping) / n_f;
    let mut ranks = vec![1.0 / n_f; n];

    for _ in 0..20 {
        let dangling_sum: f64 = (0..n)
            .filter(|&u| out_weight[u] <= 0.0)
            .map(|u| ranks[u])
            .sum();
        let dangling_contrib = damping * dangling_sum / n_f;

        let mut next = vec![base_teleport + dangling_contrib; n];
        for u in 0..n {
            let ow = out_weight[u];
            if ow > 0.0 {
                let factor = damping * ranks[u] / ow;
                for &(v, w) in &adj[u] {
                    next[v] += factor * w;
                }
            }
        }
        ranks = next;
    }

    let max_rank = ranks.iter().copied().fold(0.0_f64, f64::max);
    let rank_updates: Vec<(i64, f64)> = if max_rank > 0.0 {
        files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.id, ranks[i] / max_rank))
            .collect()
    } else {
        files.iter().map(|f| (f.id, 0.0)).collect()
    };

    db.update_file_ranks(&rank_updates)?;
    Ok(())
}

fn is_generic_pagerank_ref_name(name: &str) -> bool {
    matches!(
        name,
        "new"
            | "default"
            | "from"
            | "into"
            | "run"
            | "init"
            | "open"
            | "close"
            | "read"
            | "write"
            | "get"
            | "set"
            | "start"
            | "stop"
            | "send"
            | "recv"
            | "load"
            | "save"
            | "parse"
            | "format"
            | "build"
            | "create"
            | "delete"
            | "update"
            | "list"
            | "find"
            | "check"
            | "reset"
            | "clear"
            | "clone"
            | "drop"
            | "fmt"
            | "log"
            | "error"
            | "config"
            | "status"
            | "state"
            | "result"
            | "value"
            | "data"
            | "info"
            | "item"
            | "node"
            | "name"
            | "main"
            | "test"
            | "setup"
    )
}

/// Resolves a user query (`file:symbol`, file path, path suffix, or symbol name) to a target.
pub fn resolve_target(db: &CacheDb, target: &str) -> Result<ResolvedTarget, String> {
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err("Target query cannot be empty".to_string());
    }

    let files = db.list_files()?;

    // 1. Check `file:symbol` syntax (or `file:` / `symbol:` prefix).
    if let Some((left, right)) = split_file_symbol(trimmed) {
        let left_lower = left.to_ascii_lowercase();
        let left_looks_like_path = left.contains('/')
            || left.contains('\\')
            || left.contains('.')
            || !match_files_by_query(&files, left).is_empty();

        if left_looks_like_path {
            let matching_files = match_files_by_query(&files, left);
            if matching_files.is_empty() {
                return Err(format!(
                    "No file matching '{}' found for target '{}'",
                    left, trimmed
                ));
            }

            let mut matched_syms = Vec::new();
            for f in &matching_files {
                let syms = db.list_symbols_for_file(f.id)?;
                matched_syms.extend(filter_symbols_by_name(&syms, right));
            }

            if matched_syms.is_empty() {
                return Err(format!(
                    "No symbol '{}' found in file matching '{}'",
                    right, left
                ));
            }

            return Ok(pick_best_symbol_resolution(trimmed, matched_syms, matching_files));
        } else if left_lower == "file" {
            let matching_files = match_files_by_query(&files, right);
            if matching_files.is_empty() {
                return Err(format!("No file matching '{}' found", right));
            }
            return Ok(pick_best_file_resolution(right, matching_files));
        } else if left_lower == "symbol" {
            let syms = db.find_symbols_by_name(right)?;
            if syms.is_empty() {
                return Err(format!("No symbol matching '{}' found", right));
            }
            return Ok(pick_best_symbol_resolution(right, syms, Vec::new()));
        }
    }

    // 2. General match against files and symbols.
    let norm = normalize_path(trimmed);
    let matching_files = match_files_by_query(&files, trimmed);
    let sym_matches = db.find_symbols_by_name(trimmed)?;

    if matching_files.is_empty() && sym_matches.is_empty() {
        return Err(format!(
            "Target '{}' did not match any indexed file or symbol",
            trimmed
        ));
    }

    if !matching_files.is_empty() && sym_matches.is_empty() {
        return Ok(pick_best_file_resolution(trimmed, matching_files));
    }

    if matching_files.is_empty() && !sym_matches.is_empty() {
        return Ok(pick_best_symbol_resolution(trimmed, sym_matches, Vec::new()));
    }

    // Both files and symbols matched: check if query is clearly an exact file path (e.g. `src/db.rs` or `db.rs`).
    let exact_file_ci: Vec<FileRecord> = matching_files
        .iter()
        .filter(|f| f.path.eq_ignore_ascii_case(&norm))
        .cloned()
        .collect();
    if exact_file_ci.len() == 1 {
        return Ok(ResolvedTarget::File(exact_file_ci.into_iter().next().unwrap()));
    }

    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains('.') {
        return Ok(pick_best_file_resolution(trimmed, matching_files));
    }

    // Bare name matched both filename (e.g. `Makefile` or extensionless file) and symbol(s).
    let primary_syms = collapse_primary_symbols(sym_matches.clone());
    if exact_file_ci.is_empty() {
        // Only suffix filename matched vs symbol -> prefer unique exact symbol if unique.
        if let Some(unique_sym) = pick_unique_exact_symbol(&primary_syms, trimmed) {
            if matching_files.iter().all(|f| !file_name_of(&f.path).eq_ignore_ascii_case(&norm)) {
                return Ok(ResolvedTarget::Symbol(unique_sym));
            }
        }
    }

    Ok(ResolvedTarget::Ambiguous {
        query: trimmed.to_string(),
        files: matching_files,
        symbols: primary_syms,
    })
}

/// Computes direct and transitive reverse-dependency impact for a file or symbol.
pub fn compute_impact(
    db: &CacheDb,
    target: &str,
    max_depth: usize,
) -> Result<ImpactResult, String> {
    let max_depth = max_depth.clamp(1, 6);
    let resolved = resolve_target(db, target)?;

    let files = db.list_files()?;
    let symbols = db.list_symbols()?;
    let imports = db.list_imports()?;
    let refs = db.list_all_refs()?;

    let file_by_id: HashMap<i64, &FileRecord> = files.iter().map(|f| (f.id, f)).collect();
    let mut rev_imports: HashMap<i64, Vec<&ImportRecord>> = HashMap::new();
    for imp in &imports {
        if let Some(target_id) = imp.resolved_file_id {
            if target_id != imp.from_file_id {
                rev_imports.entry(target_id).or_default().push(imp);
            }
        }
    }

    let mut symbols_by_file: HashMap<i64, Vec<&SymbolRecord>> = HashMap::new();
    let mut def_files_by_sym_lower: HashMap<String, HashSet<i64>> = HashMap::new();
    for sym in &symbols {
        symbols_by_file.entry(sym.file_id).or_default().push(sym);
        if sym.kind != SymbolKind::Impl {
            def_files_by_sym_lower
                .entry(sym.name.to_ascii_lowercase())
                .or_default()
                .insert(sym.file_id);
        }
    }

    let mut refs_by_target_lower: HashMap<String, Vec<&RefRecord>> = HashMap::new();
    for r in &refs {
        refs_by_target_lower
            .entry(r.target_name.to_ascii_lowercase())
            .or_default()
            .push(r);
    }

    let (root_label, root_file, root_file_id, root_symbol_opt): (
        String,
        String,
        i64,
        Option<SymbolRecord>,
    ) = match resolved {
        ResolvedTarget::File(f) => (f.path.clone(), f.path.clone(), f.id, None),
        ResolvedTarget::Symbol(s) => (s.qualified_name.clone(), s.file_path.clone(), s.file_id, Some(s)),
        ResolvedTarget::Ambiguous {
            query,
            files: amb_files,
            symbols: amb_syms,
        } => {
            return Err(format_ambiguous_error(&query, &amb_files, &amb_syms));
        }
    };

    // Map `(file_path, symbol_name)` -> best ImpactNode (minimum depth).
    let mut node_map: HashMap<(String, Option<String>), ImpactNode> = HashMap::new();
    let mut visited_file_depth: HashMap<i64, usize> = HashMap::new();
    visited_file_depth.insert(root_file_id, 0);

    let mut frontier: Vec<i64> = Vec::new();
    let mut frontier_set: HashSet<i64> = HashSet::new();

    if let Some(ref sym) = root_symbol_opt {
        // Hop 1 for Symbol: refs to symbol.name (and qualified_name) + files importing symbol.file_id.
        let name_lower = sym.name.to_ascii_lowercase();
        let qname_lower = sym.qualified_name.to_ascii_lowercase();
        let def_count = def_files_by_sym_lower
            .get(&name_lower)
            .map(HashSet::len)
            .unwrap_or(0);

        // Precompute files that import sym.file_id or reference sym.parent (for disambiguating ultra-common method names like `new`).
        let importers_of_root: HashSet<i64> = rev_imports
            .get(&sym.file_id)
            .map(|v| v.iter().map(|i| i.from_file_id).collect())
            .unwrap_or_default();
        let parent_ref_files: HashSet<i64> = sym
            .parent
            .as_ref()
            .and_then(|p| refs_by_target_lower.get(&p.to_ascii_lowercase()))
            .map(|v| v.iter().map(|r| r.from_file_id).collect())
            .unwrap_or_default();

        let mut hop1_refs: Vec<&RefRecord> = Vec::new();
        if let Some(list) = refs_by_target_lower.get(&name_lower) {
            hop1_refs.extend(list.iter().copied());
        }
        if qname_lower != name_lower {
            if let Some(list) = refs_by_target_lower.get(&qname_lower) {
                hop1_refs.extend(list.iter().copied());
            }
        }

        for r in hop1_refs {
            // Skip occurrences inside the target symbol itself.
            if r.from_file_id == sym.file_id
                && (r.from_symbol.as_deref() == Some(sym.qualified_name.as_str())
                    || (r.line >= sym.start_line && r.line <= sym.end_line))
            {
                continue;
            }
            // If this is a method name defined across many files (e.g. `new`, `from`), filter to likely callers.
            if sym.parent.is_some()
                && def_count > 5
                && r.from_file_id != sym.file_id
                && !importers_of_root.contains(&r.from_file_id)
                && !parent_ref_files.contains(&r.from_file_id)
            {
                continue;
            }

            let rank = file_by_id
                .get(&r.from_file_id)
                .map(|f| f.rank)
                .unwrap_or(0.0);
            insert_impact_node(
                &mut node_map,
                ImpactNode {
                    file_path: r.from_path.clone(),
                    symbol_name: r.from_symbol.clone(),
                    depth: 1,
                    relation: format!("refs {}", sym.name),
                    line: Some(r.line),
                    rank,
                    is_test: is_test_path(&r.from_path),
                },
            );

            if r.from_file_id != sym.file_id && !visited_file_depth.contains_key(&r.from_file_id) {
                visited_file_depth.insert(r.from_file_id, 1);
                if frontier_set.insert(r.from_file_id) {
                    frontier.push(r.from_file_id);
                }
            }
        }

        if let Some(imps) = rev_imports.get(&sym.file_id) {
            for imp in imps {
                let rank = file_by_id
                    .get(&imp.from_file_id)
                    .map(|f| f.rank)
                    .unwrap_or(0.0);
                insert_impact_node(
                    &mut node_map,
                    ImpactNode {
                        file_path: imp.from_path.clone(),
                        symbol_name: None,
                        depth: 1,
                        relation: format!("imports {}", sym.file_path),
                        line: Some(imp.line),
                        rank,
                        is_test: is_test_path(&imp.from_path),
                    },
                );
                if !visited_file_depth.contains_key(&imp.from_file_id) {
                    visited_file_depth.insert(imp.from_file_id, 1);
                    if frontier_set.insert(imp.from_file_id) {
                        frontier.push(imp.from_file_id);
                    }
                }
            }
        }
    } else {
        // Hop 1 for File: direct importers + files referencing public symbols defined in root_file_id.
        if let Some(imps) = rev_imports.get(&root_file_id) {
            for imp in imps {
                let rank = file_by_id
                    .get(&imp.from_file_id)
                    .map(|f| f.rank)
                    .unwrap_or(0.0);
                insert_impact_node(
                    &mut node_map,
                    ImpactNode {
                        file_path: imp.from_path.clone(),
                        symbol_name: None,
                        depth: 1,
                        relation: format!("imports {}", root_file),
                        line: Some(imp.line),
                        rank,
                        is_test: is_test_path(&imp.from_path),
                    },
                );
                if !visited_file_depth.contains_key(&imp.from_file_id) {
                    visited_file_depth.insert(imp.from_file_id, 1);
                    if frontier_set.insert(imp.from_file_id) {
                        frontier.push(imp.from_file_id);
                    }
                }
            }
        }

        if let Some(file_syms) = symbols_by_file.get(&root_file_id) {
            for s in file_syms {
                if !s.is_public || s.kind == SymbolKind::Impl {
                    continue;
                }
                let sym_lower = s.name.to_ascii_lowercase();
                let def_count = def_files_by_sym_lower
                    .get(&sym_lower)
                    .map(HashSet::len)
                    .unwrap_or(0);
                if def_count == 0 || def_count > 3 {
                    continue;
                }
                if let Some(ref_list) = refs_by_target_lower.get(&sym_lower) {
                    for r in ref_list {
                        if r.from_file_id == root_file_id {
                            continue;
                        }
                        let rank = file_by_id
                            .get(&r.from_file_id)
                            .map(|f| f.rank)
                            .unwrap_or(0.0);
                        insert_impact_node(
                            &mut node_map,
                            ImpactNode {
                                file_path: r.from_path.clone(),
                                symbol_name: r.from_symbol.clone(),
                                depth: 1,
                                relation: format!("refs {}", s.name),
                                line: Some(r.line),
                                rank,
                                is_test: is_test_path(&r.from_path),
                            },
                        );
                        if !visited_file_depth.contains_key(&r.from_file_id) {
                            visited_file_depth.insert(r.from_file_id, 1);
                            if frontier_set.insert(r.from_file_id) {
                                frontier.push(r.from_file_id);
                            }
                        }
                    }
                }
            }
        }
    }

    // Hops 2..=max_depth
    let is_symbol_root = root_symbol_opt.is_some();
    for depth in 2..=max_depth {
        if frontier.is_empty() {
            break;
        }
        let mut next_frontier: Vec<i64> = Vec::new();
        let mut next_frontier_set: HashSet<i64> = HashSet::new();

        for cur_id in frontier {
            let cur_path = file_by_id
                .get(&cur_id)
                .map(|f| f.path.as_str())
                .unwrap_or("");

            // Reverse file imports
            if let Some(imps) = rev_imports.get(&cur_id) {
                for imp in imps {
                    let prev_d = visited_file_depth.get(&imp.from_file_id).copied();
                    if prev_d.is_some_and(|d| d < depth) {
                        continue;
                    }
                    let rank = file_by_id
                        .get(&imp.from_file_id)
                        .map(|f| f.rank)
                        .unwrap_or(0.0);
                    insert_impact_node(
                        &mut node_map,
                        ImpactNode {
                            file_path: imp.from_path.clone(),
                            symbol_name: None,
                            depth,
                            relation: format!("imports {}", cur_path),
                            line: Some(imp.line),
                            rank,
                            is_test: is_test_path(&imp.from_path),
                        },
                    );
                    if prev_d.is_none() {
                        visited_file_depth.insert(imp.from_file_id, depth);
                        if next_frontier_set.insert(imp.from_file_id) {
                            next_frontier.push(imp.from_file_id);
                        }
                    }
                }
            }

            // For symbol-rooted impact, also traverse reverse symbol refs of impacted files.
            if is_symbol_root {
                if let Some(cur_syms) = symbols_by_file.get(&cur_id) {
                    let sym_count = cur_syms.len();
                    for s in cur_syms {
                        if s.kind == SymbolKind::Impl || (!s.is_public && sym_count > 8) {
                            continue;
                        }
                        let sym_lower = s.name.to_ascii_lowercase();
                        let def_count = def_files_by_sym_lower
                            .get(&sym_lower)
                            .map(HashSet::len)
                            .unwrap_or(0);
                        if def_count == 0 || def_count > 3 {
                            continue;
                        }
                        if let Some(ref_list) = refs_by_target_lower.get(&sym_lower) {
                            for r in ref_list {
                                if r.from_file_id == cur_id {
                                    continue;
                                }
                                let prev_d = visited_file_depth.get(&r.from_file_id).copied();
                                if prev_d.is_some_and(|d| d < depth) {
                                    continue;
                                }
                                let rank = file_by_id
                                    .get(&r.from_file_id)
                                    .map(|f| f.rank)
                                    .unwrap_or(0.0);
                                insert_impact_node(
                                    &mut node_map,
                                    ImpactNode {
                                        file_path: r.from_path.clone(),
                                        symbol_name: r.from_symbol.clone(),
                                        depth,
                                        relation: format!("refs {}", s.name),
                                        line: Some(r.line),
                                        rank,
                                        is_test: is_test_path(&r.from_path),
                                    },
                                );
                                if prev_d.is_none() {
                                    visited_file_depth.insert(r.from_file_id, depth);
                                    if next_frontier_set.insert(r.from_file_id) {
                                        next_frontier.push(r.from_file_id);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        frontier = next_frontier;
    }

    let mut nodes: Vec<ImpactNode> = node_map.into_values().collect();
    nodes.sort_by(|a, b| {
        a.depth
            .cmp(&b.depth)
            .then_with(|| b.rank.total_cmp(&a.rank))
            .then_with(|| a.file_path.cmp(&b.file_path))
            .then_with(|| a.symbol_name.cmp(&b.symbol_name))
            .then_with(|| a.line.cmp(&b.line))
    });

    let direct_count = nodes.iter().filter(|n| n.depth == 1).count();
    let transitive_count = nodes.iter().filter(|n| n.depth > 1).count();

    let notes = collect_impact_notes(
        db,
        &root_file,
        &root_label,
        root_symbol_opt.as_ref(),
        &nodes,
        &symbols_by_file,
        root_file_id,
    )?;

    Ok(ImpactResult {
        root_label,
        root_file,
        direct_count,
        transitive_count,
        nodes,
        notes,
    })
}

/// Finds the shortest dependency path between `from` and `to`.
pub fn trace_shortest_path(
    db: &CacheDb,
    from: &str,
    to: &str,
    undirected: bool,
) -> Result<TraceResult, String> {
    let from_res = resolve_target(db, from)?;
    let to_res = resolve_target(db, to)?;

    let (from_file_id, from_path, from_sym, from_line) = extract_trace_endpoint(from_res)?;
    let (to_file_id, to_path, to_sym, to_line) = extract_trace_endpoint(to_res)?;

    let from_label = match &from_sym {
        Some(s) => format!("{}:{}", from_path, s),
        None => from_path.clone(),
    };
    let to_label = match &to_sym {
        Some(s) => format!("{}:{}", to_path, s),
        None => to_path.clone(),
    };

    if from_file_id == to_file_id {
        let dir = if undirected { "undirected" } else { "forward" };
        return Ok(TraceResult {
            from: from_label,
            to: to_label,
            found: true,
            direction: dir.to_string(),
            hops: vec![TraceHop {
                file_path: from_path,
                symbol_name: from_sym.or(to_sym),
                via: "same file".to_string(),
                line: from_line.or(to_line),
            }],
        });
    }

    let files = db.list_files()?;
    let imports = db.list_imports()?;
    let symbols = db.list_symbols()?;
    let refs = db.list_all_refs()?;

    let file_by_id: HashMap<i64, &FileRecord> = files.iter().map(|f| (f.id, f)).collect();

    #[derive(Clone)]
    struct GraphEdge {
        to: i64,
        via: String,
        line: Option<u32>,
        target_sym: Option<String>,
        is_import: bool,
    }

    let mut best_edge_by_pair: HashMap<(i64, i64), GraphEdge> = HashMap::new();

    for imp in &imports {
        let Some(target_id) = imp.resolved_file_id else {
            continue;
        };
        if imp.from_file_id == target_id {
            continue;
        }
        let candidate = GraphEdge {
            to: target_id,
            via: format!("import {}", imp.raw_target),
            line: Some(imp.line),
            target_sym: None,
            is_import: true,
        };
        best_edge_by_pair
            .entry((imp.from_file_id, target_id))
            .and_modify(|existing| {
                if !existing.is_import || candidate.line < existing.line {
                    *existing = candidate.clone();
                }
            })
            .or_insert(candidate);
    }

    let mut def_files_by_name: HashMap<&str, Vec<i64>> = HashMap::new();
    for sym in &symbols {
        if sym.kind == SymbolKind::Impl {
            continue;
        }
        let list = def_files_by_name.entry(sym.name.as_str()).or_default();
        if !list.contains(&sym.file_id) {
            list.push(sym.file_id);
        }
    }

    for r in &refs {
        let Some(def_list) = def_files_by_name.get(r.target_name.as_str()) else {
            continue;
        };
        let other_files: Vec<i64> = def_list
            .iter()
            .copied()
            .filter(|&f| f != r.from_file_id)
            .collect();
        if !(1..=3).contains(&other_files.len()) {
            continue;
        }
        for target_id in other_files {
            if best_edge_by_pair
                .get(&(r.from_file_id, target_id))
                .is_some_and(|e| e.is_import)
            {
                continue;
            }
            let candidate = GraphEdge {
                to: target_id,
                via: format!("ref {}", r.target_name),
                line: Some(r.line),
                target_sym: Some(r.target_name.clone()),
                is_import: false,
            };
            best_edge_by_pair
                .entry((r.from_file_id, target_id))
                .and_modify(|existing| {
                    if candidate.line < existing.line {
                        *existing = candidate.clone();
                    }
                })
                .or_insert(candidate);
        }
    }

    let mut fwd_adj: HashMap<i64, Vec<GraphEdge>> = HashMap::new();
    for ((u, _v), edge) in &best_edge_by_pair {
        fwd_adj.entry(*u).or_default().push(edge.clone());
    }
    for edges in fwd_adj.values_mut() {
        edges.sort_by(|a, b| {
            b.is_import
                .cmp(&a.is_import)
                .then_with(|| {
                    let pa = file_by_id.get(&a.to).map(|f| f.path.as_str()).unwrap_or("");
                    let pb = file_by_id.get(&b.to).map(|f| f.path.as_str()).unwrap_or("");
                    pa.cmp(pb)
                })
                .then_with(|| a.line.cmp(&b.line))
        });
    }

    #[derive(Clone)]
    struct BfsStep {
        to: i64,
        via: String,
        line: Option<u32>,
        symbol_name: Option<String>,
        is_forward: bool,
        is_import: bool,
    }

    fn run_bfs(
        start: i64,
        goal: i64,
        adj: &HashMap<i64, Vec<BfsStep>>,
    ) -> Option<Vec<(i64, BfsStep)>> {
        let mut queue: VecDeque<i64> = VecDeque::new();
        let mut parent: HashMap<i64, (i64, BfsStep)> = HashMap::new();
        let mut visited: HashSet<i64> = HashSet::new();

        visited.insert(start);
        queue.push_back(start);

        while let Some(cur) = queue.pop_front() {
            if cur == goal {
                let mut chain = Vec::new();
                let mut cursor = goal;
                while cursor != start {
                    let (prev, step) = parent.get(&cursor)?.clone();
                    chain.push((cursor, step));
                    cursor = prev;
                }
                chain.reverse();
                return Some(chain);
            }
            if let Some(edges) = adj.get(&cur) {
                for edge in edges {
                    if visited.insert(edge.to) {
                        parent.insert(edge.to, (cur, edge.clone()));
                        queue.push_back(edge.to);
                    }
                }
            }
        }
        None
    }

    if undirected {
        let mut undir_adj: HashMap<i64, Vec<BfsStep>> = HashMap::new();
        for (u, edges) in &fwd_adj {
            for e in edges {
                undir_adj.entry(*u).or_default().push(BfsStep {
                    to: e.to,
                    via: e.via.clone(),
                    line: e.line,
                    symbol_name: e.target_sym.clone(),
                    is_forward: true,
                    is_import: e.is_import,
                });
                undir_adj.entry(e.to).or_default().push(BfsStep {
                    to: *u,
                    via: format!("<- {}", e.via),
                    line: e.line,
                    symbol_name: e.target_sym.clone(),
                    is_forward: false,
                    is_import: e.is_import,
                });
            }
        }
        for edges in undir_adj.values_mut() {
            edges.sort_by(|a, b| {
                b.is_forward
                    .cmp(&a.is_forward)
                    .then_with(|| b.is_import.cmp(&a.is_import))
                    .then_with(|| {
                        let pa = file_by_id.get(&a.to).map(|f| f.path.as_str()).unwrap_or("");
                        let pb = file_by_id.get(&b.to).map(|f| f.path.as_str()).unwrap_or("");
                        pa.cmp(pb)
                    })
                    .then_with(|| a.line.cmp(&b.line))
            });
        }

        if let Some(chain) = run_bfs(from_file_id, to_file_id, &undir_adj) {
            let hops = build_trace_hops(
                &from_path,
                from_sym,
                from_line,
                to_sym,
                &chain
                    .into_iter()
                    .map(|(nid, st)| (nid, st.via, st.line, st.symbol_name))
                    .collect::<Vec<_>>(),
                &file_by_id,
            );
            return Ok(TraceResult {
                from: from_label,
                to: to_label,
                found: true,
                direction: "undirected".to_string(),
                hops,
            });
        }

        return Ok(TraceResult {
            from: from_label,
            to: to_label,
            found: false,
            direction: "undirected".to_string(),
            hops: Vec::new(),
        });
    }

    let mut step_fwd: HashMap<i64, Vec<BfsStep>> = HashMap::new();
    for (u, edges) in &fwd_adj {
        step_fwd.insert(
            *u,
            edges
                .iter()
                .map(|e| BfsStep {
                    to: e.to,
                    via: e.via.clone(),
                    line: e.line,
                    symbol_name: e.target_sym.clone(),
                    is_forward: true,
                    is_import: e.is_import,
                })
                .collect(),
        );
    }

    if let Some(chain) = run_bfs(from_file_id, to_file_id, &step_fwd) {
        let hops = build_trace_hops(
            &from_path,
            from_sym,
            from_line,
            to_sym,
            &chain
                .into_iter()
                .map(|(nid, st)| (nid, st.via, st.line, st.symbol_name))
                .collect::<Vec<_>>(),
            &file_by_id,
        );
        return Ok(TraceResult {
            from: from_label,
            to: to_label,
            found: true,
            direction: "forward".to_string(),
            hops,
        });
    }

    if let Some(chain) = run_bfs(to_file_id, from_file_id, &step_fwd) {
        let hops = build_trace_hops(
            &to_path,
            to_sym,
            to_line,
            from_sym,
            &chain
                .into_iter()
                .map(|(nid, st)| (nid, st.via, st.line, st.symbol_name))
                .collect::<Vec<_>>(),
            &file_by_id,
        );
        return Ok(TraceResult {
            from: from_label,
            to: to_label,
            found: true,
            direction: "reverse".to_string(),
            hops,
        });
    }

    Ok(TraceResult {
        from: from_label,
        to: to_label,
        found: false,
        direction: "none".to_string(),
        hops: Vec::new(),
    })
}

fn build_trace_hops(
    start_path: &str,
    start_sym: Option<String>,
    start_line: Option<u32>,
    end_sym: Option<String>,
    chain: &[(i64, String, Option<u32>, Option<String>)],
    file_by_id: &HashMap<i64, &FileRecord>,
) -> Vec<TraceHop> {
    let mut hops = Vec::with_capacity(chain.len() + 1);
    hops.push(TraceHop {
        file_path: start_path.to_string(),
        symbol_name: start_sym,
        via: "start".to_string(),
        line: start_line,
    });

    let last_idx = chain.len().saturating_sub(1);
    for (idx, (file_id, via, line, step_sym)) in chain.iter().enumerate() {
        let path = file_by_id
            .get(file_id)
            .map(|f| f.path.clone())
            .unwrap_or_default();
        let sym_name = if idx == last_idx {
            end_sym.clone().or_else(|| step_sym.clone())
        } else {
            step_sym.clone()
        };
        hops.push(TraceHop {
            file_path: path,
            symbol_name: sym_name,
            via: via.clone(),
            line: *line,
        });
    }

    hops
}

fn extract_trace_endpoint(
    res: ResolvedTarget,
) -> Result<(i64, String, Option<String>, Option<u32>), String> {
    match res {
        ResolvedTarget::File(f) => Ok((f.id, f.path, None, None)),
        ResolvedTarget::Symbol(s) => Ok((
            s.file_id,
            s.file_path,
            Some(s.qualified_name),
            Some(s.start_line),
        )),
        ResolvedTarget::Ambiguous {
            query,
            files,
            symbols,
        } => Err(format_ambiguous_error(&query, &files, &symbols)),
    }
}

fn format_ambiguous_error(
    query: &str,
    files: &[FileRecord],
    symbols: &[SymbolRecord],
) -> String {
    let mut examples: Vec<String> = Vec::new();
    for f in files.iter().take(3) {
        examples.push(f.path.clone());
    }
    for s in symbols.iter().take(4) {
        examples.push(format!("{}:{}", s.file_path, s.qualified_name));
    }
    format!(
        "Ambiguous target '{}': matched {} file(s) and {} symbol(s) (e.g. {})",
        query,
        files.len(),
        symbols.len(),
        examples.join(", ")
    )
}

fn insert_impact_node(
    map: &mut HashMap<(String, Option<String>), ImpactNode>,
    candidate: ImpactNode,
) {
    let key = (candidate.file_path.clone(), candidate.symbol_name.clone());
    match map.get_mut(&key) {
        Some(existing) => {
            let prefer_import = existing.depth == candidate.depth
                && candidate.relation.starts_with("imports ")
                && !existing.relation.starts_with("imports ");
            let earlier_line = existing.depth == candidate.depth
                && candidate.relation.starts_with("imports ")
                    == existing.relation.starts_with("imports ")
                && match (candidate.line, existing.line) {
                    (Some(cl), Some(el)) => cl < el,
                    (Some(_), None) => true,
                    _ => false,
                };
            if candidate.depth < existing.depth || prefer_import || earlier_line {
                *existing = candidate;
            }
        }
        None => {
            map.insert(key, candidate);
        }
    }
}

fn collect_impact_notes(
    db: &CacheDb,
    root_file: &str,
    root_label: &str,
    root_sym: Option<&SymbolRecord>,
    nodes: &[ImpactNode],
    symbols_by_file: &HashMap<i64, Vec<&SymbolRecord>>,
    root_file_id: i64,
) -> Result<Vec<NoteRecord>, String> {
    let all_notes = db.list_notes(None)?;
    if all_notes.is_empty() {
        return Ok(Vec::new());
    }

    let mut impacted_files: HashSet<String> = HashSet::new();
    impacted_files.insert(normalize_path(root_file).to_ascii_lowercase());
    for n in nodes {
        impacted_files.insert(normalize_path(&n.file_path).to_ascii_lowercase());
    }

    let mut impacted_symbols: HashSet<String> = HashSet::new();
    let mut impacted_pairs: HashSet<(String, String)> = HashSet::new();

    if let Some(s) = root_sym {
        let f_l = normalize_path(&s.file_path).to_ascii_lowercase();
        let n_l = s.name.to_ascii_lowercase();
        let q_l = s.qualified_name.to_ascii_lowercase();
        impacted_symbols.insert(n_l.clone());
        impacted_symbols.insert(q_l.clone());
        impacted_pairs.insert((f_l.clone(), n_l));
        impacted_pairs.insert((f_l, q_l));
    } else {
        impacted_symbols.insert(root_label.to_ascii_lowercase());
        if let Some(root_syms) = symbols_by_file.get(&root_file_id) {
            let f_l = normalize_path(root_file).to_ascii_lowercase();
            for s in root_syms {
                let n_l = s.name.to_ascii_lowercase();
                let q_l = s.qualified_name.to_ascii_lowercase();
                impacted_symbols.insert(n_l.clone());
                impacted_symbols.insert(q_l.clone());
                impacted_pairs.insert((f_l.clone(), n_l));
                impacted_pairs.insert((f_l.clone(), q_l));
            }
        }
    }

    for n in nodes {
        if let Some(ref sym_name) = n.symbol_name {
            let f_l = normalize_path(&n.file_path).to_ascii_lowercase();
            let s_l = sym_name.to_ascii_lowercase();
            impacted_symbols.insert(s_l.clone());
            impacted_pairs.insert((f_l, s_l));
        }
    }

    let mut collected = Vec::new();
    for note in all_notes {
        let raw_t = note.target.trim();
        if raw_t.is_empty() || raw_t.eq_ignore_ascii_case("repo") {
            continue;
        }
        let matched = if let Some(file_part) = raw_t.strip_prefix("file:") {
            let norm = normalize_path(file_part.trim()).to_ascii_lowercase();
            impacted_files.contains(&norm)
        } else if let Some(sym_part) = raw_t.strip_prefix("symbol:") {
            let sym_trim = sym_part.trim();
            if let Some((f_part, s_part)) = split_file_symbol(sym_trim) {
                let f_l = normalize_path(f_part).to_ascii_lowercase();
                let s_l = s_part.to_ascii_lowercase();
                impacted_pairs.contains(&(f_l.clone(), s_l)) || impacted_files.contains(&f_l)
            } else {
                impacted_symbols.contains(&sym_trim.to_ascii_lowercase())
            }
        } else if let Some((f_part, s_part)) = split_file_symbol(raw_t) {
            let f_l = normalize_path(f_part).to_ascii_lowercase();
            let s_l = s_part.to_ascii_lowercase();
            impacted_pairs.contains(&(f_l.clone(), s_l)) || impacted_files.contains(&f_l)
        } else {
            let norm_l = normalize_path(raw_t).to_ascii_lowercase();
            impacted_files.contains(&norm_l)
                || impacted_symbols.contains(&raw_t.to_ascii_lowercase())
        };

        if matched {
            collected.push(note);
        }
    }

    Ok(collected)
}

// ============================================================================
// Target resolution helpers
// ============================================================================

fn split_file_symbol(query: &str) -> Option<(&str, &str)> {
    let bytes = query.as_bytes();
    for i in (0..bytes.len()).rev() {
        if bytes[i] == b':' {
            let prev_colon = i > 0 && bytes[i - 1] == b':';
            let next_colon = i + 1 < bytes.len() && bytes[i + 1] == b':';
            if prev_colon || next_colon {
                continue;
            }
            if i == 1
                && bytes[0].is_ascii_alphabetic()
                && matches!(bytes.get(2), Some(b'/') | Some(b'\\'))
            {
                continue;
            }
            let left = query[..i].trim();
            let right = query[i + 1..].trim();
            if !left.is_empty() && !right.is_empty() {
                return Some((left, right));
            }
        }
    }
    None
}

fn match_files_by_query(files: &[FileRecord], query: &str) -> Vec<FileRecord> {
    let norm = normalize_path(query);
    if norm.is_empty() {
        return Vec::new();
    }
    let norm_lower = norm.to_ascii_lowercase();

    // 1. Exact path match (case-sensitive, then case-insensitive).
    let exact_cs: Vec<FileRecord> = files.iter().filter(|f| f.path == norm).cloned().collect();
    if !exact_cs.is_empty() {
        return exact_cs;
    }

    let exact_ci: Vec<FileRecord> = files
        .iter()
        .filter(|f| f.path.eq_ignore_ascii_case(&norm))
        .cloned()
        .collect();
    if !exact_ci.is_empty() {
        return exact_ci;
    }

    // 2. Segment-aligned path suffix match (e.g. `db.rs` -> `src/db.rs`, `parser/rust.rs` -> `src/parser/rust.rs`).
    let suffix_slash_cs = format!("/{norm}");
    let suffix_cs: Vec<FileRecord> = files
        .iter()
        .filter(|f| f.path == norm || f.path.ends_with(&suffix_slash_cs))
        .cloned()
        .collect();
    if !suffix_cs.is_empty() {
        return suffix_cs;
    }

    let suffix_slash_ci = format!("/{norm_lower}");
    files
        .iter()
        .filter(|f| {
            let pl = f.path.to_ascii_lowercase();
            pl == norm_lower || pl.ends_with(&suffix_slash_ci)
        })
        .cloned()
        .collect()
}

fn filter_symbols_by_name(syms: &[SymbolRecord], name_query: &str) -> Vec<SymbolRecord> {
    let q = name_query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let q_lower = q.to_ascii_lowercase();
    let suffix_colon = format!("::{q_lower}");
    let suffix_dot = format!(".{q_lower}");

    syms.iter()
        .filter(|s| {
            let nl = s.name.to_ascii_lowercase();
            let ql = s.qualified_name.to_ascii_lowercase();
            nl == q_lower
                || ql == q_lower
                || ql.ends_with(&suffix_colon)
                || ql.ends_with(&suffix_dot)
        })
        .cloned()
        .collect()
}

fn pick_best_file_resolution(query: &str, mut files: Vec<FileRecord>) -> ResolvedTarget {
    if files.len() == 1 {
        return ResolvedTarget::File(files.into_iter().next().unwrap());
    }
    let norm = normalize_path(query);
    let exact_cs: Vec<FileRecord> = files.iter().filter(|f| f.path == norm).cloned().collect();
    if exact_cs.len() == 1 {
        return ResolvedTarget::File(exact_cs.into_iter().next().unwrap());
    }
    let exact_ci: Vec<FileRecord> = files
        .iter()
        .filter(|f| f.path.eq_ignore_ascii_case(&norm))
        .cloned()
        .collect();
    if exact_ci.len() == 1 {
        return ResolvedTarget::File(exact_ci.into_iter().next().unwrap());
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    ResolvedTarget::Ambiguous {
        query: query.to_string(),
        files,
        symbols: Vec::new(),
    }
}

fn pick_best_symbol_resolution(
    query: &str,
    syms: Vec<SymbolRecord>,
    ambig_files: Vec<FileRecord>,
) -> ResolvedTarget {
    let primary = collapse_primary_symbols(syms);
    if primary.len() == 1 {
        return ResolvedTarget::Symbol(primary.into_iter().next().unwrap());
    }
    if let Some(unique) = pick_unique_exact_symbol(&primary, query) {
        return ResolvedTarget::Symbol(unique);
    }

    let mut sorted = primary;
    sorted.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    ResolvedTarget::Ambiguous {
        query: query.to_string(),
        files: ambig_files,
        symbols: sorted,
    }
}

/// Filters out `SymbolKind::Impl` when a primary definition (`Struct`, `Enum`, `Trait`, `Class`, etc.)
/// with the same `(file_id, name)` is also present.
fn collapse_primary_symbols(syms: Vec<SymbolRecord>) -> Vec<SymbolRecord> {
    let non_impl_keys: HashSet<(i64, String)> = syms
        .iter()
        .filter(|s| s.kind != SymbolKind::Impl)
        .map(|s| (s.file_id, s.name.to_ascii_lowercase()))
        .collect();

    if non_impl_keys.is_empty() {
        return syms;
    }

    syms.into_iter()
        .filter(|s| {
            s.kind != SymbolKind::Impl
                || !non_impl_keys.contains(&(s.file_id, s.name.to_ascii_lowercase()))
        })
        .collect()
}

fn pick_unique_exact_symbol(syms: &[SymbolRecord], query: &str) -> Option<SymbolRecord> {
    let q = query.trim();

    // 1. Exact case-sensitive qualified_name
    let eq_qname_cs: Vec<&SymbolRecord> = syms.iter().filter(|s| s.qualified_name == q).collect();
    if eq_qname_cs.len() == 1 {
        return Some(eq_qname_cs[0].clone());
    }

    // 2. Exact case-sensitive name
    let eq_name_cs: Vec<&SymbolRecord> = syms.iter().filter(|s| s.name == q).collect();
    if eq_name_cs.len() == 1 {
        return Some(eq_name_cs[0].clone());
    }

    // 3. Exact case-insensitive qualified_name
    let eq_qname_ci: Vec<&SymbolRecord> = syms
        .iter()
        .filter(|s| s.qualified_name.eq_ignore_ascii_case(q))
        .collect();
    if eq_qname_ci.len() == 1 {
        return Some(eq_qname_ci[0].clone());
    }

    // 4. Exact case-insensitive name
    let eq_name_ci: Vec<&SymbolRecord> = syms
        .iter()
        .filter(|s| s.name.eq_ignore_ascii_case(q))
        .collect();
    if eq_name_ci.len() == 1 {
        return Some(eq_name_ci[0].clone());
    }

    None
}

// ============================================================================
// Fast repository index for import resolution
// ============================================================================

struct RepoIndex<'a> {
    files: &'a [FileRecord],
    id_to_idx: HashMap<i64, usize>,
    exact_path: HashMap<String, usize>,
    exact_path_lower: HashMap<String, Vec<usize>>,
    dir_entry_lower: HashMap<String, Vec<usize>>,
    dir_files_lower: HashMap<String, Vec<usize>>,
    suffix_with_ext_lower: HashMap<String, Vec<usize>>,
    suffix_no_ext_lower: HashMap<String, Vec<usize>>,
    suffix_dir_entry_lower: HashMap<String, Vec<usize>>,
    suffix_go_pkg_lower: HashMap<String, Vec<usize>>,
    rust_crate_roots: Vec<String>,
    rust_crate_names: HashSet<String>,
    symbols_by_file: HashMap<i64, HashSet<String>>,
}

impl<'a> RepoIndex<'a> {
    fn build(files: &'a [FileRecord], symbols: &[SymbolRecord]) -> Self {
        let mut id_to_idx = HashMap::with_capacity(files.len());
        let mut exact_path = HashMap::with_capacity(files.len());
        let mut exact_path_lower: HashMap<String, Vec<usize>> = HashMap::new();
        let mut dir_entry_lower: HashMap<String, Vec<usize>> = HashMap::new();
        let mut dir_files_lower: HashMap<String, Vec<usize>> = HashMap::new();
        let mut suffix_with_ext_lower: HashMap<String, Vec<usize>> = HashMap::new();
        let mut suffix_no_ext_lower: HashMap<String, Vec<usize>> = HashMap::new();
        let mut suffix_dir_entry_lower: HashMap<String, Vec<usize>> = HashMap::new();
        let mut suffix_go_pkg_lower: HashMap<String, Vec<usize>> = HashMap::new();

        let mut rust_crate_roots_set: HashSet<String> = HashSet::new();
        let mut rust_crate_names: HashSet<String> = HashSet::new();

        for (idx, file) in files.iter().enumerate() {
            id_to_idx.insert(file.id, idx);

            let norm = normalize_path(&file.path);
            let norm_lower = norm.to_ascii_lowercase();
            exact_path.insert(norm.clone(), idx);
            exact_path_lower
                .entry(norm_lower.clone())
                .or_default()
                .push(idx);

            let (dir, fname) = split_dir_and_name(&norm);
            let dir_lower = dir.to_ascii_lowercase();
            let fname_lower = fname.to_ascii_lowercase();

            dir_files_lower
                .entry(dir_lower.clone())
                .or_default()
                .push(idx);

            let no_ext_path = strip_path_ext(&norm);
            let no_ext_l = no_ext_path.to_ascii_lowercase();

            if fname_lower == "lib.rs" || fname_lower == "main.rs" {
                rust_crate_roots_set.insert(dir.to_string());
                if let Some(pkg_dir) = dir.rsplit('/').nth(1).or_else(|| {
                    if dir == "src" {
                        None
                    } else if !dir.is_empty() {
                        Some(dir)
                    } else {
                        None
                    }
                }) {
                    if !pkg_dir.is_empty() {
                        rust_crate_names.insert(pkg_dir.to_ascii_lowercase());
                    }
                }
            }

            let is_entry = ENTRY_FILENAMES.contains(&fname_lower.as_str());
            if is_entry {
                dir_entry_lower
                    .entry(dir_lower.clone())
                    .or_default()
                    .push(idx);
            }

            // Populate segment-aligned suffix maps.
            for suffix in iter_segment_suffixes(&norm_lower) {
                suffix_with_ext_lower
                    .entry(suffix.to_string())
                    .or_default()
                    .push(idx);
            }
            for suffix in iter_segment_suffixes(&no_ext_l) {
                suffix_no_ext_lower
                    .entry(suffix.to_string())
                    .or_default()
                    .push(idx);
            }
            if file.language == Language::Luau {
                let luau_stem_l = strip_luau_compound_path(&norm).to_ascii_lowercase();
                if luau_stem_l != no_ext_l {
                    for suffix in iter_segment_suffixes(&luau_stem_l) {
                        suffix_no_ext_lower
                            .entry(suffix.to_string())
                            .or_default()
                            .push(idx);
                    }
                }
            }

            if is_entry && !dir_lower.is_empty() {
                for suffix in iter_segment_suffixes(&dir_lower) {
                    suffix_dir_entry_lower
                        .entry(suffix.to_string())
                        .or_default()
                        .push(idx);
                }
            }

            if file.language == Language::Go && !dir_lower.is_empty() && !is_test_path(&norm) {
                for suffix in iter_segment_suffixes(&dir_lower) {
                    suffix_go_pkg_lower
                        .entry(suffix.to_string())
                        .or_default()
                        .push(idx);
                }
            }
        }

        let mut rust_crate_roots: Vec<String> = rust_crate_roots_set.into_iter().collect();
        rust_crate_roots.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));

        let mut symbols_by_file: HashMap<i64, HashSet<String>> = HashMap::new();
        for sym in symbols {
            if sym.kind == SymbolKind::Target {
                if let Some(pkg) = sym
                    .qualified_name
                    .strip_prefix("package::")
                    .or_else(|| sym.qualified_name.strip_prefix("lib::"))
                {
                    rust_crate_names.insert(pkg.to_ascii_lowercase());
                    rust_crate_names.insert(pkg.replace('-', "_").to_ascii_lowercase());
                }
            }
            let set = symbols_by_file.entry(sym.file_id).or_default();
            set.insert(sym.name.clone());
            set.insert(sym.qualified_name.clone());
        }

        Self {
            files,
            id_to_idx,
            exact_path,
            exact_path_lower,
            dir_entry_lower,
            dir_files_lower,
            suffix_with_ext_lower,
            suffix_no_ext_lower,
            suffix_dir_entry_lower,
            suffix_go_pkg_lower,
            rust_crate_roots,
            rust_crate_names,
            symbols_by_file,
        }
    }

    fn resolve_import(&self, from_file_id: i64, raw_target: &str) -> Option<i64> {
        let &from_idx = self.id_to_idx.get(&from_file_id)?;
        let from_file = &self.files[from_idx];
        let trimmed = raw_target.trim();
        if trimmed.is_empty() {
            return None;
        }

        match from_file.language {
            Language::Rust => self.resolve_rust(from_idx, trimmed),
            Language::JavaScript | Language::TypeScript => self.resolve_js_ts(from_idx, trimmed),
            Language::C | Language::Cpp => self.resolve_c_cpp(from_idx, trimmed),
            Language::Python => self.resolve_python(from_idx, trimmed),
            Language::Luau => self.resolve_luau(from_idx, trimmed),
            Language::Go => self.resolve_go(from_idx, trimmed),
            Language::CSharp => self.resolve_csharp(from_idx, trimmed),
            Language::Java | Language::Kotlin => self.resolve_jvm(from_idx, trimmed),
            Language::Php => self.resolve_php(from_idx, trimmed),
            Language::Dart => self.resolve_dart(from_idx, trimmed),
            Language::Swift => self.resolve_swift(from_idx, trimmed),
            Language::CMake => self.resolve_cmake(from_idx, trimmed),
            Language::Html | Language::Css | Language::Shell | Language::PowerShell => {
                self.resolve_generic_path(from_idx, trimmed, &[from_file.language])
            }
            _ => self.resolve_generic_path(from_idx, trimmed, &[]),
        }
    }

    fn resolve_exact_or_ci(&self, from_idx: usize, rel_path: &str) -> Option<i64> {
        let norm = normalize_path(rel_path);
        if let Some(&idx) = self.exact_path.get(&norm) {
            if idx != from_idx {
                return Some(self.files[idx].id);
            }
        }
        let lower = norm.to_ascii_lowercase();
        if let Some(cands) = self.exact_path_lower.get(&lower) {
            return self.pick_best(cands, from_idx, Some(&norm), &[]);
        }
        None
    }

    fn resolve_relative_path(
        &self,
        from_idx: usize,
        base_dir: &str,
        rel_target: &str,
        exts: &[&str],
        entries: &[&str],
        prefer_langs: &[Language],
    ) -> Option<i64> {
        let joined = join_clean_rel(base_dir, rel_target)?;
        if joined.is_empty() {
            return self.resolve_dir_entry(from_idx, "", entries, prefer_langs);
        }

        // 1. Exact path match.
        if let Some(id) = self.resolve_exact_or_ci(from_idx, &joined) {
            return Some(id);
        }

        // 2. TypeScript NodeNext `.js` -> `.ts`/`.tsx` mapping when exact `.js` is absent.
        for js_ext in [".js", ".jsx", ".mjs", ".cjs"] {
            if let Some(stem) = strip_suffix_ci(&joined, js_ext) {
                for ts_ext in [".ts", ".tsx", ".mts", ".cts", ".d.ts"] {
                    let cand = format!("{stem}{ts_ext}");
                    if let Some(id) = self.resolve_exact_or_ci(from_idx, &cand) {
                        return Some(id);
                    }
                }
            }
        }

        // 3. Probe extensions.
        for ext in exts {
            let cand = format!("{joined}{ext}");
            if let Some(id) = self.resolve_exact_or_ci(from_idx, &cand) {
                return Some(id);
            }
        }

        // 4. Directory entry file (`index.*`, `mod.rs`, `__init__.py`, etc.).
        self.resolve_dir_entry(from_idx, &joined, entries, prefer_langs)
    }

    fn resolve_dir_entry(
        &self,
        from_idx: usize,
        dir: &str,
        entries: &[&str],
        prefer_langs: &[Language],
    ) -> Option<i64> {
        let dir_l = normalize_path(dir).to_ascii_lowercase();
        for entry in entries {
            let cand = if dir_l.is_empty() {
                (*entry).to_string()
            } else {
                format!("{dir_l}/{entry}")
            };
            if let Some(cands) = self.exact_path_lower.get(&cand) {
                if let Some(id) = self.pick_best(cands, from_idx, None, prefer_langs) {
                    return Some(id);
                }
            }
        }
        if let Some(cands) = self.dir_entry_lower.get(&dir_l) {
            return self.pick_best(cands, from_idx, None, prefer_langs);
        }
        None
    }

    fn resolve_js_ts(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let cleaned = raw
            .split(['?', '#'])
            .next()
            .unwrap_or(raw)
            .replace('\\', "/");
        let target = cleaned.trim();
        if target.is_empty() {
            return None;
        }
        let from_dir = dir_of(&self.files[from_idx].path);
        let langs = &[Language::TypeScript, Language::JavaScript];

        if target.starts_with("./") || target.starts_with("../") || target == "." || target == ".." {
            return self.resolve_relative_path(
                from_idx,
                from_dir,
                target,
                JS_TS_EXTS,
                JS_TS_ENTRIES,
                langs,
            );
        }
        if let Some(abs_rel) = target.strip_prefix('/') {
            return self.resolve_relative_path(
                from_idx,
                "",
                abs_rel,
                JS_TS_EXTS,
                JS_TS_ENTRIES,
                langs,
            );
        }
        if let Some(alias_rel) = target.strip_prefix("@/").or_else(|| target.strip_prefix("~/")) {
            if let Some(id) = self.resolve_relative_path(
                from_idx,
                "src",
                alias_rel,
                JS_TS_EXTS,
                JS_TS_ENTRIES,
                langs,
            ) {
                return Some(id);
            }
            if let Some(id) = self.resolve_relative_path(
                from_idx,
                "",
                alias_rel,
                JS_TS_EXTS,
                JS_TS_ENTRIES,
                langs,
            ) {
                return Some(id);
            }
            return self.resolve_suffix(from_idx, alias_rel, langs, true);
        }

        // Non-relative multi-segment JS/TS import (e.g. `src/utils/fmt` or `@pkg/utils/fmt`).
        if target.contains('/') {
            if let Some(id) = self.resolve_relative_path(
                from_idx,
                "",
                target,
                JS_TS_EXTS,
                JS_TS_ENTRIES,
                langs,
            ) {
                return Some(id);
            }
            let suffix_target = if target.starts_with('@') {
                target.split_once('/').map(|(_, rest)| rest).unwrap_or(target)
            } else {
                target
            };
            if suffix_target.contains('/') {
                return self.resolve_suffix(from_idx, suffix_target, langs, true);
            }
        }

        None
    }

    fn resolve_c_cpp(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let target = normalize_path(raw);
        if target.is_empty() {
            return None;
        }
        let from_dir = dir_of(&self.files[from_idx].path);
        let langs = &[Language::C, Language::Cpp];

        // 1. Relative to importer's directory.
        if let Some(joined) = join_clean_rel(from_dir, &target) {
            if let Some(id) = self.resolve_exact_or_ci(from_idx, &joined) {
                return Some(id);
            }
        }

        // 2. Repo root, `include/`, `src/`.
        for prefix in ["", "include", "src"] {
            if let Some(joined) = join_clean_rel(prefix, &target) {
                if let Some(id) = self.resolve_exact_or_ci(from_idx, &joined) {
                    return Some(id);
                }
            }
        }

        // 3. Suffix match across repo (only exact filename/extension match so `<vector>` doesn't match `vector.cpp`).
        let target_l = target.to_ascii_lowercase();
        if let Some(cands) = self.suffix_with_ext_lower.get(&target_l) {
            return self.pick_best(cands, from_idx, Some(&target), langs);
        }
        None
    }

    fn resolve_rust(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let mut target = raw.trim();
        while let Some(stripped) = target.strip_suffix("::*") {
            target = stripped;
        }
        target = target.trim_end_matches("::");
        if target.is_empty() || target == "*" {
            return None;
        }

        let from_path = &self.files[from_idx].path;
        let from_dir = dir_of(from_path);
        let from_name = file_name_of(from_path);
        let from_name_l = from_name.to_ascii_lowercase();
        let is_mod_file = matches!(from_name_l.as_str(), "mod.rs" | "lib.rs" | "main.rs");
        let from_stem = strip_file_stem(from_name);

        let crate_root = self.find_rust_crate_root(from_dir);

        // Single identifier: `mod name;` or `extern crate name;`
        if !target.contains("::") && !target.contains('/') && !target.contains('.') {
            let base_dirs: Vec<String> = if is_mod_file {
                vec![from_dir.to_string()]
            } else {
                let sub_dir = if from_dir.is_empty() {
                    from_stem.to_string()
                } else {
                    format!("{from_dir}/{from_stem}")
                };
                vec![sub_dir, from_dir.to_string()]
            };

            for base in base_dirs {
                if let Some(id) = self.probe_rust_module_file(from_idx, &base, target) {
                    return Some(id);
                }
            }
            // Workspace crate fallback (`extern crate my_crate`)
            if self.rust_crate_names.contains(&target.to_ascii_lowercase()) {
                for root in &self.rust_crate_roots {
                    if root.to_ascii_lowercase().contains(&target.to_ascii_lowercase()) {
                        for entry in ["lib.rs", "main.rs"] {
                            let cand = if root.is_empty() {
                                entry.to_string()
                            } else {
                                format!("{root}/{entry}")
                            };
                            if let Some(id) = self.resolve_exact_or_ci(from_idx, &cand) {
                                return Some(id);
                            }
                        }
                    }
                }
            }
            return None;
        }

        let segs: Vec<&str> = target.split("::").filter(|s| !s.is_empty()).collect();
        if segs.is_empty() {
            return None;
        }

        if matches!(
            segs[0],
            "std" | "core" | "alloc" | "proc_macro" | "test"
        ) {
            return None;
        }

        if segs[0] == "crate" {
            let rest = &segs[1..];
            if let Some(id) = self.resolve_rust_segs(from_idx, crate_root, rest) {
                return Some(id);
            }
            // Fallback: `crate::SymbolName` defined in `lib.rs` / `main.rs`
            if let Some(first_sym) = rest.first() {
                for entry in ["lib.rs", "main.rs"] {
                    let cand = if crate_root.is_empty() {
                        entry.to_string()
                    } else {
                        format!("{crate_root}/{entry}")
                    };
                    if let Some(id) = self.resolve_exact_or_ci(from_idx, &cand) {
                        if self.file_defines_symbol(id, first_sym) {
                            return Some(id);
                        }
                    }
                }
            }
            return None;
        }

        if segs[0] == "self" {
            let rest = &segs[1..];
            let bases: Vec<String> = if is_mod_file {
                vec![from_dir.to_string()]
            } else {
                let sub_dir = if from_dir.is_empty() {
                    from_stem.to_string()
                } else {
                    format!("{from_dir}/{from_stem}")
                };
                vec![sub_dir, from_dir.to_string()]
            };
            for base in bases {
                if let Some(id) = self.resolve_rust_segs(from_idx, &base, rest) {
                    return Some(id);
                }
            }
            return None;
        }

        if segs[0] == "super" {
            let sup_count = segs.iter().take_while(|&&s| s == "super").count();
            let rest = &segs[sup_count..];
            let steps_above_dir = if is_mod_file {
                sup_count
            } else {
                sup_count.saturating_sub(1)
            };
            let target_dir = step_up_dirs(from_dir, steps_above_dir)?;

            if !rest.is_empty() {
                if let Some(id) = self.resolve_rust_segs(from_idx, &target_dir, rest) {
                    return Some(id);
                }
            }

            // `super::Symbol` or `super::*` resolving to parent module (`mod.rs` / `lib.rs` / `<dir>.rs`).
            for entry in ["mod.rs", "lib.rs", "main.rs"] {
                let cand = if target_dir.is_empty() {
                    entry.to_string()
                } else {
                    format!("{target_dir}/{entry}")
                };
                if let Some(id) = self.resolve_exact_or_ci(from_idx, &cand) {
                    return Some(id);
                }
            }
            if !target_dir.is_empty() {
                let file_mod = format!("{target_dir}.rs");
                if let Some(id) = self.resolve_exact_or_ci(from_idx, &file_mod) {
                    return Some(id);
                }
            }
            return None;
        }

        // Workspace crate import like `use ctxmap::db::CacheDb;`
        let first_l = segs[0].to_ascii_lowercase();
        if self.rust_crate_names.contains(&first_l) {
            let rest = &segs[1..];
            // Try matching crate root whose package matches segs[0] first, then default crate_root.
            for root in &self.rust_crate_roots {
                if root.to_ascii_lowercase().contains(&first_l) || self.rust_crate_roots.len() == 1
                {
                    if let Some(id) = self.resolve_rust_segs(from_idx, root, rest) {
                        return Some(id);
                    }
                    for entry in ["lib.rs", "main.rs"] {
                        let cand = if root.is_empty() {
                            entry.to_string()
                        } else {
                            format!("{root}/{entry}")
                        };
                        if let Some(id) = self.resolve_exact_or_ci(from_idx, &cand) {
                            return Some(id);
                        }
                    }
                }
            }
            if let Some(id) = self.resolve_rust_segs(from_idx, crate_root, rest) {
                return Some(id);
            }
        }

        // Fallback: try `segs` as path under crate_root (e.g. when `mod` tree written without `crate::`)
        if let Some(id) = self.resolve_rust_segs(from_idx, crate_root, &segs) {
            return Some(id);
        }

        None
    }

    fn find_rust_crate_root(&self, from_dir: &str) -> &str {
        for root in &self.rust_crate_roots {
            if root.is_empty() {
                continue;
            }
            if from_dir == root || from_dir.starts_with(&format!("{root}/")) {
                return root.as_str();
            }
        }
        if self.rust_crate_roots.iter().any(|r| r.is_empty()) {
            return "";
        }
        if from_dir == "src" || from_dir.starts_with("src/") {
            "src"
        } else {
            ""
        }
    }

    fn resolve_rust_segs(&self, from_idx: usize, base_dir: &str, segs: &[&str]) -> Option<i64> {
        if segs.is_empty() {
            return None;
        }
        // Try longest module prefix down to 1 so `crate::a::b` maps to `src/a/b.rs`, `src/a/b/mod.rs`, or `src/a.rs` if `b` is a symbol!
        for len in (1..=segs.len()).rev() {
            let rel = segs[..len].join("/");
            let joined = join_clean_rel(base_dir, &rel)?;
            if joined.is_empty() {
                continue;
            }
            let as_file = format!("{joined}.rs");
            if let Some(id) = self.resolve_exact_or_ci(from_idx, &as_file) {
                return Some(id);
            }
            let as_mod = format!("{joined}/mod.rs");
            if let Some(id) = self.resolve_exact_or_ci(from_idx, &as_mod) {
                return Some(id);
            }
        }
        None
    }

    fn probe_rust_module_file(&self, from_idx: usize, base_dir: &str, mod_name: &str) -> Option<i64> {
        let joined = join_clean_rel(base_dir, mod_name)?;
        let as_file = format!("{joined}.rs");
        if let Some(id) = self.resolve_exact_or_ci(from_idx, &as_file) {
            return Some(id);
        }
        let as_mod = format!("{joined}/mod.rs");
        self.resolve_exact_or_ci(from_idx, &as_mod)
    }

    fn resolve_python(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let dots = raw.bytes().take_while(|&b| b == b'.').count();
        let rest = raw[dots..].trim();
        let segs: Vec<&str> = rest.split('.').filter(|s| !s.is_empty()).collect();
        let from_dir = dir_of(&self.files[from_idx].path);
        let langs = &[Language::Python];

        if dots > 0 {
            let base_dir = step_up_dirs(from_dir, dots.saturating_sub(1))?;
            if segs.is_empty() {
                return self.resolve_dir_entry(from_idx, &base_dir, &["__init__.py"], langs);
            }

            let joined = join_clean_rel(&base_dir, &segs.join("/"))?;
            for ext in [".py", ".pyi"] {
                if let Some(id) = self.resolve_exact_or_ci(from_idx, &format!("{joined}{ext}")) {
                    return Some(id);
                }
            }
            if let Some(id) = self.resolve_dir_entry(from_idx, &joined, &["__init__.py"], langs) {
                return Some(id);
            }

            // `from . import Sym` where `Sym` lives in `__init__.py` or `from ..pkg import Sym`
            if segs.len() == 1 {
                if let Some(id) =
                    self.resolve_dir_entry(from_idx, &base_dir, &["__init__.py"], langs)
                {
                    if self.file_defines_symbol(id, segs[0]) {
                        return Some(id);
                    }
                }
            } else {
                let parent_joined =
                    join_clean_rel(&base_dir, &segs[..segs.len() - 1].join("/"))?;
                for ext in [".py", ".pyi"] {
                    if let Some(id) =
                        self.resolve_exact_or_ci(from_idx, &format!("{parent_joined}{ext}"))
                    {
                        if self.file_defines_symbol(id, segs[segs.len() - 1]) {
                            return Some(id);
                        }
                    }
                }
                if let Some(id) =
                    self.resolve_dir_entry(from_idx, &parent_joined, &["__init__.py"], langs)
                {
                    if self.file_defines_symbol(id, segs[segs.len() - 1]) {
                        return Some(id);
                    }
                }
            }
            return None;
        }

        if segs.is_empty() {
            return None;
        }

        let mod_path = segs.join("/");
        for prefix in ["", "src"] {
            if let Some(joined) = join_clean_rel(prefix, &mod_path) {
                for ext in [".py", ".pyi"] {
                    if let Some(id) = self.resolve_exact_or_ci(from_idx, &format!("{joined}{ext}"))
                    {
                        return Some(id);
                    }
                }
                if let Some(id) = self.resolve_dir_entry(from_idx, &joined, &["__init__.py"], langs)
                {
                    return Some(id);
                }
            }
        }

        // Suffix match for nested packages like `app.pkg.mod` inside `backend/app/pkg/mod.py`.
        if let Some(id) = self.resolve_suffix(from_idx, &mod_path, langs, true) {
            return Some(id);
        }

        // Also check `segs[..len-1]` if last segment is a symbol defined in that module.
        if segs.len() >= 2 {
            let parent_path = segs[..segs.len() - 1].join("/");
            if let Some(id) = self.resolve_suffix(from_idx, &parent_path, langs, true) {
                if self.file_defines_symbol(id, segs[segs.len() - 1]) {
                    return Some(id);
                }
            }
        }

        None
    }

    fn resolve_luau(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let from_path = &self.files[from_idx].path;
        let from_dir = dir_of(from_path);
        let from_name = file_name_of(from_path).to_ascii_lowercase();
        let from_is_init = from_name.starts_with("init.");
        let langs = &[Language::Luau];

        let norm_raw = raw.replace('\\', "/");
        let trimmed = norm_raw.trim();

        // String require (`require("./Utils")` or `require("@shared/Math")`)
        if trimmed.starts_with("./") || trimmed.starts_with("../") {
            return self.resolve_relative_path(
                from_idx,
                from_dir,
                trimmed,
                LUAU_EXTS,
                LUAU_ENTRIES,
                langs,
            );
        }

        if let Some(after_at) = trimmed.strip_prefix('@') {
            let cleaned = after_at.trim_start_matches('/');
            if let Some(id) = self.resolve_suffix(from_idx, cleaned, langs, true) {
                return Some(id);
            }
            if let Some((_, rest)) = cleaned.split_once('/') {
                return self.resolve_suffix(from_idx, rest, langs, true);
            }
            return None;
        }

        // Normalize Roblox `:GetService("Svc")`, `:WaitForChild("Name")`, `:FindFirstChild("Name")`
        let segs = parse_luau_require_segments(trimmed);
        if segs.is_empty() {
            return None;
        }

        if segs[0] == "script" {
            let mut cur_dir = from_dir.to_string();
            let mut had_parent_above_root = false;
            let mut trailing_after_parents: Vec<&str> = Vec::new();
            let mut seen_non_parent = false;

            for (i, seg) in segs[1..].iter().enumerate() {
                if *seg == "Parent" {
                    if i == 0 && !from_is_init {
                        // In Rojo, `script` of `Foo.luau` is the file itself, so `script.Parent` is `from_dir`.
                        continue;
                    }
                    if let Some(parent) = step_up_dirs(&cur_dir, 1) {
                        cur_dir = parent;
                    } else {
                        had_parent_above_root = true;
                        break;
                    }
                } else {
                    seen_non_parent = true;
                    trailing_after_parents.push(seg);
                    if cur_dir.is_empty() {
                        cur_dir = (*seg).to_string();
                    } else {
                        cur_dir = format!("{cur_dir}/{seg}");
                    }
                }
            }

            if !had_parent_above_root && !cur_dir.is_empty() {
                if let Some(id) = self.resolve_relative_path(
                    from_idx,
                    "",
                    &cur_dir,
                    LUAU_EXTS,
                    LUAU_ENTRIES,
                    langs,
                ) {
                    return Some(id);
                }
            }
            if seen_non_parent && !trailing_after_parents.is_empty() {
                let tail = trailing_after_parents.join("/");
                if let Some(id) = self.resolve_suffix(from_idx, &tail, langs, true) {
                    return Some(id);
                }
            }
            return None;
        }

        // General Roblox path like `ReplicatedStorage.Modules.Foo` or `game:GetService("ReplicatedStorage").Shared.Bar`
        let start_idx = if segs[0].eq_ignore_ascii_case("game") {
            1
        } else {
            0
        };
        let active = &segs[start_idx..];
        if active.is_empty() {
            return None;
        }

        // Try longest suffix first (e.g. `ReplicatedStorage/Modules/Foo`, then `Modules/Foo`, then `Foo`).
        for start in 0..active.len() {
            let candidate = active[start..].join("/");
            if let Some(id) = self.resolve_suffix(from_idx, &candidate, langs, true) {
                return Some(id);
            }
        }

        None
    }

    fn resolve_go(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let norm = normalize_path(raw);
        if !norm.contains('/') {
            return None;
        }
        let norm_l = norm.to_ascii_lowercase();
        let langs = &[Language::Go];

        // Match package directory suffixes from longest to shortest.
        for suffix in iter_segment_suffixes(&norm_l) {
            if let Some(cands) = self.suffix_go_pkg_lower.get(suffix) {
                if let Some(id) = self.pick_best_go_pkg_file(cands, from_idx, suffix) {
                    return Some(id);
                }
            }
        }

        self.resolve_suffix(from_idx, &norm, langs, true)
    }

    fn pick_best_go_pkg_file(
        &self,
        cands: &[usize],
        from_idx: usize,
        pkg_suffix: &str,
    ) -> Option<i64> {
        let pkg_name = pkg_suffix.rsplit('/').next().unwrap_or(pkg_suffix);
        let from_dir = dir_of(&self.files[from_idx].path);

        let mut best: Option<(usize, (u8, u8, isize, usize, &str))> = None;
        for &idx in cands {
            if idx == from_idx {
                continue;
            }
            let f = &self.files[idx];
            let fname = file_name_of(&f.path);
            let stem = strip_file_stem(fname).to_ascii_lowercase();
            let name_prio = if stem == pkg_name {
                0
            } else if stem == "main" {
                1
            } else {
                2
            };
            let test_prio = if is_test_path(&f.path) { 1 } else { 0 };
            let shared = -(shared_dir_prefix_len(from_dir, dir_of(&f.path)) as isize);
            let key = (name_prio, test_prio, shared, f.path.len(), f.path.as_str());
            if best.as_ref().is_none_or(|(_, bk)| key < *bk) {
                best = Some((idx, key));
            }
        }
        best.map(|(idx, _)| self.files[idx].id)
    }

    fn resolve_csharp(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let ns_path = raw.replace('.', "/");
        let langs = &[Language::CSharp];
        if let Some(id) = self.resolve_suffix(from_idx, &ns_path, langs, true) {
            return Some(id);
        }

        // In C#, `using App.Services;` refers to a namespace directory containing `.cs` files.
        let ns_lower = ns_path.to_ascii_lowercase();
        for (dir_l, file_idxs) in &self.dir_files_lower {
            if dir_l == &ns_lower || dir_l.ends_with(&format!("/{ns_lower}")) {
                if let Some(id) = self.pick_best(file_idxs, from_idx, None, langs) {
                    return Some(id);
                }
            }
        }
        None
    }

    fn resolve_jvm(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let cleaned = raw.trim().trim_end_matches(".*").trim_end_matches('.');
        if cleaned.is_empty() {
            return None;
        }
        let path_form = cleaned.replace('.', "/");
        let langs = &[Language::Java, Language::Kotlin];

        if let Some(id) = self.resolve_suffix(from_idx, &path_form, langs, true) {
            return Some(id);
        }
        if let Some((parent, _)) = path_form.rsplit_once('/') {
            return self.resolve_suffix(from_idx, parent, langs, true);
        }
        None
    }

    fn resolve_php(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let langs = &[Language::Php];
        if raw.contains('/') || raw.ends_with(".php") || raw.ends_with(".phtml") {
            let from_dir = dir_of(&self.files[from_idx].path);
            if let Some(id) = self.resolve_relative_path(
                from_idx,
                from_dir,
                raw,
                &[".php", ".phtml"],
                &["index.php"],
                langs,
            ) {
                return Some(id);
            }
        }
        let slash = raw.trim_start_matches('\\').replace('\\', "/");
        self.resolve_suffix(from_idx, &slash, langs, true)
    }

    fn resolve_dart(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let langs = &[Language::Dart];
        if let Some(rest) = raw.strip_prefix("package:") {
            let after_pkg = rest.split_once('/').map(|(_, p)| p).unwrap_or(rest);
            if let Some(id) = self.resolve_exact_or_ci(from_idx, &format!("lib/{after_pkg}")) {
                return Some(id);
            }
            return self.resolve_suffix(from_idx, after_pkg, langs, true);
        }
        if raw.starts_with("dart:") {
            return None;
        }
        let from_dir = dir_of(&self.files[from_idx].path);
        self.resolve_relative_path(from_idx, from_dir, raw, &[".dart"], &[], langs)
            .or_else(|| self.resolve_suffix(from_idx, raw, langs, true))
    }

    fn resolve_swift(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let mod_name = raw.split('.').next().unwrap_or(raw);
        self.resolve_suffix(from_idx, mod_name, &[Language::Swift], true)
    }

    fn resolve_cmake(&self, from_idx: usize, raw: &str) -> Option<i64> {
        let from_dir = dir_of(&self.files[from_idx].path);
        let langs = &[Language::CMake];
        let sub_cmakelists = if raw.ends_with(".cmake") {
            raw.to_string()
        } else {
            format!("{}/CMakeLists.txt", raw.trim_end_matches('/'))
        };
        if let Some(id) =
            self.resolve_relative_path(from_idx, from_dir, &sub_cmakelists, &[".cmake"], &[], langs)
        {
            return Some(id);
        }
        self.resolve_suffix(from_idx, &sub_cmakelists, langs, true)
            .or_else(|| self.resolve_suffix(from_idx, raw, langs, true))
    }

    fn resolve_generic_path(
        &self,
        from_idx: usize,
        raw: &str,
        prefer_langs: &[Language],
    ) -> Option<i64> {
        let target = raw
            .split(['?', '#'])
            .next()
            .unwrap_or(raw)
            .replace('\\', "/");
        let target = target.trim();
        if target.is_empty() {
            return None;
        }
        let from_dir = dir_of(&self.files[from_idx].path);
        if let Some(id) = self.resolve_relative_path(
            from_idx,
            from_dir,
            target,
            GENERAL_EXTS,
            ENTRY_FILENAMES,
            prefer_langs,
        ) {
            return Some(id);
        }
        if target.contains('/') || target.contains('.') {
            return self.resolve_suffix(from_idx, target, prefer_langs, true);
        }
        None
    }

    fn resolve_suffix(
        &self,
        from_idx: usize,
        raw_suffix: &str,
        prefer_langs: &[Language],
        allow_no_ext: bool,
    ) -> Option<i64> {
        let norm = normalize_path(raw_suffix);
        if norm.is_empty() {
            return None;
        }
        let norm_l = norm.to_ascii_lowercase();

        if let Some(cands) = self.suffix_with_ext_lower.get(&norm_l) {
            if let Some(id) = self.pick_best(cands, from_idx, Some(&norm), prefer_langs) {
                return Some(id);
            }
        }
        if allow_no_ext {
            if let Some(cands) = self.suffix_no_ext_lower.get(&norm_l) {
                if let Some(id) = self.pick_best(cands, from_idx, Some(&norm), prefer_langs) {
                    return Some(id);
                }
            }
            if let Some(cands) = self.suffix_dir_entry_lower.get(&norm_l) {
                if let Some(id) = self.pick_best(cands, from_idx, Some(&norm), prefer_langs) {
                    return Some(id);
                }
            }
        }
        None
    }

    fn pick_best(
        &self,
        cands: &[usize],
        from_idx: usize,
        exact_case_hint: Option<&str>,
        prefer_langs: &[Language],
    ) -> Option<i64> {
        let from_dir = dir_of(&self.files[from_idx].path);
        let hint_slash = exact_case_hint.map(|h| format!("/{h}"));

        let mut best: Option<(usize, (u8, u8, u8, isize, usize, &str))> = None;
        for &idx in cands {
            if idx == from_idx {
                continue;
            }
            let f = &self.files[idx];
            let lang_prio = if prefer_langs.is_empty() || prefer_langs.contains(&f.language) {
                0
            } else {
                1
            };
            let case_prio = match (exact_case_hint, hint_slash.as_ref()) {
                (Some(h), Some(hs)) => {
                    let no_ext = strip_path_ext(&f.path);
                    if f.path == h
                        || f.path.ends_with(hs)
                        || no_ext == h
                        || no_ext.ends_with(hs)
                    {
                        0
                    } else {
                        1
                    }
                }
                _ => 0,
            };
            let test_prio = if is_test_path(&f.path) { 1 } else { 0 };
            let shared = -(shared_dir_prefix_len(from_dir, dir_of(&f.path)) as isize);
            let key = (
                lang_prio,
                case_prio,
                test_prio,
                shared,
                f.path.len(),
                f.path.as_str(),
            );
            if best.as_ref().is_none_or(|(_, bk)| key < *bk) {
                best = Some((idx, key));
            }
        }
        best.map(|(idx, _)| self.files[idx].id)
    }

    fn file_defines_symbol(&self, file_id: i64, sym_name: &str) -> bool {
        self.symbols_by_file
            .get(&file_id)
            .is_some_and(|set| set.contains(sym_name))
    }
}

// ============================================================================
// Pure path & string utilities
// ============================================================================

fn normalize_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    parts.join("/")
}

fn join_clean_rel(base_dir: &str, rel: &str) -> Option<String> {
    let mut stack: Vec<&str> = base_dir
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let norm_rel = rel.replace('\\', "/");
    for seg in norm_rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                stack.pop()?;
            }
            s => stack.push(s),
        }
    }
    Some(stack.join("/"))
}

fn step_up_dirs(dir: &str, steps: usize) -> Option<String> {
    let mut stack: Vec<&str> = dir
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    for _ in 0..steps {
        stack.pop()?;
    }
    Some(stack.join("/"))
}

fn split_dir_and_name(norm_path: &str) -> (&str, &str) {
    match norm_path.rfind('/') {
        Some(pos) => (&norm_path[..pos], &norm_path[pos + 1..]),
        None => ("", norm_path),
    }
}

fn dir_of(norm_path: &str) -> &str {
    match norm_path.rfind('/') {
        Some(pos) => &norm_path[..pos],
        None => "",
    }
}

fn file_name_of(norm_path: &str) -> &str {
    match norm_path.rfind('/') {
        Some(pos) => &norm_path[pos + 1..],
        None => norm_path,
    }
}

fn strip_file_stem(fname: &str) -> &str {
    let lower = fname.to_ascii_lowercase();
    for suffix in [".server.luau", ".client.luau", ".server.lua", ".client.lua"] {
        if lower.ends_with(suffix) {
            return &fname[..fname.len() - suffix.len()];
        }
    }
    match fname.rsplit_once('.') {
        Some((stem, _)) => stem,
        None => fname,
    }
}

fn strip_path_ext(norm_path: &str) -> &str {
    let slash_pos = norm_path.rfind('/');
    let dot_pos = norm_path.rfind('.');
    match (slash_pos, dot_pos) {
        (Some(sp), Some(dp)) if dp > sp => &norm_path[..dp],
        (None, Some(dp)) => &norm_path[..dp],
        _ => norm_path,
    }
}

fn strip_luau_compound_path(norm_path: &str) -> &str {
    let lower = norm_path.to_ascii_lowercase();
    for suffix in [".server.luau", ".client.luau", ".server.lua", ".client.lua"] {
        if lower.ends_with(suffix) {
            return &norm_path[..norm_path.len() - suffix.len()];
        }
    }
    strip_path_ext(norm_path)
}

fn strip_suffix_ci<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if s.len() < suffix.len() {
        return None;
    }
    let split = s.len() - suffix.len();
    if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
        Some(&s[..split])
    } else {
        None
    }
}

fn iter_segment_suffixes(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let mut out = vec![s];
    for (idx, b) in s.bytes().enumerate() {
        if b == b'/' && idx + 1 < s.len() {
            out.push(&s[idx + 1..]);
        }
    }
    out
}

fn shared_dir_prefix_len(a: &str, b: &str) -> usize {
    a.split('/')
        .filter(|s| !s.is_empty())
        .zip(b.split('/').filter(|s| !s.is_empty()))
        .take_while(|(x, y)| x.eq_ignore_ascii_case(y))
        .count()
}

fn split_camel_and_delims(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start: Option<usize> = None;

    for i in 0..bytes.len() {
        let b = bytes[i];
        let is_alnum = b.is_ascii_alphanumeric();
        if !is_alnum {
            if let Some(st) = start.take() {
                if st < i {
                    out.push(&s[st..i]);
                }
            }
            continue;
        }
        match start {
            None => start = Some(i),
            Some(st) => {
                let prev = bytes[i - 1];
                let camel_boundary = prev.is_ascii_lowercase() && b.is_ascii_uppercase();
                if camel_boundary {
                    out.push(&s[st..i]);
                    start = Some(i);
                }
            }
        }
    }
    if let Some(st) = start {
        if st < s.len() {
            out.push(&s[st..]);
        }
    }
    out
}

fn parse_luau_require_segments(raw: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'"' || b == b'\'' {
            let q = b;
            let start = i + 1;
            i += 1;
            while i < len && bytes[i] != q {
                i += 1;
            }
            let inner = raw[start..i].trim();
            if !inner.is_empty() {
                out.push(inner);
            }
            if i < len {
                i += 1;
            }
            continue;
        }
        if b.is_ascii_alphanumeric() || b == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let tok = &raw[start..i];
            if !matches!(
                tok,
                "GetService" | "WaitForChild" | "FindFirstChild" | "FindFirstChildWhichIsA"
            ) {
                out.push(tok);
            }
            continue;
        }
        i += 1;
    }

    out
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::FileIndexEntry;
    use crate::model::{ParseOutput, ParsedImport, ParsedRef, ParsedSymbol};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_repo_dir(tag: &str) -> PathBuf {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ctxmap_graph_test_{}_{}_{}",
            tag,
            std::process::id(),
            id
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn make_entry(
        path: &str,
        lang: Language,
        symbols: Vec<ParsedSymbol>,
        imports: Vec<ParsedImport>,
        refs: Vec<ParsedRef>,
    ) -> FileIndexEntry {
        FileIndexEntry {
            path: path.to_string(),
            size_bytes: 100,
            mtime_secs: 1,
            hash: format!("hash_{path}"),
            content: String::new(),
            parsed: ParseOutput {
                language: lang,
                line_count: 20,
                module_doc: None,
                symbols,
                imports,
                refs,
                is_entry_point: false,
            },
        }
    }

    fn sym(name: &str, qname: &str, kind: SymbolKind, is_public: bool, line: u32) -> ParsedSymbol {
        ParsedSymbol {
            name: name.to_string(),
            qualified_name: qname.to_string(),
            kind,
            parent: None,
            signature: format!("fn {name}()"),
            doc: None,
            start_line: line,
            end_line: line + 3,
            is_public,
        }
    }

    #[test]
    fn test_is_test_path_detection() {
        assert!(is_test_path("tests/integration.rs"));
        assert!(is_test_path("src/tests/graph_test.rs"));
        assert!(is_test_path("src/__tests__/App.test.tsx"));
        assert!(is_test_path("src/bin/stress_tester.rs"));
        assert!(is_test_path("spec/user_spec.rb"));
        assert!(is_test_path("pkg/db_test.go"));
        assert!(is_test_path("src/UserServiceTest.java"));
        assert!(is_test_path("tests\\win_path\\test_api.py"));

        assert!(!is_test_path("src/graph.rs"));
        assert!(!is_test_path("src/context.rs"));
        assert!(!is_test_path("src/contest.rs"));
        assert!(!is_test_path("src/special.rs"));
        assert!(!is_test_path("src/latest.rs"));
    }

    #[test]
    fn test_multi_language_import_resolution_and_pagerank() {
        let root = temp_repo_dir("imports");
        let mut db = CacheDb::open(&root).expect("open db");

        let entries = vec![
            // Rust crate files
            make_entry(
                "src/lib.rs",
                Language::Rust,
                vec![],
                vec![
                    ParsedImport { raw_target: "model".into(), line: 1 },
                    ParsedImport { raw_target: "parser".into(), line: 2 },
                ],
                vec![],
            ),
            make_entry(
                "src/model.rs",
                Language::Rust,
                vec![sym("FileRecord", "FileRecord", SymbolKind::Struct, true, 1)],
                vec![],
                vec![],
            ),
            make_entry(
                "src/parser/mod.rs",
                Language::Rust,
                vec![sym("CommentStyle", "CommentStyle", SymbolKind::Enum, true, 1)],
                vec![ParsedImport { raw_target: "rust".into(), line: 1 }],
                vec![],
            ),
            make_entry(
                "src/parser/rust.rs",
                Language::Rust,
                vec![sym("parse_rust", "parse_rust", SymbolKind::Function, true, 1)],
                vec![
                    ParsedImport { raw_target: "crate::model::FileRecord".into(), line: 2 },
                    ParsedImport { raw_target: "super::CommentStyle".into(), line: 3 },
                ],
                vec![ParsedRef {
                    from_symbol: Some("parse_rust".into()),
                    target_name: "FileRecord".into(),
                    line: 10,
                }],
            ),
            // JS/TS relative + ESM .js -> .ts + index.ts
            make_entry(
                "web/src/app.ts",
                Language::TypeScript,
                vec![],
                vec![
                    ParsedImport { raw_target: "./utils.js".into(), line: 1 },
                    ParsedImport { raw_target: "./components".into(), line: 2 },
                ],
                vec![],
            ),
            make_entry(
                "web/src/utils.ts",
                Language::TypeScript,
                vec![sym("formatId", "formatId", SymbolKind::Function, true, 1)],
                vec![],
                vec![],
            ),
            make_entry(
                "web/src/components/index.ts",
                Language::TypeScript,
                vec![sym("Button", "Button", SymbolKind::Function, true, 1)],
                vec![],
                vec![],
            ),
            // C/C++ #include
            make_entry(
                "native/src/engine.cpp",
                Language::Cpp,
                vec![],
                vec![
                    ParsedImport { raw_target: "types.h".into(), line: 1 },
                    ParsedImport { raw_target: "vector".into(), line: 2 },
                ],
                vec![],
            ),
            make_entry(
                "native/include/types.h",
                Language::Cpp,
                vec![],
                vec![],
                vec![],
            ),
            // Python dotted + relative
            make_entry(
                "py/pkg/sub/worker.py",
                Language::Python,
                vec![],
                vec![
                    ParsedImport { raw_target: "..core".into(), line: 1 },
                    ParsedImport { raw_target: "pkg.helper".into(), line: 2 },
                ],
                vec![],
            ),
            make_entry(
                "py/pkg/core.py",
                Language::Python,
                vec![],
                vec![],
                vec![],
            ),
            make_entry(
                "py/pkg/helper.py",
                Language::Python,
                vec![],
                vec![],
                vec![],
            ),
            // Luau script.Parent + ReplicatedStorage
            make_entry(
                "roblox/src/client/Main.client.luau",
                Language::Luau,
                vec![],
                vec![
                    ParsedImport { raw_target: "script.Parent.Utils".into(), line: 1 },
                    ParsedImport {
                        raw_target: "ReplicatedStorage.Modules.Net".into(),
                        line: 2,
                    },
                ],
                vec![],
            ),
            make_entry(
                "roblox/src/client/Utils.luau",
                Language::Luau,
                vec![],
                vec![],
                vec![],
            ),
            make_entry(
                "roblox/src/ReplicatedStorage/Modules/Net/init.luau",
                Language::Luau,
                vec![],
                vec![],
                vec![],
            ),
            // Go package import
            make_entry(
                "go/cmd/main.go",
                Language::Go,
                vec![],
                vec![
                    ParsedImport {
                        raw_target: "github.com/acme/repo/internal/store".into(),
                        line: 3,
                    },
                    ParsedImport { raw_target: "fmt".into(), line: 4 },
                ],
                vec![],
            ),
            make_entry(
                "go/internal/store/store.go",
                Language::Go,
                vec![],
                vec![],
                vec![],
            ),
        ];

        db.upsert_file_batch(&entries).expect("upsert");
        rebuild_graph_metrics(&mut db).expect("rebuild metrics");

        let imports = db.list_imports().expect("list imports");
        let resolved_of = |from: &str, raw: &str| -> Option<String> {
            imports
                .iter()
                .find(|i| i.from_path == from && i.raw_target == raw)
                .and_then(|i| i.resolved_path.clone())
        };

        assert_eq!(resolved_of("src/lib.rs", "model").as_deref(), Some("src/model.rs"));
        assert_eq!(resolved_of("src/lib.rs", "parser").as_deref(), Some("src/parser/mod.rs"));
        assert_eq!(resolved_of("src/parser/mod.rs", "rust").as_deref(), Some("src/parser/rust.rs"));
        assert_eq!(
            resolved_of("src/parser/rust.rs", "crate::model::FileRecord").as_deref(),
            Some("src/model.rs")
        );
        assert_eq!(
            resolved_of("src/parser/rust.rs", "super::CommentStyle").as_deref(),
            Some("src/parser/mod.rs")
        );

        assert_eq!(resolved_of("web/src/app.ts", "./utils.js").as_deref(), Some("web/src/utils.ts"));
        assert_eq!(
            resolved_of("web/src/app.ts", "./components").as_deref(),
            Some("web/src/components/index.ts")
        );

        assert_eq!(
            resolved_of("native/src/engine.cpp", "types.h").as_deref(),
            Some("native/include/types.h")
        );
        assert_eq!(resolved_of("native/src/engine.cpp", "vector"), None);

        assert_eq!(resolved_of("py/pkg/sub/worker.py", "..core").as_deref(), Some("py/pkg/core.py"));
        assert_eq!(
            resolved_of("py/pkg/sub/worker.py", "pkg.helper").as_deref(),
            Some("py/pkg/helper.py")
        );

        assert_eq!(
            resolved_of("roblox/src/client/Main.client.luau", "script.Parent.Utils").as_deref(),
            Some("roblox/src/client/Utils.luau")
        );
        assert_eq!(
            resolved_of(
                "roblox/src/client/Main.client.luau",
                "ReplicatedStorage.Modules.Net"
            )
            .as_deref(),
            Some("roblox/src/ReplicatedStorage/Modules/Net/init.luau")
        );

        assert_eq!(
            resolved_of("go/cmd/main.go", "github.com/acme/repo/internal/store").as_deref(),
            Some("go/internal/store/store.go")
        );
        assert_eq!(resolved_of("go/cmd/main.go", "fmt"), None);

        // Verify normalized PageRank: max == 1.0, model.rs has higher rank than leaf files.
        let files = db.list_files().expect("files");
        let max_rank = files.iter().map(|f| f.rank).fold(0.0_f64, f64::max);
        assert!((max_rank - 1.0).abs() < 1e-9);
        let model_rank = files.iter().find(|f| f.path == "src/model.rs").unwrap().rank;
        let leaf_rank = files.iter().find(|f| f.path == "src/lib.rs").unwrap().rank;
        assert!(model_rank > leaf_rank);

        drop(db);
        let _ = CacheDb::remove_repo_cache(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_resolve_impact_and_trace() {
        let root = temp_repo_dir("impact_trace");
        let mut db = CacheDb::open(&root).expect("open db");

        let entries = vec![
            make_entry(
                "src/core.rs",
                Language::Rust,
                vec![
                    sym("Engine", "Engine", SymbolKind::Struct, true, 1),
                    sym("Engine", "Engine", SymbolKind::Impl, false, 6),
                    sym("step", "Engine::step", SymbolKind::Method, true, 7),
                ],
                vec![],
                vec![],
            ),
            make_entry(
                "src/service.rs",
                Language::Rust,
                vec![sym("run_service", "run_service", SymbolKind::Function, true, 1)],
                vec![ParsedImport { raw_target: "crate::core::Engine".into(), line: 1 }],
                vec![ParsedRef {
                    from_symbol: Some("run_service".into()),
                    target_name: "step".into(),
                    line: 4,
                }],
            ),
            make_entry(
                "src/cli.rs",
                Language::Rust,
                vec![sym("main", "main", SymbolKind::Function, false, 1)],
                vec![ParsedImport { raw_target: "crate::service::run_service".into(), line: 1 }],
                vec![ParsedRef {
                    from_symbol: Some("main".into()),
                    target_name: "run_service".into(),
                    line: 5,
                }],
            ),
            make_entry(
                "tests/core_test.rs",
                Language::Rust,
                vec![sym("test_step", "test_step", SymbolKind::Function, false, 1)],
                vec![ParsedImport { raw_target: "crate::core::Engine".into(), line: 1 }],
                vec![ParsedRef {
                    from_symbol: Some("test_step".into()),
                    target_name: "step".into(),
                    line: 5,
                }],
            ),
        ];

        db.upsert_file_batch(&entries).expect("upsert");
        db.add_note("src/core.rs", "warn", "Core invariants must hold")
            .expect("note 1");
        db.add_note("symbol:run_service", "todo", "Add retry")
            .expect("note 2");
        rebuild_graph_metrics(&mut db).expect("rebuild");

        // Resolve file:symbol, suffix, case-insensitive, and struct+impl disambiguation
        match resolve_target(&db, "Engine").expect("resolve Engine") {
            ResolvedTarget::Symbol(s) => assert_eq!(s.kind, SymbolKind::Struct),
            other => panic!("unexpected resolution: {other:?}"),
        }
        match resolve_target(&db, "core.rs:Engine::step").expect("resolve core.rs:Engine::step") {
            ResolvedTarget::Symbol(s) => assert_eq!(s.name, "step"),
            other => panic!("unexpected resolution: {other:?}"),
        }
        match resolve_target(&db, "service.rs").expect("resolve suffix") {
            ResolvedTarget::File(f) => assert_eq!(f.path, "src/service.rs"),
            other => panic!("unexpected resolution: {other:?}"),
        }

        // Compute impact on `step`
        let impact = compute_impact(&db, "src/core.rs:Engine::step", 3).expect("impact");
        assert_eq!(impact.root_file, "src/core.rs");
        assert!(impact.direct_count >= 2);
        assert!(impact.transitive_count >= 1);
        assert!(impact
            .nodes
            .iter()
            .any(|n| n.file_path == "src/service.rs" && n.depth == 1));
        assert!(impact
            .nodes
            .iter()
            .any(|n| n.file_path == "tests/core_test.rs" && n.depth == 1 && n.is_test));
        assert!(impact
            .nodes
            .iter()
            .any(|n| n.file_path == "src/cli.rs" && n.depth == 2));
        assert_eq!(impact.notes.len(), 2);

        // Shortest path forward: cli.rs -> service.rs -> core.rs
        let fwd = trace_shortest_path(&db, "cli.rs", "core.rs", false).expect("trace fwd");
        assert!(fwd.found);
        assert_eq!(fwd.direction, "forward");
        assert_eq!(fwd.hops.len(), 3);
        assert_eq!(fwd.hops[0].file_path, "src/cli.rs");
        assert_eq!(fwd.hops[1].file_path, "src/service.rs");
        assert_eq!(fwd.hops[2].file_path, "src/core.rs");

        // Reverse fallback: core.rs -> cli.rs (no forward edge, finds cli.rs -> core.rs)
        let rev = trace_shortest_path(&db, "core.rs", "cli.rs", false).expect("trace rev");
        assert!(rev.found);
        assert_eq!(rev.direction, "reverse");
        assert_eq!(rev.hops.len(), 3);

        // Undirected: core.rs -> cli.rs
        let undir = trace_shortest_path(&db, "core.rs", "cli.rs", true).expect("trace undir");
        assert!(undir.found);
        assert_eq!(undir.direction, "undirected");
        assert_eq!(undir.hops.len(), 3);
        assert_eq!(undir.hops[0].file_path, "src/core.rs");
        assert_eq!(undir.hops[2].file_path, "src/cli.rs");

        drop(db);
        let _ = CacheDb::remove_repo_cache(&root);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_pagerank_skips_generic_lowercase_refs() {
        let root = temp_repo_dir("generic_refs");
        let mut db = CacheDb::open(&root).expect("open db");

        let entries = vec![
            make_entry(
                "src/generic_target.rs",
                Language::Rust,
                vec![
                    sym("new", "Foo::new", SymbolKind::Method, true, 1),
                    sym("config", "config", SymbolKind::Function, true, 5),
                ],
                vec![],
                vec![],
            ),
            make_entry(
                "src/specific_target.rs",
                Language::Rust,
                vec![sym("Config", "Config", SymbolKind::Struct, true, 1)],
                vec![],
                vec![],
            ),
            make_entry(
                "src/caller.rs",
                Language::Rust,
                vec![sym("boot", "boot", SymbolKind::Function, true, 1)],
                vec![],
                vec![
                    ParsedRef {
                        from_symbol: Some("boot".into()),
                        target_name: "new".into(),
                        line: 2,
                    },
                    ParsedRef {
                        from_symbol: Some("boot".into()),
                        target_name: "config".into(),
                        line: 3,
                    },
                    ParsedRef {
                        from_symbol: Some("boot".into()),
                        target_name: "Config".into(),
                        line: 4,
                    },
                ],
            ),
        ];

        db.upsert_file_batch(&entries).expect("upsert");
        rebuild_graph_metrics(&mut db).expect("rebuild");

        let files = db.list_files().expect("files");
        let generic_rank = files
            .iter()
            .find(|f| f.path == "src/generic_target.rs")
            .unwrap()
            .rank;
        let specific_rank = files
            .iter()
            .find(|f| f.path == "src/specific_target.rs")
            .unwrap()
            .rank;
        assert!(specific_rank > generic_rank);

        // Generic refs are still retained in DB for `refs`/`impact`/`focus`.
        assert!(!db.list_refs_for_target("new", 10).unwrap().is_empty());

        drop(db);
        let _ = CacheDb::remove_repo_cache(&root);
        let _ = std::fs::remove_dir_all(&root);
    }
}
