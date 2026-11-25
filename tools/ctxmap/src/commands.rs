use crate::db::{self, CacheDb, CachedRepoInfo, RefRecord};
use crate::git_info::{self, ChurnEntry, DirtyFile, GitCommit, GitOverview};
use crate::graph::{self, ImpactResult, ResolvedTarget, TraceResult};
use crate::model::{
    estimate_tokens, FileRecord, ImportRecord, Language, NoteRecord, SymbolKind, SymbolRecord,
    SyncStats,
};
use crate::query::{self, GraphEdgeView, PackOptions, PackResult, RankedFile};
use crate::scanner;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

// ============================================================================
// Public command entry points
// ============================================================================

pub fn run_map(
    path: &Path,
    budget: usize,
    depth: usize,
    dir_filter: Option<&str>,
    lang_filter: Option<&str>,
    rebuild: bool,
    json: bool,
) -> Result<String, String> {
    let (repo_root, db, sync_stats) = open_and_sync(path, rebuild)?;
    let all_files = db.list_files()?;
    let all_symbols = db.list_symbols()?;
    let all_imports = db.list_imports()?;
    let all_notes = db.list_notes(None)?;
    let git_ov = git_info::collect_git_overview(&repo_root, &db, 5);

    let norm_dir = dir_filter.and_then(normalize_dir_prefix);
    let target_lang = lang_filter
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Language::from_str_name);

    let files: Vec<FileRecord> = all_files
        .into_iter()
        .filter(|f| {
            if let Some(ref prefix) = norm_dir {
                if !path_matches_dir_prefix(&f.path, prefix) {
                    return false;
                }
            }
            if let Some(lang) = target_lang {
                if f.language != lang {
                    return false;
                }
            }
            true
        })
        .collect();

    let mut symbols_by_file: HashMap<i64, Vec<&SymbolRecord>> = HashMap::new();
    for sym in &all_symbols {
        symbols_by_file.entry(sym.file_id).or_default().push(sym);
    }

    let mut importers_by_file: HashMap<i64, HashSet<i64>> = HashMap::new();
    for imp in &all_imports {
        if let Some(target_fid) = imp.resolved_file_id {
            if target_fid != imp.from_file_id {
                importers_by_file
                    .entry(target_fid)
                    .or_default()
                    .insert(imp.from_file_id);
            }
        }
    }

    let total_files = files.len();
    let total_lines: u64 = files.iter().map(|f| u64::from(f.line_count)).sum();
    let total_symbols: usize = files
        .iter()
        .map(|f| symbols_by_file.get(&f.id).map_or(0, Vec::len))
        .sum();

    let mut lang_counts_map: HashMap<Language, usize> = HashMap::new();
    for f in &files {
        *lang_counts_map.entry(f.language).or_insert(0) += 1;
    }
    let mut lang_counts: Vec<(Language, usize)> = lang_counts_map.into_iter().collect();
    lang_counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.as_str().cmp(b.0.as_str())));

    let repo_name = repo_name_from_root(&repo_root);

    let entry_files: Vec<&FileRecord> = {
        let mut v: Vec<&FileRecord> = files.iter().filter(|f| f.is_entry_point).collect();
        v.sort_by(|a, b| b.rank.total_cmp(&a.rank).then_with(|| a.path.cmp(&b.path)));
        v
    };

    let manifest_targets = collect_manifest_targets(&files, &symbols_by_file);

    let core_hubs: Vec<&FileRecord> = {
        let mut v: Vec<&FileRecord> = files.iter().collect();
        v.sort_by(|a, b| {
            let imp_a = importers_by_file.get(&a.id).map_or(0, HashSet::len);
            let imp_b = importers_by_file.get(&b.id).map_or(0, HashSet::len);
            b.rank
                .total_cmp(&a.rank)
                .then_with(|| imp_b.cmp(&imp_a))
                .then_with(|| b.line_count.cmp(&a.line_count))
                .then_with(|| a.path.cmp(&b.path))
        });
        v.into_iter().take(10).collect()
    };

    let module_depth = depth.max(1);
    let mut module_buckets: BTreeMap<String, Vec<&FileRecord>> = BTreeMap::new();
    for f in &files {
        let bucket = dir_bucket_for_path(&f.path, module_depth);
        module_buckets.entry(bucket).or_default().push(f);
    }
    for bucket_files in module_buckets.values_mut() {
        bucket_files.sort_by(|a, b| {
            b.rank
                .total_cmp(&a.rank)
                .then_with(|| b.line_count.cmp(&a.line_count))
                .then_with(|| a.path.cmp(&b.path))
        });
    }

    if json {
        let langs_json: Vec<LangCountJson> = lang_counts
            .iter()
            .map(|(l, c)| LangCountJson {
                language: l.as_str().to_string(),
                files: *c,
            })
            .collect();

        let hubs_json: Vec<MapHubJson> = core_hubs
            .iter()
            .map(|f| MapHubJson {
                path: f.path.clone(),
                language: f.language.as_str().to_string(),
                lines: f.line_count,
                rank: round2(f.rank),
                importers: importers_by_file.get(&f.id).map_or(0, HashSet::len),
                top_symbols: pick_top_symbol_names(symbols_by_file.get(&f.id), 5),
            })
            .collect();

        let modules_json: Vec<MapModuleJson> = ordered_buckets(&module_buckets)
            .into_iter()
            .map(|(dir, list)| MapModuleJson {
                directory: dir.clone(),
                file_count: list.len(),
                total_lines: list.iter().map(|f| u64::from(f.line_count)).sum(),
                files: list
                    .iter()
                    .map(|f| MapModuleFileJson {
                        path: f.path.clone(),
                        language: f.language.as_str().to_string(),
                        lines: f.line_count,
                        rank: round2(f.rank),
                        module_doc: f.module_doc.clone(),
                        top_symbols: pick_top_symbol_names(symbols_by_file.get(&f.id), 4),
                    })
                    .collect(),
            })
            .collect();

        let payload = MapJsonOutput {
            repo_name,
            repo_root: repo_root.to_string_lossy().into_owned(),
            sync: sync_stats,
            dir_filter: norm_dir,
            lang_filter: target_lang.map(|l| l.as_str().to_string()),
            total_files,
            total_lines,
            total_symbols,
            languages: langs_json,
            notes: all_notes,
            entry_points: entry_files.iter().map(|f| f.path.clone()).collect(),
            manifest_targets,
            core_hubs: hubs_json,
            modules: modules_json,
            git: git_ov,
        };
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("Failed to serialize map JSON: {}", e));
    }

    // Build dense, token-budgeted text output.
    let lang_summary: String = if lang_counts.is_empty() {
        "none".to_string()
    } else {
        lang_counts
            .iter()
            .take(8)
            .map(|(l, c)| format!("{}({})", l.as_str(), c))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let mut header = format!(
        "[CTXMAP] {} ({}) | {} files, {} lines, {} symbols | langs: {} | sync: +{} ~{} -{} ({}ms)",
        repo_name,
        repo_root.display(),
        total_files,
        total_lines,
        total_symbols,
        lang_summary,
        sync_stats.added,
        sync_stats.modified,
        sync_stats.removed,
        sync_stats.duration_ms
    );
    if norm_dir.is_some() || target_lang.is_some() {
        let mut filter_parts = Vec::new();
        if let Some(ref d) = norm_dir {
            filter_parts.push(format!("dir={}", d));
        }
        if let Some(l) = target_lang {
            filter_parts.push(format!("lang={}", l.as_str()));
        }
        let _ = write!(header, " | filter: {}", filter_parts.join(", "));
    }

    // Reserve compact [GIT] section first so it isn't starved by large [MODULES] trees.
    let git_budget = (budget / 4).clamp(120, 320);
    let git_section = format_map_git_section(&git_ov, git_budget);
    let git_tokens = estimate_tokens(&git_section);

    let mut out = String::new();
    out.push_str(&header);
    out.push('\n');

    // [NOTES] — show repo and pinned notes first, plus recent file/symbol notes if budget permits.
    let map_notes = select_map_notes(&all_notes);
    if !map_notes.is_empty() {
        let notes_cap = (budget / 5).max(80);
        let mut notes_sec = String::from("\n[NOTES]\n");
        let mut omitted = 0usize;
        for (idx, note) in map_notes.iter().enumerate() {
            let stale_tag = if note.stale { " [stale]" } else { "" };
            let line = format!(
                "  [{}] [{}] {}: {}{}\n",
                note.id, note.kind, note.target, note.body, stale_tag
            );
            if idx > 0 && estimate_tokens(&notes_sec) + estimate_tokens(&line) > notes_cap {
                omitted = map_notes.len() - idx;
                break;
            }
            notes_sec.push_str(&line);
        }
        if omitted > 0 {
            let _ = writeln!(notes_sec, "  ... (+{} more notes; run `ctxmap note list`)", omitted);
        }
        if estimate_tokens(&out) + estimate_tokens(&notes_sec) + git_tokens <= budget {
            out.push_str(&notes_sec);
        }
    }

    // [ENTRY POINTS]
    if !entry_files.is_empty() || !manifest_targets.is_empty() {
        let entry_cap = (budget / 6).max(80);
        let mut entry_sec = String::from("\n[ENTRY POINTS]\n");
        if !entry_files.is_empty() {
            let max_entries = 14usize;
            let shown: Vec<String> = entry_files
                .iter()
                .take(max_entries)
                .map(|f| format!("{} ({}L)", f.path, f.line_count))
                .collect();
            let extra = entry_files.len().saturating_sub(max_entries);
            if extra > 0 {
                let _ = writeln!(entry_sec, "  files: {}, +{} more", shown.join(", "), extra);
            } else {
                let _ = writeln!(entry_sec, "  files: {}", shown.join(", "));
            }
        }
        for mt in &manifest_targets {
            let line = format!("  {}: {}\n", mt.file, mt.targets.join(", "));
            if estimate_tokens(&entry_sec) + estimate_tokens(&line) > entry_cap {
                break;
            }
            entry_sec.push_str(&line);
        }
        if estimate_tokens(&out) + estimate_tokens(&entry_sec) + git_tokens <= budget {
            out.push_str(&entry_sec);
        }
    }

    // [CORE HUBS]
    if !core_hubs.is_empty() {
        let hubs_cap = (budget / 3).max(120);
        let mut hubs_sec = String::from("\n[CORE HUBS]\n");
        for (idx, f) in core_hubs.iter().enumerate() {
            let imp_cnt = importers_by_file.get(&f.id).map_or(0, HashSet::len);
            let syms = pick_top_symbol_names(symbols_by_file.get(&f.id), 4);
            let sym_tail = if syms.is_empty() {
                String::new()
            } else {
                format!(" — {}", syms.join(", "))
            };
            let line = format!(
                "  {} ({:.2}, {} importers, {}L){}\n",
                f.path, f.rank, imp_cnt, f.line_count, sym_tail
            );
            if idx > 0 && estimate_tokens(&hubs_sec) + estimate_tokens(&line) > hubs_cap {
                break;
            }
            hubs_sec.push_str(&line);
        }
        if estimate_tokens(&out) + estimate_tokens(&hubs_sec) + git_tokens <= budget {
            out.push_str(&hubs_sec);
        }
    }

    // [MODULES] — consumes remaining budget cleanly before [GIT].
    let remaining_for_modules = budget
        .saturating_sub(estimate_tokens(&out))
        .saturating_sub(git_tokens)
        .saturating_sub(12);

    if !module_buckets.is_empty() && remaining_for_modules >= 30 {
        let mut mod_sec = String::from("\n[MODULES]\n");
        let ordered = ordered_buckets(&module_buckets);
        let total_buckets = ordered.len();

        for (b_idx, (bucket, list)) in ordered.iter().enumerate() {
            let dir_lines: u64 = list.iter().map(|f| u64::from(f.line_count)).sum();
            let dir_label = if *bucket == "." {
                "./".to_string()
            } else {
                format!("{}/", bucket)
            };
            let dir_header = format!("  {} ({} files, {}L)\n", dir_label, list.len(), dir_lines);

            if estimate_tokens(&mod_sec) + estimate_tokens(&dir_header) > remaining_for_modules {
                let left = total_buckets - b_idx;
                let note = format!("  ... (+{} more modules omitted for budget)\n", left);
                if estimate_tokens(&mod_sec) + estimate_tokens(&note) <= remaining_for_modules {
                    mod_sec.push_str(&note);
                }
                break;
            }
            mod_sec.push_str(&dir_header);

            let max_files_in_bucket = 8usize;
            let mut shown_files = 0usize;
            for f in list.iter().take(max_files_in_bucket) {
                let rel_name = rel_in_bucket(&f.path, bucket);
                let syms = pick_top_symbol_names(symbols_by_file.get(&f.id), 4);
                let doc_part = f
                    .module_doc
                    .as_deref()
                    .map(|d| format!(" | \"{}\"", truncate_one_line(d, 72)))
                    .unwrap_or_default();
                let sym_part = if syms.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", syms.join(", "))
                };
                let file_line = format!(
                    "    {} ({}, {}L){}{}\n",
                    rel_name,
                    f.language.as_str(),
                    f.line_count,
                    doc_part,
                    sym_part
                );
                if estimate_tokens(&mod_sec) + estimate_tokens(&file_line) > remaining_for_modules {
                    break;
                }
                mod_sec.push_str(&file_line);
                shown_files += 1;
            }
            let omitted_in_dir = list.len().saturating_sub(shown_files);
            if omitted_in_dir > 0 {
                let more_line = format!("    ... (+{} more files)\n", omitted_in_dir);
                if estimate_tokens(&mod_sec) + estimate_tokens(&more_line) <= remaining_for_modules {
                    mod_sec.push_str(&more_line);
                }
            }
        }
        out.push_str(&mod_sec);
    }

    if !git_section.is_empty()
        && estimate_tokens(&out) + estimate_tokens(&git_section) <= budget
    {
        out.push_str(&git_section);
    }

    enforce_budget(&mut out, budget);
    Ok(out.trim_end().to_string())
}

pub fn run_pack(
    path: &Path,
    query: &str,
    budget: usize,
    top_k: usize,
    dir_filter: Option<&str>,
    lang_filter: Option<&str>,
    no_code: bool,
    json: bool,
) -> Result<String, String> {
    if query.trim().is_empty() {
        return Err("Query cannot be empty".to_string());
    }

    let (repo_root, db, sync_stats) = open_and_sync(path, false)?;
    let opts = PackOptions {
        budget_tokens: budget,
        top_k: top_k.max(1),
        dir_filter: dir_filter.map(str::to_string),
        lang_filter: lang_filter.map(str::to_string),
        include_code: !no_code,
    };
    let pack = query::run_pack_query(&db, &repo_root, query, &opts)?;

    if json {
        let mut json_files: Vec<PackFileJson> = Vec::with_capacity(pack.files.len());
        for rf in &pack.files {
            let content = if !no_code && rf.is_direct_hit {
                db.get_file_content(rf.file.id)?
            } else {
                None
            };
            let excerpts = match content.as_deref() {
                Some(txt) => collect_symbol_excerpts(rf, txt, 45, 2),
                None => Vec::new(),
            };
            json_files.push(PackFileJson {
                file: rf.file.clone(),
                score: round2(rf.score),
                is_direct_hit: rf.is_direct_hit,
                why: rf.why.clone(),
                matched_symbols: rf
                    .matched_symbols
                    .iter()
                    .map(|rs| PackSymbolJson {
                        symbol: rs.symbol.clone(),
                        score: round2(rs.score),
                        is_direct_hit: rs.is_direct_hit,
                    })
                    .collect(),
                excerpts,
            });
        }

        let payload = PackJsonOutput {
            query: pack.query,
            terms: pack.terms,
            budget_tokens: budget,
            sync_ms: sync_stats.duration_ms,
            matched_files: json_files.len(),
            notes: pack.notes,
            edges: pack.edges,
            files: json_files,
            recent_commits: pack.recent_commits,
        };
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("Failed to serialize pack JSON: {}", e));
    }

    let terms_str = pack.terms.join(", ");
    let matched_count = pack.files.len();

    let notes_sec = format_pack_notes_section(&pack.notes, (budget / 6).max(60));
    let graph_sec = format_pack_graph_section(&pack.edges, (budget / 5).max(80));
    let git_sec = format_pack_git_section(&pack.recent_commits, (budget / 6).max(80));

    let fixed_cost = 40
        + estimate_tokens(&notes_sec)
        + estimate_tokens(&graph_sec)
        + estimate_tokens(&git_sec);
    let files_budget = budget.saturating_sub(fixed_cost);

    let files_sec = format_pack_files_section(&db, &pack, no_code, files_budget)?;

    let assemble = |used_est: usize| -> String {
        let mut s = format!(
            "[PACK] query=\"{}\" | terms=[{}] | matched={} files | budget=~{}/{} tok | sync={}ms\n",
            pack.query, terms_str, matched_count, used_est, budget, sync_stats.duration_ms
        );
        if pack.files.is_empty() && pack.notes.is_empty() {
            s.push_str("\n(no matching files, symbols, or notes found)\n");
            return s;
        }
        s.push_str(&notes_sec);
        s.push_str(&graph_sec);
        s.push_str(&files_sec);
        s.push_str(&git_sec);
        s
    };

    let draft = assemble(0);
    let est = estimate_tokens(&draft).min(budget.max(estimate_tokens(&draft)));
    let mut final_out = assemble(est);
    let final_est = estimate_tokens(&final_out);
    if final_est != est {
        final_out = assemble(final_est);
    }

    enforce_budget(&mut final_out, budget);
    Ok(final_out.trim_end().to_string())
}

pub fn run_focus(
    path: &Path,
    target: &str,
    include_body: bool,
    budget: usize,
    json: bool,
) -> Result<String, String> {
    let (repo_root, db, _sync) = open_and_sync(path, false)?;
    let resolved = graph::resolve_target(&db, target)?;

    match resolved {
        ResolvedTarget::Ambiguous {
            query,
            files,
            symbols,
        } => {
            if json {
                let suggestions: Vec<String> = files
                    .iter()
                    .map(|f| f.path.clone())
                    .chain(
                        symbols
                            .iter()
                            .map(|s| format!("{}:{}", s.file_path, s.qualified_name)),
                    )
                    .collect();
                let payload = FocusAmbiguousJson {
                    kind: "ambiguous",
                    query,
                    files,
                    symbols,
                    suggestions,
                };
                return serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("Failed to serialize focus JSON: {}", e));
            }

            let mut out = format!(
                "[AMBIGUOUS] target=\"{}\" matched {} file(s), {} symbol(s) — refine using one of:\n",
                query,
                files.len(),
                symbols.len()
            );
            if !files.is_empty() {
                out.push_str("\n[FILES]\n");
                for f in files.iter().take(15) {
                    let _ = writeln!(
                        out,
                        "  {} ({}, {}L, rank={:.2})",
                        f.path,
                        f.language.as_str(),
                        f.line_count,
                        f.rank
                    );
                }
            }
            if !symbols.is_empty() {
                out.push_str("\n[SYMBOLS]\n");
                for s in symbols.iter().take(20) {
                    let _ = writeln!(
                        out,
                        "  {}:{} ({}, L{}-L{}) — {}",
                        s.file_path,
                        s.qualified_name,
                        s.kind.as_str(),
                        s.start_line,
                        s.end_line,
                        s.signature
                    );
                }
            }
            enforce_budget(&mut out, budget);
            Ok(out.trim_end().to_string())
        }

        ResolvedTarget::File(file) => {
            let symbols = db.list_symbols_for_file(file.id)?;
            let imports_out = db.list_imports_from_file(file.id)?;
            let importers = db.list_importers_of_file(file.id)?;
            let commits = git_info::collect_file_history(&repo_root, &file.path, 5);
            let notes = collect_notes_for_file(&db, &file, &symbols)?;
            let body = if include_body {
                db.get_file_content(file.id)?
            } else {
                None
            };

            if json {
                let payload = FocusFileJson {
                    kind: "file",
                    file,
                    symbols,
                    imports: imports_out,
                    importers,
                    notes,
                    recent_commits: commits,
                    body,
                };
                return serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("Failed to serialize focus JSON: {}", e));
            }

            let mut out = format!(
                "[FOCUS:FILE] {} | {} | {}L | {}B | rank={:.2}{}\n",
                file.path,
                file.language.as_str(),
                file.line_count,
                file.size_bytes,
                file.rank,
                if file.is_entry_point { " | entry" } else { "" }
            );
            if let Some(ref doc) = file.module_doc {
                let _ = writeln!(out, "doc: {}", doc);
            }

            if !notes.is_empty() {
                out.push_str("\n[NOTES]\n");
                for n in &notes {
                    let stale_tag = if n.stale { " [stale]" } else { "" };
                    let _ = writeln!(
                        out,
                        "  [{}] [{}] {}: {}{}",
                        n.id, n.kind, n.target, n.body, stale_tag
                    );
                }
            }

            let resolved_imps: Vec<&ImportRecord> = imports_out
                .iter()
                .filter(|i| i.resolved_path.is_some())
                .collect();
            let external_imps: Vec<&str> = imports_out
                .iter()
                .filter(|i| i.resolved_path.is_none())
                .map(|i| i.raw_target.as_str())
                .collect();

            if !resolved_imps.is_empty() || !external_imps.is_empty() {
                out.push_str("\n[IMPORTS]\n");
                for imp in resolved_imps.iter().take(25) {
                    if let Some(ref target_p) = imp.resolved_path {
                        let _ = writeln!(
                            out,
                            "  -> {} (raw: {} @ L{})",
                            target_p, imp.raw_target, imp.line
                        );
                    }
                }
                if resolved_imps.len() > 25 {
                    let _ = writeln!(out, "  ... (+{} more internal imports)", resolved_imps.len() - 25);
                }
                if !external_imps.is_empty() {
                    let uniq_ext = dedup_str_preserve(external_imps, 20);
                    let _ = writeln!(out, "  external: {}", uniq_ext.join(", "));
                }
            }

            if !importers.is_empty() {
                out.push_str("\n[IMPORTERS]\n");
                let mut seen_imp_paths = HashSet::new();
                let mut shown = 0usize;
                for imp in &importers {
                    if !seen_imp_paths.insert(imp.from_path.as_str()) {
                        continue;
                    }
                    if shown >= 25 {
                        break;
                    }
                    let _ = writeln!(out, "  <- {} (L{})", imp.from_path, imp.line);
                    shown += 1;
                }
                if importers.len() > shown {
                    let _ = writeln!(out, "  ... (+{} more import sites)", importers.len() - shown);
                }
            }

            if !symbols.is_empty() {
                let sym_cap = if body.is_some() {
                    (budget / 2).max(200)
                } else {
                    budget.saturating_sub(estimate_tokens(&out)).saturating_sub(80)
                };
                let mut sym_sec = String::from("\n[SYMBOLS]\n");
                let mut shown_syms = 0usize;
                for s in &symbols {
                    let vis = if s.is_public { "pub" } else { "priv" };
                    let mut entry = format!(
                        "  L{}-L{} [{}|{}] {}: {}\n",
                        s.start_line,
                        s.end_line,
                        s.kind.as_str(),
                        vis,
                        s.qualified_name,
                        s.signature
                    );
                    if let Some(ref doc) = s.doc {
                        let _ = writeln!(entry, "    // {}", truncate_one_line(doc, 100));
                    }
                    if shown_syms > 0
                        && estimate_tokens(&sym_sec) + estimate_tokens(&entry) > sym_cap
                    {
                        let _ = writeln!(
                            sym_sec,
                            "  ... (+{} more symbols omitted for budget)",
                            symbols.len() - shown_syms
                        );
                        break;
                    }
                    sym_sec.push_str(&entry);
                    shown_syms += 1;
                }
                out.push_str(&sym_sec);
            }

            if !commits.is_empty() {
                let git_sec = format_focus_commits(&commits);
                if estimate_tokens(&out) + estimate_tokens(&git_sec) <= budget {
                    out.push_str(&git_sec);
                }
            }

            if let Some(content) = body {
                let rem = budget.saturating_sub(estimate_tokens(&out)).saturating_sub(15);
                if rem >= 30 {
                    out.push_str("\n[BODY]\n");
                    append_numbered_lines(&mut out, &content, 1, u32::MAX, rem);
                }
            }

            enforce_budget(&mut out, budget);
            Ok(out.trim_end().to_string())
        }

        ResolvedTarget::Symbol(sym) => {
            let callers = collect_symbol_callers(&db, &sym)?;
            let outgoing_refs = collect_symbol_outgoing_refs(&db, &sym)?;
            let notes = collect_notes_for_symbol(&db, &sym)?;
            let content = db.get_file_content(sym.file_id)?;

            if json {
                let body_lines = content
                    .as_deref()
                    .map(|c| slice_lines(c, sym.start_line, sym.end_line));
                let payload = FocusSymbolJson {
                    kind: "symbol",
                    symbol: sym,
                    callers,
                    outgoing_refs,
                    notes,
                    body: body_lines,
                };
                return serde_json::to_string_pretty(&payload)
                    .map_err(|e| format!("Failed to serialize focus JSON: {}", e));
            }

            let vis = if sym.is_public { "pub" } else { "priv" };
            let mut out = format!(
                "[FOCUS:SYMBOL] {}:L{}-L{} | {} | {} | {}\n",
                sym.file_path,
                sym.start_line,
                sym.end_line,
                sym.kind.as_str(),
                vis,
                sym.qualified_name
            );
            let _ = writeln!(out, "sig: {}", sym.signature);
            if let Some(ref doc) = sym.doc {
                let _ = writeln!(out, "doc: {}", doc);
            }

            if !notes.is_empty() {
                out.push_str("\n[NOTES]\n");
                for n in &notes {
                    let stale_tag = if n.stale { " [stale]" } else { "" };
                    let _ = writeln!(
                        out,
                        "  [{}] [{}] {}: {}{}",
                        n.id, n.kind, n.target, n.body, stale_tag
                    );
                }
            }

            if !callers.is_empty() {
                out.push_str("\n[CALLERS]\n");
                let caller_cap = (budget / 4).max(100);
                let mut c_sec = String::new();
                for (idx, c) in callers.iter().take(25).enumerate() {
                    let caller_sym = c.from_symbol.as_deref().unwrap_or("<file>");
                    let line = format!("  <- {}:{} @ L{}\n", c.from_path, caller_sym, c.line);
                    if idx > 0 && estimate_tokens(&c_sec) + estimate_tokens(&line) > caller_cap {
                        let _ = writeln!(c_sec, "  ... (+{} more callers)", callers.len() - idx);
                        break;
                    }
                    c_sec.push_str(&line);
                }
                if callers.len() > 25 {
                    let _ = writeln!(c_sec, "  ... (+{} more callers)", callers.len() - 25);
                }
                out.push_str(&c_sec);
            }

            if !outgoing_refs.is_empty() {
                out.push_str("\n[OUTGOING REFS]\n");
                let formatted: Vec<String> = outgoing_refs
                    .iter()
                    .take(25)
                    .map(|r| format!("{} (L{})", r.target_name, r.line))
                    .collect();
                let extra = outgoing_refs.len().saturating_sub(25);
                if extra > 0 {
                    let _ = writeln!(out, "  -> {}, +{} more", formatted.join(", "), extra);
                } else {
                    let _ = writeln!(out, "  -> {}", formatted.join(", "));
                }
            }

            // Always show numbered code body for single symbol unless budget is exceeded.
            if let Some(ref text) = content {
                let _ = include_body; // single symbol always shows body within budget
                let rem = budget.saturating_sub(estimate_tokens(&out)).saturating_sub(15);
                if rem >= 20 {
                    out.push_str("\n[BODY]\n");
                    append_numbered_lines(&mut out, text, sym.start_line, sym.end_line, rem);
                }
            }

            enforce_budget(&mut out, budget);
            Ok(out.trim_end().to_string())
        }
    }
}

pub fn run_impact(
    path: &Path,
    target: &str,
    depth: usize,
    json: bool,
) -> Result<String, String> {
    let (_repo_root, db, _sync) = open_and_sync(path, false)?;
    let clamped_depth = depth.clamp(1, 6);
    let impact: ImpactResult = graph::compute_impact(&db, target, clamped_depth)?;

    if json {
        return serde_json::to_string_pretty(&impact)
            .map_err(|e| format!("Failed to serialize impact JSON: {}", e));
    }

    let mut out = format!(
        "[IMPACT] target={} ({}) | depth<={} | direct={} | transitive={} | total={}\n",
        impact.root_label,
        impact.root_file,
        clamped_depth,
        impact.direct_count,
        impact.transitive_count,
        impact.nodes.len()
    );

    if !impact.notes.is_empty() {
        out.push_str("\n[NOTES]\n");
        for n in &impact.notes {
            let stale_tag = if n.stale { " [stale]" } else { "" };
            let _ = writeln!(
                out,
                "  [{}] [{}] {}: {}{}",
                n.id, n.kind, n.target, n.body, stale_tag
            );
        }
    }

    if impact.nodes.is_empty() {
        out.push_str("\n(no reverse dependents found)\n");
        return Ok(out.trim_end().to_string());
    }

    let mut by_depth: BTreeMap<usize, Vec<&graph::ImpactNode>> = BTreeMap::new();
    for node in &impact.nodes {
        by_depth.entry(node.depth).or_default().push(node);
    }

    for (hop, list) in by_depth {
        if hop == 1 {
            let _ = writeln!(out, "\n[HOP 1 - DIRECT] ({})", list.len());
        } else {
            let _ = writeln!(out, "\n[HOP {}] ({})", hop, list.len());
        }
        for node in list {
            let test_tag = if node.is_test { "[TEST] " } else { "" };
            let sym_part = node
                .symbol_name
                .as_deref()
                .map(|s| format!(":{}", s))
                .unwrap_or_default();
            let line_part = node
                .line
                .map(|l| format!(" @ L{}", l))
                .unwrap_or_default();
            let _ = writeln!(
                out,
                "  {}{}{} ({}{}, rank={:.2})",
                test_tag, node.file_path, sym_part, node.relation, line_part, node.rank
            );
        }
    }

    Ok(out.trim_end().to_string())
}

pub fn run_trace(
    path: &Path,
    from: &str,
    to: &str,
    undirected: bool,
    json: bool,
) -> Result<String, String> {
    let (_repo_root, db, _sync) = open_and_sync(path, false)?;
    let trace: TraceResult = graph::trace_shortest_path(&db, from, to, undirected)?;

    if json {
        return serde_json::to_string_pretty(&trace)
            .map_err(|e| format!("Failed to serialize trace JSON: {}", e));
    }

    let edge_hops = trace.hops.len().saturating_sub(1);
    let mut out = format!(
        "[TRACE] from=\"{}\" to=\"{}\" | found={} | dir={} | hops={}\n",
        trace.from,
        trace.to,
        if trace.found { "yes" } else { "no" },
        trace.direction,
        edge_hops
    );

    if !trace.found || trace.hops.is_empty() {
        let _ = writeln!(
            out,
            "No dependency/reference path found between \"{}\" and \"{}\".",
            trace.from, trace.to
        );
        return Ok(out.trim_end().to_string());
    }

    if trace.hops.len() == 1 {
        let h = &trace.hops[0];
        let label = format_trace_node(h);
        let _ = writeln!(out, "{} (same file)", label);
        return Ok(out.trim_end().to_string());
    }

    let mut chain = format_trace_node(&trace.hops[0]);
    for hop in &trace.hops[1..] {
        let line_part = hop
            .line
            .map(|l| format!(":L{}", l))
            .unwrap_or_default();
        let next_label = format_trace_node(hop);
        let _ = write!(chain, " --({}{})--> {}", hop.via, line_part, next_label);
    }
    let _ = writeln!(out, "{}", chain);

    Ok(out.trim_end().to_string())
}

pub fn run_git(
    path: &Path,
    limit: usize,
    since: Option<&str>,
    json: bool,
) -> Result<String, String> {
    let (repo_root, db, _sync) = open_and_sync(path, false)?;
    let ov = git_info::collect_git_overview(&repo_root, &db, limit);
    let since_clean = since.map(str::trim).filter(|s| !s.is_empty());
    let since_diff = since_clean
        .map(|s| git_info::collect_diff_symbols(&repo_root, &db, Some(s)))
        .unwrap_or_default();

    if json {
        let payload = GitJsonOutput {
            repo_root: repo_root.to_string_lossy().into_owned(),
            is_git_repo: ov.is_git_repo,
            branch: ov.branch,
            head_short: ov.head_short,
            dirty_files: ov.dirty_files,
            since_ref: since_clean.map(str::to_string),
            since_diff,
            recent_commits: ov.recent_commits,
            hotspots: ov.hotspots,
        };
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("Failed to serialize git JSON: {}", e));
    }

    if !ov.is_git_repo {
        return Ok(format!(
            "[GIT] Not a git repository ({}).",
            repo_root.display()
        ));
    }

    let head_display = if ov.head_short.is_empty() {
        "(unborn HEAD)"
    } else {
        ov.head_short.as_str()
    };
    let branch_display = if ov.branch.is_empty() {
        "(detached)"
    } else {
        ov.branch.as_str()
    };

    let mut out = format!(
        "[GIT] branch={} | head={} | dirty={} | commits={}\n",
        branch_display,
        head_display,
        ov.dirty_files.len(),
        ov.recent_commits.len()
    );

    if !ov.dirty_files.is_empty() {
        out.push_str("\n[DIRTY]\n");
        for d in &ov.dirty_files {
            out.push_str(&format_dirty_line(d));
        }
    }

    if let Some(s_ref) = since_clean {
        let _ = writeln!(out, "\n[DIFF SINCE {}]", s_ref);
        if since_diff.is_empty() {
            out.push_str("  (no diff entries)\n");
        } else {
            for d in &since_diff {
                out.push_str(&format_dirty_line(d));
            }
        }
    }

    if !ov.recent_commits.is_empty() {
        out.push_str("\n[RECENT COMMITS]\n");
        for c in &ov.recent_commits {
            let _ = writeln!(out, "  {} {} {}: {}", c.hash, c.date, c.author, c.subject);
            if !c.files.is_empty() {
                let shown: Vec<&str> = c.files.iter().take(6).map(String::as_str).collect();
                let extra = c.files.len().saturating_sub(6);
                if extra > 0 {
                    let _ = writeln!(out, "    files: {}, +{} more", shown.join(", "), extra);
                } else {
                    let _ = writeln!(out, "    files: {}", shown.join(", "));
                }
            }
        }
    }

    if !ov.hotspots.is_empty() {
        out.push_str("\n[HOTSPOTS]\n");
        for h in &ov.hotspots {
            let _ = writeln!(out, "  {} ({} touches)", h.path, h.touches);
        }
    }

    Ok(out.trim_end().to_string())
}

pub fn run_note_add(path: &Path, target: &str, kind: &str, body: &str) -> Result<String, String> {
    let t = target.trim();
    let b = body.trim();
    if t.is_empty() {
        return Err("Note target cannot be empty".to_string());
    }
    if b.is_empty() {
        return Err("Note body cannot be empty".to_string());
    }
    let k = match kind.trim() {
        "" => "arch",
        other => other,
    };

    let (_repo_root, mut db, _sync) = open_and_sync(path, false)?;
    let id = db.add_note(t, k, b)?;

    let stale = db
        .list_notes(Some(t))?
        .into_iter()
        .find(|n| n.id == id)
        .is_some_and(|n| n.stale);
    let stale_tag = if stale { " [stale]" } else { "" };

    Ok(format!(
        "Added note #{} [{}] {}: {}{}",
        id, k, t, b, stale_tag
    ))
}

pub fn run_note_list(
    path: &Path,
    target_filter: Option<&str>,
    json: bool,
) -> Result<String, String> {
    let (_repo_root, db, _sync) = open_and_sync(path, false)?;
    let notes = db.list_notes(target_filter)?;

    if json {
        return serde_json::to_string_pretty(&notes)
            .map_err(|e| format!("Failed to serialize notes JSON: {}", e));
    }

    if notes.is_empty() {
        return match target_filter.map(str::trim).filter(|s| !s.is_empty()) {
            Some(f) => Ok(format!("No notes found for '{}'.", f)),
            None => Ok("No notes found.".to_string()),
        };
    }

    let mut out = format!("[NOTES] count={}\n", notes.len());
    for n in &notes {
        let stale_tag = if n.stale { " [stale]" } else { "" };
        let _ = writeln!(
            out,
            "  [{}] [{}] {}: {}{} ({})",
            n.id, n.kind, n.target, n.body, stale_tag, n.created_at
        );
    }
    Ok(out.trim_end().to_string())
}

pub fn run_note_search(path: &Path, query: &str, json: bool) -> Result<String, String> {
    let q_trim = query.trim();
    if q_trim.is_empty() {
        return Err("Search query cannot be empty".to_string());
    }

    let (_repo_root, db, _sync) = open_and_sync(path, false)?;
    let all_notes = db.list_notes(None)?;
    let note_by_id: HashMap<i64, NoteRecord> =
        all_notes.iter().cloned().map(|n| (n.id, n)).collect();

    let terms = query::tokenize_query(q_trim);
    let fts_q = query::build_fts_query(&terms);

    let mut results: Vec<NoteRecord> = Vec::new();
    let mut seen_ids = HashSet::new();

    if !fts_q.is_empty() {
        for hit in db.search_fts_notes(&fts_q, 50)? {
            if let Some(n) = note_by_id.get(&hit.note_id) {
                if seen_ids.insert(n.id) {
                    results.push(n.clone());
                }
            }
        }
    }

    // Substring fallback so partial identifiers / symbols / non-FTS tokens still match.
    let q_lower = q_trim.to_lowercase();
    for n in &all_notes {
        if seen_ids.contains(&n.id) {
            continue;
        }
        let hay_match = n.target.to_lowercase().contains(&q_lower)
            || n.kind.to_lowercase().contains(&q_lower)
            || n.body.to_lowercase().contains(&q_lower)
            || (!terms.is_empty()
                && terms.iter().all(|t| {
                    let tl = t.to_lowercase();
                    n.target.to_lowercase().contains(&tl)
                        || n.kind.to_lowercase().contains(&tl)
                        || n.body.to_lowercase().contains(&tl)
                }));
        if hay_match && seen_ids.insert(n.id) {
            results.push(n.clone());
        }
    }

    if json {
        return serde_json::to_string_pretty(&results)
            .map_err(|e| format!("Failed to serialize note search JSON: {}", e));
    }

    if results.is_empty() {
        return Ok(format!("No notes matching '{}'.", q_trim));
    }

    let mut out = format!("[NOTES SEARCH] query=\"{}\" | hits={}\n", q_trim, results.len());
    for n in &results {
        let stale_tag = if n.stale { " [stale]" } else { "" };
        let _ = writeln!(
            out,
            "  [{}] [{}] {}: {}{} ({})",
            n.id, n.kind, n.target, n.body, stale_tag, n.created_at
        );
    }
    Ok(out.trim_end().to_string())
}

pub fn run_note_rm(path: &Path, id: i64) -> Result<String, String> {
    let repo_root = db::resolve_repo_root(path)?;
    let mut db = CacheDb::open(&repo_root)?;
    if db.remove_note(id)? {
        Ok(format!("Removed note #{}.", id))
    } else {
        Err(format!("Note #{} not found.", id))
    }
}

pub fn run_status(path: &Path, json: bool) -> Result<String, String> {
    let repo_root = db::resolve_repo_root(path)?;
    let db_path = db::repo_db_path(&repo_root);
    let cached = db_path.exists();

    if !cached {
        let is_git = git_info::is_git_repo(&repo_root);
        if json {
            let payload = StatusJsonOutput {
                repo_name: repo_name_from_root(&repo_root),
                repo_root: repo_root.to_string_lossy().into_owned(),
                cached: false,
                db_path: db_path.to_string_lossy().into_owned(),
                db_size_bytes: 0,
                last_sync_at: None,
                files: 0,
                lines: 0,
                symbols: 0,
                imports: 0,
                resolved_imports: 0,
                refs: 0,
                notes: 0,
                stale_notes: 0,
                languages: Vec::new(),
                is_git_repo: is_git,
                git_branch: String::new(),
                git_head: String::new(),
                git_dirty_count: 0,
            };
            return serde_json::to_string_pretty(&payload)
                .map_err(|e| format!("Failed to serialize status JSON: {}", e));
        }

        return Ok(format!(
            "[STATUS] {} ({})\n  cached: no (db: {})\n  git: {}\n  hint: run `ctxmap map` to index this repository.",
            repo_name_from_root(&repo_root),
            repo_root.display(),
            db_path.display(),
            if is_git { "yes" } else { "no" }
        ));
    }

    let db = CacheDb::open(&repo_root)?;
    let db_size_bytes = fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0);
    let last_sync_at = db.get_meta("last_sync_at")?;
    let counts = db.status_counts()?;
    let notes = db.list_notes(None)?;
    let git_st = git_info::collect_git_status_summary(&repo_root);

    let stale_notes = notes.iter().filter(|n| n.stale).count();

    if json {
        let payload = StatusJsonOutput {
            repo_name: repo_name_from_root(&repo_root),
            repo_root: repo_root.to_string_lossy().into_owned(),
            cached: true,
            db_path: db_path.to_string_lossy().into_owned(),
            db_size_bytes,
            last_sync_at,
            files: counts.files,
            lines: counts.total_lines,
            symbols: counts.symbols,
            imports: counts.imports,
            resolved_imports: counts.resolved_imports,
            refs: counts.refs,
            notes: notes.len(),
            stale_notes,
            languages: counts
                .lang_counts
                .iter()
                .map(|(l, c)| LangCountJson {
                    language: l.as_str().to_string(),
                    files: *c,
                })
                .collect(),
            is_git_repo: git_st.is_git_repo,
            git_branch: git_st.branch,
            git_head: git_st.head_short,
            git_dirty_count: git_st.dirty_count,
        };
        return serde_json::to_string_pretty(&payload)
            .map_err(|e| format!("Failed to serialize status JSON: {}", e));
    }

    let langs_str = if counts.lang_counts.is_empty() {
        "none".to_string()
    } else {
        counts
            .lang_counts
            .iter()
            .take(8)
            .map(|(l, c)| format!("{}({})", l.as_str(), c))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let git_str = if git_st.is_git_repo {
        let head = if git_st.head_short.is_empty() {
            "unborn"
        } else {
            git_st.head_short.as_str()
        };
        format!(
            "branch={} @ {} (dirty={})",
            git_st.branch,
            head,
            git_st.dirty_count
        )
    } else {
        "no".to_string()
    };

    let out = format!(
        "[STATUS] {} ({})\n  cache: {} ({} KB) | synced: {}\n  index: {} files, {} lines, {} symbols, {}/{} resolved imports, {} refs\n  notes: {} ({} stale) | langs: {}\n  git: {}",
        repo_name_from_root(&repo_root),
        repo_root.display(),
        db_path.display(),
        (db_size_bytes + 1023) / 1024,
        last_sync_at.as_deref().unwrap_or("never"),
        counts.files,
        counts.total_lines,
        counts.symbols,
        counts.resolved_imports,
        counts.imports,
        counts.refs,
        notes.len(),
        stale_notes,
        langs_str,
        git_str
    );

    Ok(out)
}

pub fn run_cache_list(json: bool) -> Result<String, String> {
    let repos: Vec<CachedRepoInfo> = CacheDb::list_cached_repos()?;

    if json {
        return serde_json::to_string_pretty(&repos)
            .map_err(|e| format!("Failed to serialize cache list JSON: {}", e));
    }

    let dir = db::cache_dir();
    let mut out = format!("[CACHE] dir={} | repos={}\n", dir.display(), repos.len());
    if repos.is_empty() {
        out.push_str("  (no cached repositories)");
        return Ok(out);
    }

    for r in &repos {
        let kb = (r.db_size_bytes + 1023) / 1024;
        let sync_str = if r.last_sync_at.is_empty() {
            "never"
        } else {
            r.last_sync_at.as_str()
        };
        let _ = writeln!(
            out,
            "  {} | {} files, {} symbols, {} notes | {} KB | synced={} | {}",
            r.repo_root,
            r.file_count,
            r.symbol_count,
            r.note_count,
            kb,
            sync_str,
            r.db_path.display()
        );
    }

    Ok(out.trim_end().to_string())
}

pub fn run_cache_clean(path: Option<&Path>, all: bool) -> Result<String, String> {
    if all {
        let removed = CacheDb::clean_all_caches()?;
        return Ok(format!(
            "Cleaned {} cached repository database(s).",
            removed
        ));
    }

    let target = path.unwrap_or_else(|| Path::new("."));
    let repo_root = match db::resolve_repo_root(target) {
        Ok(root) => root,
        Err(_) => target.to_path_buf(),
    };

    if CacheDb::remove_repo_cache(&repo_root)? {
        Ok(format!("Removed cache for '{}'.", repo_root.display()))
    } else {
        Ok(format!("No cache found for '{}'.", repo_root.display()))
    }
}

pub fn run_cache_rebuild(path: &Path) -> Result<String, String> {
    let (repo_root, db, stats) = open_and_sync(path, true)?;
    let symbol_count = db.list_symbols()?.len();
    let import_count = db.list_imports()?.len();
    let db_size = fs::metadata(db.db_path()).map(|m| m.len()).unwrap_or(0);

    Ok(format!(
        "Rebuilt cache for '{}' in {}ms: {} files, {} symbols, {} imports ({} KB) -> {}",
        repo_root.display(),
        stats.duration_ms,
        stats.total_files,
        symbol_count,
        import_count,
        (db_size + 1023) / 1024,
        db.db_path().display()
    ))
}

// ============================================================================
// JSON serialization schemas
// ============================================================================

#[derive(Serialize)]
struct LangCountJson {
    language: String,
    files: usize,
}

#[derive(Serialize)]
struct ManifestTargetJson {
    file: String,
    targets: Vec<String>,
}

#[derive(Serialize)]
struct MapHubJson {
    path: String,
    language: String,
    lines: u32,
    rank: f64,
    importers: usize,
    top_symbols: Vec<String>,
}

#[derive(Serialize)]
struct MapModuleFileJson {
    path: String,
    language: String,
    lines: u32,
    rank: f64,
    module_doc: Option<String>,
    top_symbols: Vec<String>,
}

#[derive(Serialize)]
struct MapModuleJson {
    directory: String,
    file_count: usize,
    total_lines: u64,
    files: Vec<MapModuleFileJson>,
}

#[derive(Serialize)]
struct MapJsonOutput {
    repo_name: String,
    repo_root: String,
    sync: SyncStats,
    dir_filter: Option<String>,
    lang_filter: Option<String>,
    total_files: usize,
    total_lines: u64,
    total_symbols: usize,
    languages: Vec<LangCountJson>,
    notes: Vec<NoteRecord>,
    entry_points: Vec<String>,
    manifest_targets: Vec<ManifestTargetJson>,
    core_hubs: Vec<MapHubJson>,
    modules: Vec<MapModuleJson>,
    git: GitOverview,
}

#[derive(Serialize)]
struct PackExcerptJson {
    symbol: String,
    start_line: u32,
    end_line: u32,
    lines: Vec<String>,
}

#[derive(Serialize)]
struct PackSymbolJson {
    symbol: SymbolRecord,
    score: f64,
    is_direct_hit: bool,
}

#[derive(Serialize)]
struct PackFileJson {
    file: FileRecord,
    score: f64,
    is_direct_hit: bool,
    why: Vec<String>,
    matched_symbols: Vec<PackSymbolJson>,
    excerpts: Vec<PackExcerptJson>,
}

#[derive(Serialize)]
struct PackJsonOutput {
    query: String,
    terms: Vec<String>,
    budget_tokens: usize,
    sync_ms: u64,
    matched_files: usize,
    notes: Vec<NoteRecord>,
    edges: Vec<GraphEdgeView>,
    files: Vec<PackFileJson>,
    recent_commits: Vec<GitCommit>,
}

#[derive(Serialize)]
struct FocusAmbiguousJson {
    kind: &'static str,
    query: String,
    files: Vec<FileRecord>,
    symbols: Vec<SymbolRecord>,
    suggestions: Vec<String>,
}

#[derive(Serialize)]
struct FocusFileJson {
    kind: &'static str,
    file: FileRecord,
    symbols: Vec<SymbolRecord>,
    imports: Vec<ImportRecord>,
    importers: Vec<ImportRecord>,
    notes: Vec<NoteRecord>,
    recent_commits: Vec<GitCommit>,
    body: Option<String>,
}

#[derive(Serialize)]
struct FocusSymbolJson {
    kind: &'static str,
    symbol: SymbolRecord,
    callers: Vec<RefRecord>,
    outgoing_refs: Vec<RefRecord>,
    notes: Vec<NoteRecord>,
    body: Option<Vec<String>>,
}

#[derive(Serialize)]
struct GitJsonOutput {
    repo_root: String,
    is_git_repo: bool,
    branch: String,
    head_short: String,
    dirty_files: Vec<DirtyFile>,
    since_ref: Option<String>,
    since_diff: Vec<DirtyFile>,
    recent_commits: Vec<GitCommit>,
    hotspots: Vec<ChurnEntry>,
}

#[derive(Serialize)]
struct StatusJsonOutput {
    repo_name: String,
    repo_root: String,
    cached: bool,
    db_path: String,
    db_size_bytes: u64,
    last_sync_at: Option<String>,
    files: usize,
    lines: u64,
    symbols: usize,
    imports: usize,
    resolved_imports: usize,
    refs: usize,
    notes: usize,
    stale_notes: usize,
    languages: Vec<LangCountJson>,
    is_git_repo: bool,
    git_branch: String,
    git_head: String,
    git_dirty_count: usize,
}

// ============================================================================
// Internal formatting & query helpers
// ============================================================================

fn open_and_sync(path: &Path, rebuild: bool) -> Result<(PathBuf, CacheDb, SyncStats), String> {
    let repo_root = db::resolve_repo_root(path)?;
    let mut db = CacheDb::open(&repo_root)?;
    let stats = scanner::sync_repo(&mut db, rebuild)?;
    Ok((repo_root, db, stats))
}

fn repo_name_from_root(root: &Path) -> String {
    root.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("repo")
        .to_string()
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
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

fn dir_bucket_for_path(rel_path: &str, depth: usize) -> String {
    let norm = normalize_rel_path(rel_path);
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 1 {
        return ".".to_string();
    }
    let dir_parts = &parts[..parts.len() - 1];
    let take_n = dir_parts.len().min(depth.max(1));
    dir_parts[..take_n].join("/")
}

fn ordered_buckets<'a>(
    buckets: &'a BTreeMap<String, Vec<&'a FileRecord>>,
) -> Vec<(&'a String, &'a Vec<&'a FileRecord>)> {
    let mut out = Vec::with_capacity(buckets.len());
    if let Some((k, v)) = buckets.get_key_value(".") {
        out.push((k, v));
    }
    for (k, v) in buckets {
        if k != "." {
            out.push((k, v));
        }
    }
    out
}

fn rel_in_bucket<'a>(file_path: &'a str, bucket: &str) -> &'a str {
    if bucket == "." {
        file_path
    } else {
        file_path
            .strip_prefix(bucket)
            .and_then(|s| s.strip_prefix('/'))
            .unwrap_or(file_path)
    }
}

fn pick_top_symbol_names(syms: Option<&Vec<&SymbolRecord>>, max_count: usize) -> Vec<String> {
    let Some(list) = syms else {
        return Vec::new();
    };
    let mut sorted: Vec<&SymbolRecord> = list
        .iter()
        .copied()
        .filter(|s| s.kind != SymbolKind::Impl)
        .collect();
    if sorted.is_empty() {
        sorted = list.clone();
    }
    sorted.sort_by(|a, b| {
        b.is_public
            .cmp(&a.is_public)
            .then_with(|| a.parent.is_some().cmp(&b.parent.is_some()))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for s in sorted {
        let label = if s.qualified_name.len() <= 36 {
            s.qualified_name.clone()
        } else {
            s.name.clone()
        };
        if seen.insert(label.clone()) {
            out.push(label);
            if out.len() >= max_count {
                break;
            }
        }
    }
    out
}

fn collect_manifest_targets(
    files: &[FileRecord],
    symbols_by_file: &HashMap<i64, Vec<&SymbolRecord>>,
) -> Vec<ManifestTargetJson> {
    let mut out = Vec::new();
    for f in files {
        let fname = f
            .path
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(&f.path)
            .to_ascii_lowercase();
        let is_manifest = matches!(
            fname.as_str(),
            "cargo.toml" | "package.json" | "cmakelists.txt" | "pyproject.toml" | "makefile"
        );
        if !is_manifest {
            continue;
        }
        let Some(syms) = symbols_by_file.get(&f.id) else {
            continue;
        };
        let mut targets = Vec::new();
        for s in syms {
            if matches!(s.kind, SymbolKind::Target | SymbolKind::Module) {
                let label = if s.qualified_name.contains("::") {
                    s.qualified_name.clone()
                } else {
                    s.name.clone()
                };
                if !targets.contains(&label) {
                    targets.push(label);
                }
            }
        }
        if !targets.is_empty() {
            out.push(ManifestTargetJson {
                file: f.path.clone(),
                targets,
            });
        }
    }
    out
}

fn select_map_notes(all_notes: &[NoteRecord]) -> Vec<&NoteRecord> {
    let mut pinned: Vec<&NoteRecord> = Vec::new();
    let mut others: Vec<&NoteRecord> = Vec::new();
    for n in all_notes {
        let t_l = n.target.trim().to_ascii_lowercase();
        let k_l = n.kind.trim().to_ascii_lowercase();
        if t_l == "repo" || k_l == "pin" || k_l == "pinned" {
            pinned.push(n);
        } else {
            others.push(n);
        }
    }
    if pinned.is_empty() {
        others.into_iter().take(6).collect()
    } else {
        pinned.extend(others.into_iter().take(4));
        pinned
    }
}

fn format_map_git_section(ov: &GitOverview, max_tokens: usize) -> String {
    if !ov.is_git_repo || max_tokens < 24 {
        return String::new();
    }
    let branch = if ov.branch.is_empty() {
        "(detached)"
    } else {
        ov.branch.as_str()
    };
    let head = if ov.head_short.is_empty() {
        "(unborn)"
    } else {
        ov.head_short.as_str()
    };

    let mut s = format!(
        "\n[GIT]\n  branch={} @ {} | dirty={}\n",
        branch,
        head,
        ov.dirty_files.len()
    );

    for d in ov.dirty_files.iter().take(8) {
        let line = format_dirty_line(d);
        if estimate_tokens(&s) + estimate_tokens(&line) > max_tokens {
            return s;
        }
        s.push_str(&line);
    }

    for c in ov.recent_commits.iter().take(5) {
        let line = format!("  {} {} {}: {}\n", c.hash, c.date, c.author, c.subject);
        if estimate_tokens(&s) + estimate_tokens(&line) > max_tokens {
            return s;
        }
        s.push_str(&line);
    }

    if !ov.hotspots.is_empty() {
        let spots: Vec<String> = ov
            .hotspots
            .iter()
            .take(5)
            .map(|h| format!("{}({})", h.path, h.touches))
            .collect();
        let line = format!("  hotspots: {}\n", spots.join(", "));
        if estimate_tokens(&s) + estimate_tokens(&line) <= max_tokens {
            s.push_str(&line);
        }
    }

    s
}

fn format_dirty_line(d: &DirtyFile) -> String {
    if d.changed_symbols.is_empty() {
        format!("  [{}] {}\n", d.status, d.path)
    } else {
        let shown: Vec<&str> = d
            .changed_symbols
            .iter()
            .take(6)
            .map(String::as_str)
            .collect();
        let extra = d.changed_symbols.len().saturating_sub(6);
        if extra > 0 {
            format!(
                "  [{}] {} (changed: {}, +{} more)\n",
                d.status,
                d.path,
                shown.join(", "),
                extra
            )
        } else {
            format!("  [{}] {} (changed: {})\n", d.status, d.path, shown.join(", "))
        }
    }
}

fn format_pack_notes_section(notes: &[NoteRecord], max_tokens: usize) -> String {
    if notes.is_empty() || max_tokens < 20 {
        return String::new();
    }
    let mut s = String::from("\n[NOTES]\n");
    for (idx, n) in notes.iter().enumerate() {
        let stale_tag = if n.stale { " [stale]" } else { "" };
        let line = format!(
            "  [{}] [{}] {}: {}{}\n",
            n.id, n.kind, n.target, n.body, stale_tag
        );
        if idx > 0 && estimate_tokens(&s) + estimate_tokens(&line) > max_tokens {
            let _ = writeln!(s, "  ... (+{} more notes)", notes.len() - idx);
            break;
        }
        s.push_str(&line);
    }
    s
}

fn format_pack_graph_section(edges: &[GraphEdgeView], max_tokens: usize) -> String {
    if edges.is_empty() || max_tokens < 20 {
        return String::new();
    }
    let mut s = String::from("\n[GRAPH]\n");
    for (idx, e) in edges.iter().enumerate() {
        let line = format!("  {} -> {} ({}:L{})\n", e.from, e.to, e.kind, e.line);
        if idx > 0 && estimate_tokens(&s) + estimate_tokens(&line) > max_tokens {
            let _ = writeln!(s, "  ... (+{} more edges)", edges.len() - idx);
            break;
        }
        s.push_str(&line);
    }
    s
}

fn format_pack_git_section(commits: &[GitCommit], max_tokens: usize) -> String {
    if commits.is_empty() || max_tokens < 20 {
        return String::new();
    }
    let mut s = String::from("\n[RECENT GIT]\n");
    for (idx, c) in commits.iter().enumerate() {
        let files_part = if c.files.is_empty() {
            String::new()
        } else {
            let shown: Vec<&str> = c.files.iter().take(4).map(String::as_str).collect();
            format!(" [{}]", shown.join(", "))
        };
        let line = format!(
            "  {} {} {}: {}{}\n",
            c.hash, c.date, c.author, c.subject, files_part
        );
        if idx > 0 && estimate_tokens(&s) + estimate_tokens(&line) > max_tokens {
            break;
        }
        s.push_str(&line);
    }
    s
}

fn format_pack_files_section(
    db: &CacheDb,
    pack: &PackResult,
    no_code: bool,
    files_budget: usize,
) -> Result<String, String> {
    if pack.files.is_empty() || files_budget < 20 {
        return Ok(String::new());
    }

    // Build compact outline blocks first so signatures for top files fit before spending
    // remaining budget on numbered code excerpts. When `!no_code` and budget allows,
    // reserve at least ~35% of `files_budget` for direct-hit code excerpts so low-score
    // tail outlines don't crowd out real code.
    let outline_cap = if !no_code && files_budget >= 350 {
        (files_budget * 65) / 100
    } else {
        files_budget
    };

    let mut outlines: Vec<String> = Vec::with_capacity(pack.files.len());
    for rf in &pack.files {
        outlines.push(format_pack_file_outline(rf));
    }

    let mut selected_outlines: Vec<(usize, String)> = Vec::new();
    let mut used_outline_tokens = 8usize; // `\n[FILES & SYMBOLS]\n`
    for (idx, outline) in outlines.into_iter().enumerate() {
        let cost = estimate_tokens(&outline);
        if !selected_outlines.is_empty() && used_outline_tokens + cost > outline_cap {
            break;
        }
        used_outline_tokens += cost;
        selected_outlines.push((idx, outline));
    }

    let mut excerpt_blocks: Vec<String> = vec![String::new(); selected_outlines.len()];
    if !no_code {
        let mut rem_code_budget = files_budget.saturating_sub(used_outline_tokens);
        for (pos, (file_idx, _)) in selected_outlines.iter().enumerate() {
            if rem_code_budget < 28 {
                break;
            }
            let rf = &pack.files[*file_idx];
            if !rf.is_direct_hit {
                continue;
            }
            let Some(content) = db.get_file_content(rf.file.id)? else {
                continue;
            };
            let excerpts = collect_symbol_excerpts(rf, &content, 45, 3);
            let mut block = String::new();
            for ex in excerpts {
                let mut ex_str = format!("  -- {} (L{}-L{}):\n", ex.symbol, ex.start_line, ex.end_line);
                for line in ex.lines {
                    ex_str.push_str(&line);
                    ex_str.push('\n');
                }
                let cost = estimate_tokens(&ex_str);
                if cost <= rem_code_budget {
                    block.push_str(&ex_str);
                    rem_code_budget -= cost;
                } else {
                    // Try trimming lines if we still have >= 25 tokens for at least partial body.
                    if rem_code_budget >= 28 {
                        let partial = trim_excerpt_to_budget(&ex.symbol, &content, ex.start_line, ex.end_line, rem_code_budget);
                        if !partial.is_empty() {
                            let p_cost = estimate_tokens(&partial);
                            block.push_str(&partial);
                            rem_code_budget = rem_code_budget.saturating_sub(p_cost);
                        }
                    }
                    break;
                }
            }
            excerpt_blocks[pos] = block;
        }
    }

    let mut s = String::from("\n[FILES & SYMBOLS]\n");
    for ((_, outline), excerpts) in selected_outlines.into_iter().zip(excerpt_blocks) {
        s.push_str(&outline);
        if !excerpts.is_empty() {
            s.push_str(&excerpts);
        }
    }

    Ok(s)
}

fn format_pack_file_outline(rf: &RankedFile) -> String {
    let mut why_items = rf.why.clone();
    if !rf.is_direct_hit && !why_items.iter().any(|w| w.contains("neighbor")) {
        why_items.insert(0, "1-hop neighbor".to_string());
    }
    let why_str = if why_items.is_empty() {
        String::new()
    } else {
        format!(" [{}]", why_items.into_iter().take(4).collect::<Vec<_>>().join("; "))
    };

    let mut s = format!(
        "## {} ({}, {}L, rank={:.2}, score={:.1}){}\n",
        rf.file.path,
        rf.file.language.as_str(),
        rf.file.line_count,
        rf.file.rank,
        rf.score,
        why_str
    );

    if let Some(ref doc) = rf.file.module_doc {
        let _ = writeln!(s, "  doc: {}", truncate_one_line(doc, 100));
    }

    let sym_limit = if rf.score >= 2.0 { 6 } else { 4 };
    for rs in rf.matched_symbols.iter().take(sym_limit) {
        let sym = &rs.symbol;
        let vis = if sym.is_public { "pub" } else { "priv" };
        let hit_tag = if rs.is_direct_hit { "*" } else { "" };
        let _ = writeln!(
            s,
            "  {}L{}-L{} [{}|{}] {}: {}",
            hit_tag,
            sym.start_line,
            sym.end_line,
            sym.kind.as_str(),
            vis,
            sym.qualified_name,
            sym.signature
        );
    }
    if rf.matched_symbols.len() > sym_limit {
        let _ = writeln!(
            s,
            "  ... (+{} more matched symbols)",
            rf.matched_symbols.len() - sym_limit
        );
    }

    s
}

fn collect_symbol_excerpts(
    rf: &RankedFile,
    content: &str,
    max_lines_per_sym: usize,
    max_syms: usize,
) -> Vec<PackExcerptJson> {
    let file_lines: Vec<&str> = content.lines().collect();
    if file_lines.is_empty() {
        return Vec::new();
    }

    let mut direct_syms: Vec<&SymbolRecord> = rf
        .matched_symbols
        .iter()
        .filter(|rs| rs.is_direct_hit)
        .map(|rs| &rs.symbol)
        .collect();
    // Prefer non-test symbols over inline `tests::` functions when picking excerpts.
    direct_syms.sort_by_key(|s| {
        let is_inline_test = s.qualified_name.contains("tests::")
            || s.name.starts_with("test_");
        if is_inline_test { 1u8 } else { 0u8 }
    });

    let has_non_impl = direct_syms.iter().any(|s| s.kind != SymbolKind::Impl);
    let mut printed_ranges: Vec<(u32, u32)> = Vec::new();
    let mut excerpts = Vec::new();

    for sym in direct_syms {
        if excerpts.len() >= max_syms {
            break;
        }
        if has_non_impl && sym.kind == SymbolKind::Impl {
            continue;
        }
        if printed_ranges
            .iter()
            .any(|&(ps, pe)| sym.start_line >= ps && sym.end_line <= pe)
        {
            continue;
        }

        let start = sym.start_line.max(1);
        let end = sym.end_line.max(start).min(file_lines.len() as u32);
        let s_idx = (start - 1) as usize;
        let e_idx = (end as usize).min(file_lines.len());
        if s_idx >= e_idx {
            continue;
        }

        let cap_end_idx = e_idx.min(s_idx + max_lines_per_sym);
        let mut lines = Vec::with_capacity(cap_end_idx - s_idx + 1);
        for (idx, line_text) in file_lines[s_idx..cap_end_idx].iter().enumerate() {
            lines.push(format!("  L{}: {}", s_idx + idx + 1, line_text));
        }
        if cap_end_idx < e_idx {
            lines.push(format!("  ... (+{} more lines)", e_idx - cap_end_idx));
        }

        printed_ranges.push((start, cap_end_idx as u32));
        excerpts.push(PackExcerptJson {
            symbol: sym.qualified_name.clone(),
            start_line: start,
            end_line: cap_end_idx as u32,
            lines,
        });
    }

    // If a direct-hit file had no direct-hit symbols (e.g., filename or config content match),
    // show a compact top excerpt.
    if excerpts.is_empty() && rf.is_direct_hit {
        let cap = file_lines.len().min(20);
        let mut lines = Vec::with_capacity(cap + 1);
        for (idx, line_text) in file_lines[..cap].iter().enumerate() {
            lines.push(format!("  L{}: {}", idx + 1, line_text));
        }
        if cap < file_lines.len() {
            lines.push(format!("  ... (+{} more lines)", file_lines.len() - cap));
        }
        excerpts.push(PackExcerptJson {
            symbol: rf.file.path.clone(),
            start_line: 1,
            end_line: cap as u32,
            lines,
        });
    }

    excerpts
}

fn trim_excerpt_to_budget(
    symbol: &str,
    content: &str,
    start_line: u32,
    end_line: u32,
    budget: usize,
) -> String {
    let file_lines: Vec<&str> = content.lines().collect();
    if file_lines.is_empty() || budget < 20 {
        return String::new();
    }
    let s_idx = (start_line.max(1) as usize - 1).min(file_lines.len());
    let e_idx = (end_line.max(start_line) as usize).min(file_lines.len());
    if s_idx >= e_idx {
        return String::new();
    }

    let mut out = format!("  -- {} (L{}-L{}):\n", symbol, start_line, end_line);
    let mut added = 0usize;
    for (offset, text) in file_lines[s_idx..e_idx].iter().enumerate() {
        let line = format!("  L{}: {}\n", s_idx + offset + 1, text);
        if estimate_tokens(&out) + estimate_tokens(&line) + 6 > budget {
            break;
        }
        out.push_str(&line);
        added += 1;
    }
    if added == 0 {
        return String::new();
    }
    if s_idx + added < e_idx {
        let _ = writeln!(out, "  ... (+{} more lines)", e_idx - (s_idx + added));
    }
    out
}

fn collect_notes_for_file(
    db: &CacheDb,
    file: &FileRecord,
    symbols: &[SymbolRecord],
) -> Result<Vec<NoteRecord>, String> {
    let all = db.list_notes(None)?;
    let norm_file = normalize_rel_path(&file.path).to_ascii_lowercase();
    let sym_names: HashSet<String> = symbols
        .iter()
        .flat_map(|s| {
            [
                s.name.to_ascii_lowercase(),
                s.qualified_name.to_ascii_lowercase(),
                format!("{}:{}", norm_file, s.name.to_ascii_lowercase()),
                format!("{}:{}", norm_file, s.qualified_name.to_ascii_lowercase()),
            ]
        })
        .collect();

    Ok(all
        .into_iter()
        .filter(|n| {
            let t = n.target.trim();
            if let Some(ft) = t.strip_prefix("file:") {
                normalize_rel_path(ft.trim()).to_ascii_lowercase() == norm_file
            } else if let Some(st) = t.strip_prefix("symbol:") {
                sym_names.contains(&st.trim().to_ascii_lowercase())
            } else {
                let tl = normalize_rel_path(t).to_ascii_lowercase();
                tl == norm_file || sym_names.contains(&t.to_ascii_lowercase())
            }
        })
        .collect())
}

fn collect_notes_for_symbol(db: &CacheDb, sym: &SymbolRecord) -> Result<Vec<NoteRecord>, String> {
    let all = db.list_notes(None)?;
    let norm_file = normalize_rel_path(&sym.file_path).to_ascii_lowercase();
    let n_l = sym.name.to_ascii_lowercase();
    let q_l = sym.qualified_name.to_ascii_lowercase();
    let fn_l = format!("{}:{}", norm_file, n_l);
    let fq_l = format!("{}:{}", norm_file, q_l);

    Ok(all
        .into_iter()
        .filter(|n| {
            let t = n.target.trim();
            if let Some(ft) = t.strip_prefix("file:") {
                normalize_rel_path(ft.trim()).to_ascii_lowercase() == norm_file
            } else if let Some(st) = t.strip_prefix("symbol:") {
                let stl = st.trim().to_ascii_lowercase();
                stl == n_l || stl == q_l || stl == fn_l || stl == fq_l
            } else {
                let tl = t.to_ascii_lowercase();
                normalize_rel_path(t).to_ascii_lowercase() == norm_file
                    || tl == n_l
                    || tl == q_l
                    || tl == fn_l
                    || tl == fq_l
            }
        })
        .collect())
}

fn collect_symbol_callers(db: &CacheDb, sym: &SymbolRecord) -> Result<Vec<RefRecord>, String> {
    let mut raw = db.list_refs_for_target(&sym.name, 60)?;
    if sym.qualified_name != sym.name {
        raw.extend(db.list_refs_for_target(&sym.qualified_name, 30)?);
    }

    let mut seen = HashSet::new();
    let mut callers = Vec::new();
    for r in raw {
        // Exclude self-definition / occurrences inside this symbol's own body span.
        if r.from_file_id == sym.file_id && r.line >= sym.start_line && r.line <= sym.end_line {
            continue;
        }
        let key = (r.from_file_id, r.from_symbol.clone(), r.line);
        if seen.insert(key) {
            callers.push(r);
        }
    }
    Ok(callers)
}

fn collect_symbol_outgoing_refs(
    db: &CacheDb,
    sym: &SymbolRecord,
) -> Result<Vec<RefRecord>, String> {
    let file_refs = db.list_refs_from_file(sym.file_id)?;
    let mut seen = HashSet::new();
    let mut outgoing = Vec::new();
    for r in file_refs {
        let in_span = r.line >= sym.start_line && r.line <= sym.end_line;
        if !in_span {
            continue;
        }
        if let Some(ref owner) = r.from_symbol {
            if !owner.eq_ignore_ascii_case(&sym.qualified_name)
                && !owner.eq_ignore_ascii_case(&sym.name)
            {
                continue;
            }
        }
        if r.target_name.eq_ignore_ascii_case(&sym.name) {
            continue;
        }
        if seen.insert(r.target_name.to_ascii_lowercase()) {
            outgoing.push(r);
        }
    }
    Ok(outgoing)
}

fn format_focus_commits(commits: &[GitCommit]) -> String {
    let mut s = String::from("\n[RECENT GIT]\n");
    for c in commits {
        let _ = writeln!(s, "  {} {} {}: {}", c.hash, c.date, c.author, c.subject);
    }
    s
}

fn append_numbered_lines(
    out: &mut String,
    content: &str,
    start_line: u32,
    end_line: u32,
    max_tokens: usize,
) {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return;
    }
    let s_idx = (start_line.max(1) as usize - 1).min(lines.len());
    let e_idx = (end_line.max(start_line) as usize).min(lines.len());
    if s_idx >= e_idx {
        return;
    }

    let mut body_buf = String::new();
    let mut written = 0usize;
    for (offset, text) in lines[s_idx..e_idx].iter().enumerate() {
        let line = format!("  L{}: {}\n", s_idx + offset + 1, text);
        if written > 0 && estimate_tokens(&body_buf) + estimate_tokens(&line) + 6 > max_tokens {
            let remaining = e_idx - (s_idx + written);
            let _ = writeln!(body_buf, "  ... (+{} more lines omitted for budget)", remaining);
            break;
        }
        body_buf.push_str(&line);
        written += 1;
    }
    out.push_str(&body_buf);
}

fn slice_lines(content: &str, start_line: u32, end_line: u32) -> Vec<String> {
    let lines: Vec<&str> = content.lines().collect();
    if lines.is_empty() {
        return Vec::new();
    }
    let s_idx = (start_line.max(1) as usize - 1).min(lines.len());
    let e_idx = (end_line.max(start_line) as usize).min(lines.len());
    if s_idx >= e_idx {
        return Vec::new();
    }
    lines[s_idx..e_idx]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("L{}: {}", s_idx + i + 1, l))
        .collect()
}

fn format_trace_node(hop: &graph::TraceHop) -> String {
    match &hop.symbol_name {
        Some(sym) => format!("{}:{}", hop.file_path, sym),
        None => hop.file_path.clone(),
    }
}

fn truncate_one_line(s: &str, max_chars: usize) -> String {
    let collapsed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= max_chars {
        return collapsed;
    }
    if max_chars <= 3 {
        return collapsed.chars().take(max_chars).collect();
    }
    let mut out: String = collapsed.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

fn dedup_str_preserve<'a>(items: Vec<&'a str>, cap: usize) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for item in items {
        if out.len() >= cap {
            break;
        }
        if seen.insert(item) {
            out.push(item);
        }
    }
    out
}

fn enforce_budget(out: &mut String, budget: usize) {
    if budget == 0 || estimate_tokens(out) <= budget {
        return;
    }

    let mut lines: Vec<&str> = out.lines().collect();
    if lines.is_empty() {
        return;
    }

    if lines.len() == 1 {
        let max_chars = budget.saturating_mul(3).max(24);
        *out = truncate_one_line(lines[0], max_chars);
        return;
    }

    let marker = "... [truncated to budget]";
    while lines.len() > 1 {
        lines.pop();
        let candidate = format!("{}\n{}", lines.join("\n"), marker);
        if estimate_tokens(&candidate) <= budget {
            *out = candidate;
            return;
        }
    }

    let first = lines[0].to_string();
    if estimate_tokens(&first) <= budget {
        *out = first;
    } else {
        *out = truncate_one_line(&first, budget.saturating_mul(3).max(24));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempRepo {
        root: PathBuf,
    }

    impl TempRepo {
        fn new(tag: &str) -> Self {
            let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "ctxmap_commands_test_{}_{}_{}",
                tag,
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("src")).expect("create src");
            fs::create_dir_all(root.join("tests")).expect("create tests");

            fs::write(
                root.join("Cargo.toml"),
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"demo_cli\"\npath = \"src/main.rs\"\n",
            )
            .expect("write Cargo.toml");

            fs::write(
                root.join("src/model.rs"),
                "//! Core domain types.\n\npub struct Config {\n    pub port: u16,\n}\n\npub fn validate_config(cfg: &Config) -> bool {\n    cfg.port > 0\n}\n",
            )
            .expect("write model.rs");

            fs::write(
                root.join("src/server.rs"),
                "//! HTTP server loop.\nuse crate::model::{Config, validate_config};\n\npub fn start_server(cfg: &Config) -> bool {\n    validate_config(cfg)\n}\n\npub fn helper() {}\n",
            )
            .expect("write server.rs");

            fs::write(
                root.join("src/worker.rs"),
                "//! Background worker.\npub fn helper() {}\n",
            )
            .expect("write worker.rs");

            fs::write(
                root.join("src/main.rs"),
                "mod model;\nmod server;\nmod worker;\n\nfn main() {\n    let cfg = model::Config { port: 8080 };\n    server::start_server(&cfg);\n}\n",
            )
            .expect("write main.rs");

            fs::write(
                root.join("tests/server_test.rs"),
                "use demo::server::start_server;\nuse demo::model::Config;\n\n#[test]\nfn test_boot() {\n    let cfg = Config { port: 3000 };\n    assert!(start_server(&cfg));\n}\n",
            )
            .expect("write server_test.rs");

            Self { root }
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = CacheDb::remove_repo_cache(&self.root);
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn test_map_pack_focus_impact_trace_and_json() {
        let repo = TempRepo::new("e2e");

        // status before indexing
        let st_before = run_status(&repo.root, false).expect("status before");
        assert!(st_before.contains("cached: no"));

        // map text + tight budget
        let map_txt = run_map(&repo.root, 1800, 3, None, None, false, false).expect("map");
        assert!(map_txt.contains("[CTXMAP]"));
        assert!(map_txt.contains("[ENTRY POINTS]"));
        assert!(map_txt.contains("[CORE HUBS]"));
        assert!(map_txt.contains("[MODULES]"));
        assert!(estimate_tokens(&map_txt) <= 1800);

        let map_tight = run_map(&repo.root, 140, 2, Some("src"), Some("rust"), false, false)
            .expect("map tight");
        assert!(estimate_tokens(&map_tight) <= 140);

        let map_json = run_map(&repo.root, 1800, 3, None, None, false, true).expect("map json");
        let parsed_map: serde_json::Value = serde_json::from_str(&map_json).expect("valid map json");
        assert!(parsed_map["total_files"].as_u64().unwrap() >= 5);

        // pack with code and without code
        let pack_txt = run_pack(
            &repo.root,
            "start_server validate_config",
            3000,
            10,
            None,
            None,
            false,
            false,
        )
        .expect("pack");
        assert!(pack_txt.contains("[PACK]"));
        assert!(pack_txt.contains("src/server.rs"));
        assert!(pack_txt.contains("L4:"));
        assert!(estimate_tokens(&pack_txt) <= 3000);

        let pack_nocode = run_pack(
            &repo.root,
            "start_server",
            800,
            5,
            Some("src"),
            Some("rust"),
            true,
            false,
        )
        .expect("pack nocode");
        assert!(!pack_nocode.contains("L4: pub fn start_server"));
        assert!(estimate_tokens(&pack_nocode) <= 800);

        let pack_json = run_pack(
            &repo.root,
            "validate_config",
            2000,
            5,
            None,
            None,
            false,
            true,
        )
        .expect("pack json");
        let parsed_pack: serde_json::Value =
            serde_json::from_str(&pack_json).expect("valid pack json");
        assert!(parsed_pack["matched_files"].as_u64().unwrap() >= 1);

        // focus file, symbol, and ambiguous
        let focus_file = run_focus(&repo.root, "src/server.rs", true, 2200, false).expect("focus file");
        assert!(focus_file.contains("[FOCUS:FILE] src/server.rs"));
        assert!(focus_file.contains("[SYMBOLS]"));
        assert!(focus_file.contains("[BODY]"));

        let focus_sym =
            run_focus(&repo.root, "model.rs:validate_config", false, 2200, false).expect("focus sym");
        assert!(focus_sym.contains("[FOCUS:SYMBOL] src/model.rs:"));
        assert!(focus_sym.contains("[CALLERS]"));
        assert!(focus_sym.contains("L7: pub fn validate_config"));

        let focus_ambig = run_focus(&repo.root, "helper", false, 2200, false).expect("focus ambig");
        assert!(focus_ambig.contains("[AMBIGUOUS]"));
        assert!(focus_ambig.contains("src/server.rs:helper"));
        assert!(focus_ambig.contains("src/worker.rs:helper"));

        // impact & trace
        let impact_txt = run_impact(&repo.root, "src/model.rs", 3, false).expect("impact");
        assert!(impact_txt.contains("[IMPACT]"));
        assert!(impact_txt.contains("[HOP 1 - DIRECT]"));
        assert!(impact_txt.contains("src/server.rs"));

        let trace_txt =
            run_trace(&repo.root, "src/main.rs", "src/model.rs", false, false).expect("trace");
        assert!(trace_txt.contains("[TRACE]"));
        assert!(trace_txt.contains("found=yes"));
        assert!(trace_txt.contains("--> src/model.rs"));

        // git graceful on non-git folder
        let git_txt = run_git(&repo.root, 5, None, false).expect("git nongit");
        assert!(git_txt.contains("Not a git repository"));

        // notes lifecycle + stale check
        let add1 = run_note_add(&repo.root, "repo", "pin", "Keep ports > 0").expect("add note 1");
        assert!(add1.contains("Added note #"));
        let add2 = run_note_add(&repo.root, "nonexistent.rs", "warn", "Missing file")
            .expect("add note 2");
        assert!(add2.contains("[stale]"));

        let listed = run_note_list(&repo.root, None, false).expect("note list");
        assert!(listed.contains("Keep ports > 0"));
        assert!(listed.contains("[stale]"));

        let searched = run_note_search(&repo.root, "ports", false).expect("note search");
        assert!(searched.contains("Keep ports > 0"));

        let rm_msg = run_note_rm(&repo.root, 1).expect("note rm");
        assert!(rm_msg.contains("Removed note #1"));

        // status after indexing + cache rebuild + cache clean
        let st_after = run_status(&repo.root, false).expect("status after");
        assert!(st_after.contains("files"));

        let rebuild_msg = run_cache_rebuild(&repo.root).expect("cache rebuild");
        assert!(rebuild_msg.contains("Rebuilt cache"));

        let clean_msg = run_cache_clean(Some(&repo.root), false).expect("cache clean");
        assert!(clean_msg.contains("Removed cache"));
    }
}
