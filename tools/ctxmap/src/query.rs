use crate::db::CacheDb;
use crate::git_info::{collect_files_history, GitCommit};
use crate::model::{
    FileRecord, Language, NoteRecord, SymbolRecord, DEFAULT_PACK_BUDGET_TOKENS,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const MAX_QUERY_TERMS: usize = 16;
const MAX_NEIGHBOR_FILES: usize = 4;
const MAX_GRAPH_EDGES: usize = 24;
const MAX_OUTLINE_SYMBOLS: usize = 6;
const MAX_RECENT_COMMITS: usize = 6;

const STOP_WORDS: &[&str] = &[
    // Prompt-required EN stop words
    "the",
    "and",
    "for",
    "with",
    "how",
    "does",
    "work",
    "where",
    "what",
    "from",
    "into",
    "this",
    "that",
    // Extra common EN grammar words
    "works",
    "are",
    "was",
    "were",
    "been",
    "being",
    "have",
    "has",
    "had",
    "did",
    "can",
    "could",
    "would",
    "should",
    "will",
    "about",
    "not",
    "but",
    "when",
    "which",
    "who",
    "why",
    "there",
    "their",
    "these",
    "those",
    "your",
    "our",
    "its",
    "they",
    "them",
    "you",
    "is",
    "be",
    "to",
    "of",
    "in",
    "on",
    "at",
    "by",
    "as",
    "or",
    "an",
    "it",
    // Prompt-required RU stop words
    "как",
    "где",
    "что",
    "для",
    "или",
    "при",
    "под",
    "над",
    "все",
    "это",
    "работает",
    "сделать",
    "показать",
    "найти",
    // Extra common RU grammar words
    "работают",
    "работать",
    "чтобы",
    "когда",
    "почему",
    "зачем",
    "какой",
    "какая",
    "какие",
    "какое",
    "здесь",
    "тут",
    "там",
    "уже",
    "еще",
    "ещё",
    "без",
    "про",
    "через",
    "между",
    "если",
    "тоже",
    "также",
    "либо",
    "даже",
    "только",
    "очень",
    "можно",
    "нужно",
    "надо",
    "есть",
    "был",
    "была",
    "были",
    "быть",
    "будет",
    "мне",
    "меня",
    "нам",
    "нас",
    "его",
    "нее",
    "неё",
    "них",
    "они",
    "она",
    "оно",
    "мы",
    "вы",
    "он",
    "не",
    "но",
    "да",
    "на",
    "по",
    "из",
    "от",
    "до",
    "за",
    "во",
    "со",
    "об",
    "ко",
    "ни",
    "же",
    "бы",
    "ли",
    "то",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackOptions {
    pub budget_tokens: usize,
    pub top_k: usize,
    pub dir_filter: Option<String>,
    pub lang_filter: Option<String>,
    pub include_code: bool,
}

impl Default for PackOptions {
    fn default() -> Self {
        Self {
            budget_tokens: DEFAULT_PACK_BUDGET_TOKENS,
            top_k: 8,
            dir_filter: None,
            lang_filter: None,
            include_code: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedSymbol {
    pub symbol: SymbolRecord,
    pub score: f64,
    pub is_direct_hit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedFile {
    pub file: FileRecord,
    pub score: f64,
    pub is_direct_hit: bool,
    pub matched_symbols: Vec<RankedSymbol>,
    pub why: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphEdgeView {
    pub from: String,
    pub to: String,
    pub kind: String,
    pub line: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackResult {
    pub query: String,
    pub terms: Vec<String>,
    pub notes: Vec<NoteRecord>,
    pub files: Vec<RankedFile>,
    pub edges: Vec<GraphEdgeView>,
    pub recent_commits: Vec<GitCommit>,
}

pub fn tokenize_query(query: &str) -> Vec<String> {
    let raw_words = extract_raw_words(query);
    let mut filtered = Vec::new();
    let mut filtered_seen = HashSet::new();
    let mut fallback = Vec::new();
    let mut fallback_seen = HashSet::new();

    for raw in raw_words {
        let trimmed = raw.trim_matches(|c| c == '_' || c == '-');
        if trimmed.is_empty() {
            continue;
        }

        let combined_lower = trimmed.to_lowercase();
        let parts = split_identifier_parts(trimmed);

        let mut candidates = Vec::with_capacity(parts.len() + 1);
        if parts.len() > 1 {
            candidates.push(combined_lower);
        }
        for p in parts {
            if !p.is_empty() {
                candidates.push(p);
            }
        }

        for tok in candidates {
            if fallback.len() < MAX_QUERY_TERMS && fallback_seen.insert(tok.clone()) {
                fallback.push(tok.clone());
            }
            if tok.chars().count() > 1
                && !is_stop_word(&tok)
                && filtered.len() < MAX_QUERY_TERMS
                && filtered_seen.insert(tok.clone())
            {
                filtered.push(tok);
            }
        }
    }

    if filtered.is_empty() {
        fallback
    } else {
        filtered
    }
}

pub fn build_fts_query(terms: &[String]) -> String {
    let mut clauses = Vec::new();
    let mut seen = HashSet::new();

    for raw in terms {
        let clean = sanitize_fts_term(raw);
        if clean.is_empty() || !clean.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        if seen.insert(clean.clone()) {
            clauses.push(format!("\"{}\"*", clean));
        }
    }

    clauses.join(" OR ")
}

pub fn run_pack_query(
    db: &CacheDb,
    repo_root: &Path,
    query: &str,
    opts: &PackOptions,
) -> Result<PackResult, String> {
    let trimmed_query = query.trim();
    let terms = tokenize_query(query);
    let fts_q = build_fts_query(&terms);

    let dir_prefix = opts.dir_filter.as_deref().and_then(normalize_dir_prefix);
    let target_lang = opts
        .lang_filter
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Language::from_str_name);

    let all_files = db.list_files()?;
    let mut file_by_id: HashMap<i64, FileRecord> = HashMap::new();
    let mut file_accs: HashMap<i64, FileAcc> = HashMap::new();

    for file in all_files {
        if let Some(ref prefix) = dir_prefix {
            if !path_matches_dir_prefix(&file.path, prefix) {
                continue;
            }
        }
        if let Some(lang) = target_lang {
            if file.language != lang {
                continue;
            }
        }
        let fid = file.id;
        file_accs.insert(
            fid,
            FileAcc {
                file: file.clone(),
                file_bonus: 0.0,
                symbols: HashMap::new(),
                why: Vec::new(),
            },
        );
        file_by_id.insert(fid, file);
    }

    if !file_by_id.is_empty() {
        // 1. Exact / qualified suffix symbol matches for full trimmed query
        if !trimmed_query.is_empty() {
            let full_hits = db.find_symbols_by_name(trimmed_query)?;
            for sym in full_hits {
                if !file_by_id.contains_key(&sym.file_id) {
                    continue;
                }
                let is_exact = eq_nocase(&sym.name, trimmed_query)
                    || eq_nocase(&sym.qualified_name, trimmed_query);
                let delta = if is_exact { 30.0 } else { 8.0 };
                let reason = if is_exact {
                    format!("exact symbol '{}'", sym.qualified_name)
                } else {
                    format!("qualified suffix '{}'", sym.qualified_name)
                };
                if let Some(acc) = file_accs.get_mut(&sym.file_id) {
                    acc.record_symbol(sym, delta, true);
                    acc.why.push(reason);
                }
            }
        }

        // 2. Exact / qualified suffix symbol matches for each query term
        for term in &terms {
            if !trimmed_query.is_empty() && eq_nocase(term, trimmed_query) {
                continue;
            }
            let term_hits = db.find_symbols_by_name(term)?;
            for sym in term_hits {
                if !file_by_id.contains_key(&sym.file_id) {
                    continue;
                }
                let is_exact = eq_nocase(&sym.name, term) || eq_nocase(&sym.qualified_name, term);
                let delta = if is_exact { 18.0 } else { 8.0 };
                let reason = if is_exact {
                    format!("symbol '{}' ({})", sym.name, term)
                } else {
                    format!("qualified suffix '{}' ({})", sym.qualified_name, term)
                };
                if let Some(acc) = file_accs.get_mut(&sym.file_id) {
                    acc.record_symbol(sym, delta, true);
                    acc.why.push(reason);
                }
            }
        }

        // 3. FTS5 symbol search
        if !fts_q.is_empty() {
            let fts_sym_hits = db.search_fts_symbols(&fts_q, 80)?;
            let max_sym_score = fts_sym_hits
                .iter()
                .map(|h| h.score)
                .fold(0.0_f64, f64::max);
            for (idx, hit) in fts_sym_hits.into_iter().enumerate() {
                let Some(sym) = db.get_symbol_by_id(hit.symbol_id)? else {
                    continue;
                };
                if !file_by_id.contains_key(&sym.file_id) {
                    continue;
                }
                let norm = normalize_hit_score(hit.score, max_sym_score, idx);
                let delta = norm * 4.0;
                let reason = format!("symbol FTS hit '{}'", sym.name);
                if let Some(acc) = file_accs.get_mut(&sym.file_id) {
                    acc.record_symbol(sym, delta, true);
                    acc.why.push(reason);
                }
            }

            // 4. FTS5 file search
            let fts_file_hits = db.search_fts_files(&fts_q, 60)?;
            let max_file_score = fts_file_hits
                .iter()
                .map(|h| h.score)
                .fold(0.0_f64, f64::max);
            for (idx, hit) in fts_file_hits.into_iter().enumerate() {
                if let Some(acc) = file_accs.get_mut(&hit.file_id) {
                    let norm = normalize_hit_score(hit.score, max_file_score, idx);
                    acc.file_bonus += norm * 2.5;
                    acc.why.push("content FTS match".to_string());
                }
            }
        }

        // 5. Path stem, directory, and module_doc term matches
        if !terms.is_empty() {
            for acc in file_accs.values_mut() {
                let norm_path = normalize_rel_path(&acc.file.path);
                let p = Path::new(&norm_path);
                let stem_lower = p
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                let dir_lower = p
                    .parent()
                    .and_then(|d| d.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                let doc_lower = acc.file.module_doc.as_deref().map(str::to_lowercase);

                for term in &terms {
                    let t_lower = term.to_lowercase();
                    if !stem_lower.is_empty() && stem_lower.contains(&t_lower) {
                        acc.file_bonus += 10.0;
                        acc.why.push(format!("filename matches '{}'", term));
                    }
                    if !dir_lower.is_empty() && dir_lower.contains(&t_lower) {
                        acc.file_bonus += 5.0;
                        acc.why.push(format!("path matches '{}'", term));
                    }
                    if let Some(ref doc) = doc_lower {
                        if doc.contains(&t_lower) {
                            acc.file_bonus += 4.0;
                            acc.why.push(format!("module doc matches '{}'", term));
                        }
                    }
                }
            }
        }
    }

    // 6. Roll up scores with PageRank boost and select top_k direct files (minimum 1 if any match)
    let mut direct_files: Vec<RankedFile> = Vec::new();
    for acc in file_accs.into_values() {
        let mut syms: Vec<RankedSymbol> = acc.symbols.into_values().collect();
        syms.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.symbol.is_public.cmp(&a.symbol.is_public))
                .then_with(|| a.symbol.start_line.cmp(&b.symbol.start_line))
                .then_with(|| a.symbol.id.cmp(&b.symbol.id))
        });

        let sym_contrib = if let Some(best) = syms.first() {
            let extra: f64 = syms
                .iter()
                .skip(1)
                .take(5)
                .enumerate()
                .map(|(i, s)| s.score * (0.35 / (1.0 + i as f64 * 0.25)))
                .sum();
            best.score + extra
        } else {
            0.0
        };

        let raw_score = acc.file_bonus + sym_contrib;
        if raw_score <= 0.0 {
            continue;
        }

        let boosted_score = raw_score * (1.0 + 0.30 * acc.file.rank.max(0.0));
        let why = dedup_preserve_order(acc.why, 8);

        direct_files.push(RankedFile {
            file: acc.file,
            score: boosted_score,
            is_direct_hit: true,
            matched_symbols: syms,
            why,
        });
    }

    direct_files.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.file.rank.total_cmp(&a.file.rank))
            .then_with(|| a.file.path.cmp(&b.file.path))
    });

    if !direct_files.is_empty() {
        let keep_k = opts.top_k.max(1);
        direct_files.truncate(keep_k);
    }

    // 7. 1-hop graph expansion for top 5 direct files and top 6 matched symbols
    let mut files = expand_one_hop_neighbors(db, &direct_files, &file_by_id)?;

    // Sort all files by score DESC
    files.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.is_direct_hit.cmp(&a.is_direct_hit))
            .then_with(|| b.file.rank.total_cmp(&a.file.rank))
            .then_with(|| a.file.path.cmp(&b.file.path))
    });

    // Fill supporting outline for direct files with no matched symbols, and sort symbols per file
    for rf in &mut files {
        if rf.is_direct_hit && rf.matched_symbols.is_empty() {
            let mut outline = db.list_symbols_for_file(rf.file.id)?;
            outline.sort_by(|a, b| {
                b.is_public
                    .cmp(&a.is_public)
                    .then_with(|| b.parent.is_none().cmp(&a.parent.is_none()))
                    .then_with(|| a.start_line.cmp(&b.start_line))
                    .then_with(|| a.id.cmp(&b.id))
            });
            for sym in outline.into_iter().take(MAX_OUTLINE_SYMBOLS) {
                rf.matched_symbols.push(RankedSymbol {
                    symbol: sym,
                    score: 0.0,
                    is_direct_hit: false,
                });
            }
        }

        rf.matched_symbols.sort_by(|a, b| {
            b.score
                .total_cmp(&a.score)
                .then_with(|| b.is_direct_hit.cmp(&a.is_direct_hit))
                .then_with(|| b.symbol.is_public.cmp(&a.symbol.is_public))
                .then_with(|| a.symbol.start_line.cmp(&b.symbol.start_line))
                .then_with(|| a.symbol.id.cmp(&b.symbol.id))
        });
    }

    // 8. Collect up to 24 GraphEdgeView edges between selected files
    let edges = collect_graph_edges(db, &files)?;

    // 9. Collect and merge relevant notes
    let notes = collect_relevant_notes(db, &fts_q, &files)?;

    // 10. Collect up to 6 unique recent git commits touching the top 4 files
    let recent_commits = collect_recent_commits(repo_root, &files);

    Ok(PackResult {
        query: query.to_string(),
        terms,
        notes,
        files,
        edges,
        recent_commits,
    })
}

struct FileAcc {
    file: FileRecord,
    file_bonus: f64,
    symbols: HashMap<i64, RankedSymbol>,
    why: Vec<String>,
}

impl FileAcc {
    fn record_symbol(&mut self, sym: SymbolRecord, delta: f64, is_direct_hit: bool) {
        if let Some(existing) = self.symbols.get_mut(&sym.id) {
            existing.score += delta;
            existing.is_direct_hit |= is_direct_hit;
        } else {
            self.symbols.insert(
                sym.id,
                RankedSymbol {
                    symbol: sym,
                    score: delta,
                    is_direct_hit,
                },
            );
        }
    }
}

struct NeighborCandidate {
    file: FileRecord,
    score: f64,
    reasons: Vec<String>,
    link_count: usize,
}

fn expand_one_hop_neighbors(
    db: &CacheDb,
    direct_files: &[RankedFile],
    file_by_id: &HashMap<i64, FileRecord>,
) -> Result<Vec<RankedFile>, String> {
    let mut result: Vec<RankedFile> = direct_files.to_vec();
    if direct_files.is_empty() {
        return Ok(result);
    }

    let selected_ids: HashSet<i64> = direct_files.iter().map(|rf| rf.file.id).collect();
    let direct_score_by_id: HashMap<i64, f64> =
        direct_files.iter().map(|rf| (rf.file.id, rf.score)).collect();

    let mut candidates: HashMap<i64, NeighborCandidate> = HashMap::new();

    // Check imports from / to the top 5 direct files
    for parent in direct_files.iter().take(5) {
        for imp in db.list_imports_from_file(parent.file.id)? {
            if let Some(target_fid) = imp.resolved_file_id {
                if target_fid != parent.file.id {
                    add_neighbor_candidate(
                        &mut candidates,
                        file_by_id,
                        &selected_ids,
                        target_fid,
                        parent.score,
                        format!("connected via import from {}", parent.file.path),
                    );
                }
            }
        }

        for imp in db.list_importers_of_file(parent.file.id)? {
            if imp.from_file_id != parent.file.id {
                add_neighbor_candidate(
                    &mut candidates,
                    file_by_id,
                    &selected_ids,
                    imp.from_file_id,
                    parent.score,
                    format!("connected via imported by {}", parent.file.path),
                );
            }
        }
    }

    // Check direct cross-file refs of top 6 matched symbols
    let mut all_direct_syms: Vec<&RankedSymbol> = direct_files
        .iter()
        .flat_map(|rf| rf.matched_symbols.iter())
        .filter(|rs| rs.is_direct_hit)
        .collect();
    all_direct_syms.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.symbol.is_public.cmp(&a.symbol.is_public))
            .then_with(|| a.symbol.id.cmp(&b.symbol.id))
    });

    let mut refs_from_file_cache: HashMap<i64, Vec<crate::db::RefRecord>> = HashMap::new();
    let mut defs_by_name_cache: HashMap<String, Vec<SymbolRecord>> = HashMap::new();

    for rs in all_direct_syms.into_iter().take(6) {
        let parent_score = direct_score_by_id
            .get(&rs.symbol.file_id)
            .copied()
            .unwrap_or(0.0);
        if parent_score <= 0.0 {
            continue;
        }

        // Incoming cross-file references targeting this symbol
        let mut incoming_refs = db.list_refs_for_target(&rs.symbol.name, 32)?;
        if rs.symbol.qualified_name != rs.symbol.name {
            let q_refs = db.list_refs_for_target(&rs.symbol.qualified_name, 16)?;
            incoming_refs.extend(q_refs);
        }
        for r in incoming_refs {
            if r.from_file_id != rs.symbol.file_id {
                add_neighbor_candidate(
                    &mut candidates,
                    file_by_id,
                    &selected_ids,
                    r.from_file_id,
                    parent_score,
                    format!(
                        "connected via ref to {} in {}",
                        rs.symbol.name, rs.symbol.file_path
                    ),
                );
            }
        }

        // Outgoing cross-file references originating from this symbol
        if !refs_from_file_cache.contains_key(&rs.symbol.file_id) {
            let file_refs = db.list_refs_from_file(rs.symbol.file_id)?;
            refs_from_file_cache.insert(rs.symbol.file_id, file_refs);
        }
        let mut seen_targets = HashSet::new();
        if let Some(file_refs) = refs_from_file_cache.get(&rs.symbol.file_id) {
            for r in file_refs {
                let belongs_to_sym = match r.from_symbol.as_deref() {
                    Some(from_sym) => {
                        eq_nocase(from_sym, &rs.symbol.name)
                            || eq_nocase(from_sym, &rs.symbol.qualified_name)
                    }
                    None => r.line >= rs.symbol.start_line && r.line <= rs.symbol.end_line,
                };
                if !belongs_to_sym {
                    continue;
                }
                if seen_targets.len() >= 20 {
                    break;
                }
                let target_key = r.target_name.to_lowercase();
                if !seen_targets.insert(target_key.clone()) {
                    continue;
                }

                if !defs_by_name_cache.contains_key(&target_key) {
                    let defs = db.find_symbols_by_name(&r.target_name)?;
                    defs_by_name_cache.insert(target_key.clone(), defs);
                }
                if let Some(defs) = defs_by_name_cache.get(&target_key) {
                    let other_fids: Vec<i64> = defs
                        .iter()
                        .map(|d| d.file_id)
                        .filter(|&fid| fid != rs.symbol.file_id && file_by_id.contains_key(&fid))
                        .collect::<HashSet<i64>>()
                        .into_iter()
                        .collect();
                    if (1..=3).contains(&other_fids.len()) {
                        for target_fid in other_fids {
                            add_neighbor_candidate(
                                &mut candidates,
                                file_by_id,
                                &selected_ids,
                                target_fid,
                                parent_score,
                                format!(
                                    "connected via ref from {}::{}",
                                    rs.symbol.file_path, rs.symbol.name
                                ),
                            );
                        }
                    }
                }
            }
        }
    }

    let mut ranked_neighbors: Vec<NeighborCandidate> = candidates.into_values().collect();
    ranked_neighbors.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| b.link_count.cmp(&a.link_count))
            .then_with(|| b.file.rank.total_cmp(&a.file.rank))
            .then_with(|| a.file.path.cmp(&b.file.path))
    });

    for cand in ranked_neighbors.into_iter().take(MAX_NEIGHBOR_FILES) {
        let why = dedup_preserve_order(cand.reasons, 4);
        result.push(RankedFile {
            file: cand.file,
            score: cand.score,
            is_direct_hit: false,
            matched_symbols: Vec::new(),
            why,
        });
    }

    Ok(result)
}

fn add_neighbor_candidate(
    candidates: &mut HashMap<i64, NeighborCandidate>,
    file_by_id: &HashMap<i64, FileRecord>,
    selected_ids: &HashSet<i64>,
    target_fid: i64,
    parent_score: f64,
    reason: String,
) {
    if selected_ids.contains(&target_fid) {
        return;
    }
    let Some(file) = file_by_id.get(&target_fid) else {
        return;
    };
    let cand_score = 0.35 * parent_score;
    if cand_score <= 0.0 {
        return;
    }

    if let Some(existing) = candidates.get_mut(&target_fid) {
        if cand_score > existing.score {
            existing.score = cand_score;
        }
        if !existing.reasons.contains(&reason) {
            existing.reasons.push(reason);
            existing.link_count += 1;
        }
    } else {
        candidates.insert(
            target_fid,
            NeighborCandidate {
                file: file.clone(),
                score: cand_score,
                reasons: vec![reason],
                link_count: 1,
            },
        );
    }
}

fn collect_graph_edges(db: &CacheDb, files: &[RankedFile]) -> Result<Vec<GraphEdgeView>, String> {
    if files.len() < 2 {
        return Ok(Vec::new());
    }

    let selected_ids: HashSet<i64> = files.iter().map(|rf| rf.file.id).collect();
    let path_by_id: HashMap<i64, String> = files
        .iter()
        .map(|rf| (rf.file.id, rf.file.path.clone()))
        .collect();

    let mut exact_defs: HashMap<String, Vec<i64>> = HashMap::new();
    let mut lower_defs: HashMap<String, Vec<i64>> = HashMap::new();
    for rf in files {
        for sym in db.list_symbols_for_file(rf.file.id)? {
            push_unique_fid(
                exact_defs.entry(sym.name.clone()).or_default(),
                sym.file_id,
            );
            if sym.qualified_name != sym.name {
                push_unique_fid(
                    exact_defs.entry(sym.qualified_name.clone()).or_default(),
                    sym.file_id,
                );
            }
            push_unique_fid(
                lower_defs.entry(sym.name.to_lowercase()).or_default(),
                sym.file_id,
            );
            if sym.qualified_name != sym.name {
                push_unique_fid(
                    lower_defs
                        .entry(sym.qualified_name.to_lowercase())
                        .or_default(),
                    sym.file_id,
                );
            }
        }
    }

    let mut import_edges = Vec::new();
    let mut ref_edges = Vec::new();
    let mut seen_edges: HashSet<(String, String, String, u32)> = HashSet::new();

    for rf in files {
        for imp in db.list_imports_from_file(rf.file.id)? {
            let Some(target_fid) = imp.resolved_file_id else {
                continue;
            };
            if target_fid == rf.file.id || !selected_ids.contains(&target_fid) {
                continue;
            }
            let to_path = imp
                .resolved_path
                .unwrap_or_else(|| path_by_id[&target_fid].clone());
            let key = (
                imp.from_path.clone(),
                to_path.clone(),
                "import".to_string(),
                imp.line,
            );
            if seen_edges.insert(key) {
                import_edges.push(GraphEdgeView {
                    from: imp.from_path,
                    to: to_path,
                    kind: "import".to_string(),
                    line: imp.line,
                });
            }
        }

        for r in db.list_refs_from_file(rf.file.id)? {
            let candidates = exact_defs
                .get(&r.target_name)
                .or_else(|| lower_defs.get(&r.target_name.to_lowercase()));
            let Some(def_fids) = candidates else {
                continue;
            };
            let target_fids: Vec<i64> = def_fids
                .iter()
                .copied()
                .filter(|&fid| fid != rf.file.id && selected_ids.contains(&fid))
                .collect();
            if !(1..=2).contains(&target_fids.len()) {
                continue;
            }
            for target_fid in target_fids {
                let to_path = path_by_id[&target_fid].clone();
                let key = (
                    r.from_path.clone(),
                    to_path.clone(),
                    "ref".to_string(),
                    r.line,
                );
                if seen_edges.insert(key) {
                    ref_edges.push(GraphEdgeView {
                        from: r.from_path.clone(),
                        to: to_path,
                        kind: "ref".to_string(),
                        line: r.line,
                    });
                }
            }
        }
    }

    let mut edges = Vec::with_capacity(MAX_GRAPH_EDGES);
    let mut leftover_imports = Vec::new();
    for edge in import_edges {
        if edges.len() < 16 {
            edges.push(edge);
        } else {
            leftover_imports.push(edge);
        }
    }

    let mut pair_ref_counts: HashMap<(String, String), usize> = HashMap::new();
    let mut leftover_refs = Vec::new();
    for edge in ref_edges {
        let pair = (edge.from.clone(), edge.to.clone());
        let count = pair_ref_counts.entry(pair).or_insert(0);
        if *count < 2 && edges.len() < MAX_GRAPH_EDGES {
            *count += 1;
            edges.push(edge);
        } else {
            leftover_refs.push(edge);
        }
    }

    for edge in leftover_imports.into_iter().chain(leftover_refs) {
        if edges.len() >= MAX_GRAPH_EDGES {
            break;
        }
        edges.push(edge);
    }

    Ok(edges)
}

fn collect_relevant_notes(
    db: &CacheDb,
    fts_q: &str,
    files: &[RankedFile],
) -> Result<Vec<NoteRecord>, String> {
    let all_notes = db.list_notes(None)?;
    if all_notes.is_empty() {
        return Ok(Vec::new());
    }

    let note_by_id: HashMap<i64, &NoteRecord> = all_notes.iter().map(|n| (n.id, n)).collect();
    let selected_paths: HashSet<String> = files
        .iter()
        .map(|rf| normalize_rel_path(&rf.file.path).to_lowercase())
        .collect();
    let mut selected_symbols: HashSet<String> = HashSet::new();
    for rf in files {
        for rs in &rf.matched_symbols {
            selected_symbols.insert(rs.symbol.name.to_lowercase());
            selected_symbols.insert(rs.symbol.qualified_name.to_lowercase());
        }
    }

    let mut merged = Vec::new();
    let mut seen_ids = HashSet::new();

    // 1. FTS5 note hits
    if !fts_q.is_empty() {
        for hit in db.search_fts_notes(fts_q, 10)? {
            if let Some(&note) = note_by_id.get(&hit.note_id) {
                if seen_ids.insert(note.id) {
                    merged.push(note.clone());
                }
            }
        }
    }

    // 2. Notes targeting selected files or matched symbols
    for note in &all_notes {
        if seen_ids.contains(&note.id) {
            continue;
        }
        let target = note.target.trim();
        let matched = if let Some(file_t) = target.strip_prefix("file:") {
            let norm = normalize_rel_path(file_t.trim()).to_lowercase();
            selected_paths.contains(&norm)
        } else if let Some(sym_t) = target.strip_prefix("symbol:") {
            selected_symbols.contains(&sym_t.trim().to_lowercase())
        } else {
            let norm = normalize_rel_path(target).to_lowercase();
            selected_paths.contains(&norm) || selected_symbols.contains(&target.to_lowercase())
        };
        if matched && seen_ids.insert(note.id) {
            merged.push(note.clone());
        }
    }

    // 3. All global repo notes
    for note in &all_notes {
        if note.target.trim().eq_ignore_ascii_case("repo") && seen_ids.insert(note.id) {
            merged.push(note.clone());
        }
    }

    Ok(merged)
}

fn collect_recent_commits(repo_root: &Path, files: &[RankedFile]) -> Vec<GitCommit> {
    let top_paths: Vec<String> = files
        .iter()
        .take(4)
        .map(|rf| rf.file.path.clone())
        .collect();
    if top_paths.is_empty() {
        return Vec::new();
    }
    collect_files_history(repo_root, &top_paths, MAX_RECENT_COMMITS)
}

fn extract_raw_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();

    for ch in input.chars() {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            current.push(ch);
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }

    words
}

fn split_identifier_parts(ident: &str) -> Vec<String> {
    let mut parts = Vec::new();
    for seg in ident.split(['_', '-']) {
        if seg.is_empty() {
            continue;
        }
        parts.extend(split_camel_case(seg));
    }
    parts
}

fn split_camel_case(segment: &str) -> Vec<String> {
    let chars: Vec<char> = segment.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut start = 0usize;

    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let curr = chars[i];
        let next = chars.get(i + 1).copied();

        let boundary = (prev.is_lowercase() && curr.is_uppercase())
            || (prev.is_uppercase()
                && curr.is_uppercase()
                && matches!(next, Some(n) if n.is_lowercase()))
            || (prev.is_numeric() && curr.is_uppercase());

        if boundary {
            let part: String = chars[start..i].iter().collect();
            if !part.is_empty() {
                out.push(part.to_lowercase());
            }
            start = i;
        }
    }

    let tail: String = chars[start..].iter().collect();
    if !tail.is_empty() {
        out.push(tail.to_lowercase());
    }

    out
}

fn is_stop_word(token: &str) -> bool {
    STOP_WORDS.contains(&token)
}

fn sanitize_fts_term(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;

    for ch in raw.chars() {
        if ch.is_control()
            || matches!(
                ch,
                '"' | '*'
                    | '^'
                    | '('
                    | ')'
                    | '{'
                    | '}'
                    | '['
                    | ']'
                    | ':'
                    | '+'
                    | '~'
                    | '\\'
                    | '/'
                    | ';'
                    | ','
                    | '!'
                    | '?'
                    | '\''
                    | '`'
                    | '='
                    | '<'
                    | '>'
                    | '&'
                    | '|'
                    | '@'
                    | '#'
                    | '$'
                    | '%'
            )
        {
            continue;
        }

        if ch.is_whitespace() {
            if !out.is_empty() && !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }

    out.trim()
        .trim_matches(|c| c == '-' || c == '_' || c == '.')
        .trim()
        .to_string()
}

fn normalize_rel_path(path: &str) -> String {
    let slash = path.replace('\\', "/");
    let mut s = slash.as_str();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}

fn normalize_dir_prefix(raw: &str) -> Option<String> {
    let norm = normalize_rel_path(raw.trim());
    let trimmed = norm.trim_matches('/').trim();
    if trimmed.is_empty() || trimmed == "." {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn path_matches_dir_prefix(file_path: &str, prefix: &str) -> bool {
    let norm_file = normalize_rel_path(file_path);
    if cfg!(windows) {
        let f_low = norm_file.to_ascii_lowercase();
        let p_low = prefix.to_ascii_lowercase();
        f_low == p_low || f_low.starts_with(&format!("{}/", p_low))
    } else {
        norm_file == prefix || norm_file.starts_with(&format!("{}/", prefix))
    }
}

fn eq_nocase(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

fn normalize_hit_score(score: f64, max_score: f64, rank_idx: usize) -> f64 {
    if max_score > f64::EPSILON {
        (score / max_score).clamp(0.0, 1.0)
    } else {
        1.0 / (1.0 + rank_idx as f64 * 0.2)
    }
}

fn dedup_preserve_order(items: Vec<String>, cap: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if out.len() >= cap {
            break;
        }
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn push_unique_fid(list: &mut Vec<i64>, fid: i64) {
    if !list.contains(&fid) {
        list.push(fid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::FileIndexEntry;
    use crate::model::{ParseOutput, ParsedImport, ParsedRef, ParsedSymbol, SymbolKind};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempRepoGuard {
        root: PathBuf,
    }

    impl TempRepoGuard {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let root = std::env::temp_dir().join(format!(
                "ctxmap_query_test_{}_{}_{}",
                tag,
                std::process::id(),
                nanos
            ));
            fs::create_dir_all(&root).expect("create temp repo dir");
            Self { root }
        }
    }

    impl Drop for TempRepoGuard {
        fn drop(&mut self) {
            let _ = CacheDb::remove_repo_cache(&self.root);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn tokenize_splits_camel_snake_kebab_and_filters_stop_words() {
        let tokens = tokenize_query("как работает AuthToken и refresh_token в jwt-handler?");
        assert_eq!(
            tokens,
            vec![
                "authtoken",
                "auth",
                "token",
                "refresh_token",
                "refresh",
                "jwt-handler",
                "jwt",
                "handler",
            ]
        );
    }

    #[test]
    fn tokenize_handles_acronyms_and_stop_word_fallback() {
        let acronyms = tokenize_query("where does HTTPServer live");
        assert_eq!(acronyms, vec!["httpserver", "http", "server", "live"]);

        let fallback = tokenize_query("how does it work");
        assert_eq!(fallback, vec!["how", "does", "it", "work"]);

        let single = tokenize_query("x");
        assert_eq!(single, vec!["x"]);

        assert!(tokenize_query("   ").is_empty());
    }

    #[test]
    fn build_fts_query_sanitizes_quotes_and_operators() {
        let terms = vec![
            "auth\"token".to_string(),
            "foo*bar".to_string(),
            "AND".to_string(),
            "---".to_string(),
            "a^b(c):d".to_string(),
        ];
        assert_eq!(
            build_fts_query(&terms),
            "\"authtoken\"* OR \"foobar\"* OR \"AND\"* OR \"abcd\"*"
        );
        assert_eq!(build_fts_query(&[]), "");
    }

    #[test]
    fn pack_query_ranks_expands_neighbors_edges_and_notes() {
        let guard = TempRepoGuard::new("pack");
        let mut db = CacheDb::open(&guard.root).expect("open cache db");

        let auth_entry = FileIndexEntry {
            path: "src/auth.rs".to_string(),
            size_bytes: 200,
            mtime_secs: 100,
            hash: "h1".to_string(),
            content: "pub struct AuthToken { pub sub: String }\npub fn verify_token() {}".to_string(),
            parsed: ParseOutput {
                language: Language::Rust,
                line_count: 10,
                module_doc: Some("Authentication token handling".to_string()),
                symbols: vec![
                    ParsedSymbol {
                        name: "AuthToken".to_string(),
                        qualified_name: "auth::AuthToken".to_string(),
                        kind: SymbolKind::Struct,
                        parent: None,
                        signature: "pub struct AuthToken".to_string(),
                        doc: Some("JWT auth token".to_string()),
                        start_line: 1,
                        end_line: 1,
                        is_public: true,
                    },
                    ParsedSymbol {
                        name: "verify_token".to_string(),
                        qualified_name: "auth::verify_token".to_string(),
                        kind: SymbolKind::Function,
                        parent: None,
                        signature: "pub fn verify_token()".to_string(),
                        doc: None,
                        start_line: 2,
                        end_line: 2,
                        is_public: true,
                    },
                ],
                imports: vec![ParsedImport {
                    raw_target: "crate::crypto".to_string(),
                    line: 1,
                }],
                refs: vec![ParsedRef {
                    from_symbol: Some("verify_token".to_string()),
                    target_name: "hmac_sign".to_string(),
                    line: 2,
                }],
                is_entry_point: false,
            },
        };

        let crypto_entry = FileIndexEntry {
            path: "src/crypto.rs".to_string(),
            size_bytes: 120,
            mtime_secs: 100,
            hash: "h2".to_string(),
            content: "pub fn hmac_sign() {}".to_string(),
            parsed: ParseOutput {
                language: Language::Rust,
                line_count: 5,
                module_doc: None,
                symbols: vec![ParsedSymbol {
                    name: "hmac_sign".to_string(),
                    qualified_name: "crypto::hmac_sign".to_string(),
                    kind: SymbolKind::Function,
                    parent: None,
                    signature: "pub fn hmac_sign()".to_string(),
                    doc: None,
                    start_line: 1,
                    end_line: 1,
                    is_public: true,
                }],
                imports: Vec::new(),
                refs: Vec::new(),
                is_entry_point: false,
            },
        };

        db.upsert_file_batch(&[auth_entry, crypto_entry])
            .expect("upsert files");

        let auth_file = db.get_file_by_path("src/auth.rs").unwrap().unwrap();
        let crypto_file = db.get_file_by_path("src/crypto.rs").unwrap().unwrap();
        let raw_imps = db.list_raw_imports().unwrap();
        let imp_updates: Vec<(i64, Option<i64>)> = raw_imps
            .into_iter()
            .map(|(imp_id, _, _, _, _)| (imp_id, Some(crypto_file.id)))
            .collect();
        db.update_resolved_imports(&imp_updates).unwrap();
        db.update_file_ranks(&[(auth_file.id, 0.8), (crypto_file.id, 0.5)])
            .unwrap();

        db.add_note("repo", "arch", "Global architecture note")
            .unwrap();
        db.add_note("file:src/auth.rs", "gotcha", "Check token expiry")
            .unwrap();

        let opts = PackOptions {
            budget_tokens: 3000,
            top_k: 5,
            dir_filter: Some("src".to_string()),
            lang_filter: Some("rust".to_string()),
            include_code: false,
        };

        let res = run_pack_query(&db, &guard.root, "AuthToken", &opts).expect("run pack query");
        assert!(!res.files.is_empty());
        assert_eq!(res.files[0].file.path, "src/auth.rs");
        assert!(res.files[0].is_direct_hit);
        assert_eq!(res.files[0].matched_symbols[0].symbol.name, "AuthToken");

        // 1-hop neighbor src/crypto.rs should be expanded
        let neighbor = res
            .files
            .iter()
            .find(|f| f.file.path == "src/crypto.rs")
            .expect("neighbor crypto.rs");
        assert!(!neighbor.is_direct_hit);
        assert!(neighbor
            .why
            .iter()
            .any(|w| w.starts_with("connected via")));

        // Edges should contain import and ref edges between src/auth.rs and src/crypto.rs
        assert!(res.edges.iter().any(|e| e.kind == "import"
            && e.from == "src/auth.rs"
            && e.to == "src/crypto.rs"));
        assert!(res.edges.iter().any(|e| e.kind == "ref"
            && e.from == "src/auth.rs"
            && e.to == "src/crypto.rs"));

        // Notes should include both repo note and file note
        assert_eq!(res.notes.len(), 2);
    }
}
