use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::tools::job_object::strip_verbatim_prefix;

const FRESH_WRITE_GUARD_MS: u128 = 50;

type CustomizationsCacheKey = (Option<PathBuf>, Option<PathBuf>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    len: u64,
    modified_ns: u128,
}

#[derive(Debug, Clone)]
struct CachedCustomizations {
    stamps: Vec<FileStamp>,
    loaded: LoadedCustomizations,
}

fn customizations_cache() -> &'static Mutex<HashMap<CustomizationsCacheKey, CachedCustomizations>> {
    static CACHE: OnceLock<Mutex<HashMap<CustomizationsCacheKey, CachedCustomizations>>> =
        OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Trigger mode declared in a rule markdown file's YAML frontmatter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleTrigger {
    AlwaysOn,
    ModelDecision,
}

/// Parsed rule entry discovered from global `config/rules` or project rule locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleEntry {
    pub name: String,
    pub description: String,
    pub trigger: RuleTrigger,
    pub path: PathBuf,
    pub body: String,
}

/// Parsed skill metadata entry discovered from global `config/skills` or project skill locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

/// Parsed reusable subagent template discovered from global `config/subagents` or project `.agents/subagents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentTemplateEntry {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
    pub role: Option<String>,
    pub model: Option<String>,
    pub provider_id: Option<String>,
    pub reasoning: Option<String>,
    pub read_only: Option<bool>,
    pub can_spawn: Option<bool>,
    pub can_create_chat: Option<bool>,
    pub include_rules: Option<bool>,
    pub delete: Option<bool>,
    pub wait: Option<bool>,
    pub no_tools: Option<bool>,
    pub allowed_tools: Option<Vec<String>>,
    pub denied_tools: Option<Vec<String>>,
    pub mcp_servers: Option<Vec<String>>,
}

/// Combined rules, skills, and subagent templates loaded fresh from disk for a single turn.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadedCustomizations {
    pub always_on_rules: Vec<RuleEntry>,
    pub model_decision_rules: Vec<RuleEntry>,
    pub skills: Vec<SkillEntry>,
    pub subagent_templates: Vec<SubagentTemplateEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuleProfileMode {
    #[default]
    Merge,
    Replace,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleProfileConfig {
    #[serde(default)]
    pub mode: RuleProfileMode,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleProfileInfo {
    pub name: String,
    pub mode: RuleProfileMode,
    pub exclude: Vec<String>,
    pub rule_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuleCatalogItem {
    pub name: String,
    pub path: String,
    pub trigger: String,
    pub description: String,
    pub source: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesCatalogResponse {
    pub profiles: Vec<RuleProfileInfo>,
    pub rules: Vec<RuleCatalogItem>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RuleSelection<'a> {
    pub profile: Option<&'a str>,
    pub add: &'a [String],
    pub exclude: &'a [String],
}

/// Validates and trims a rule profile name, rejecting empty, `"default"`, and path-traversal strings.
pub fn sanitize_profile_name(name: &str) -> Option<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("default") {
        return None;
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains(':')
        || trimmed.contains('\0')
    {
        return None;
    }
    Some(trimmed)
}

/// Loads rules, skills, and subagent templates applying an optional rule profile and per-chat overrides.
pub fn load_customizations_with_selection(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    selection: &RuleSelection<'_>,
) -> LoadedCustomizations {
    let profile_name = selection.profile.and_then(sanitize_profile_name);
    if profile_name.is_none() && selection.add.is_empty() && selection.exclude.is_empty() {
        return load_customizations(config_dir, project_path);
    }

    let profile_dir = profile_name
        .and_then(|name| config_dir.map(|cfg| cfg.join("rules").join("profiles").join(name)))
        .filter(|dir| dir.is_dir());

    let profile_cfg = profile_dir
        .as_deref()
        .map(read_profile_config)
        .unwrap_or_default();

    let mut loaded = load_customizations(config_dir, project_path);

    if let Some(pdir) = profile_dir.as_deref() {
        if profile_cfg.mode == RuleProfileMode::Replace {
            loaded.always_on_rules.clear();
            loaded.model_decision_rules.clear();
            let mut seen_paths = HashSet::new();
            load_rules_dir_inner(pdir, false, &mut seen_paths, &mut loaded);
        } else {
            let mut profile_loaded = LoadedCustomizations::default();
            let mut seen_paths = HashSet::new();
            load_rules_dir_inner(pdir, false, &mut seen_paths, &mut profile_loaded);
            merge_profile_rules(&mut loaded, profile_loaded);
        }

        if !profile_cfg.exclude.is_empty() {
            apply_rule_excludes(&mut loaded, &profile_cfg.exclude);
        }
    }

    if !selection.exclude.is_empty() {
        apply_rule_excludes(&mut loaded, selection.exclude);
    }

    if !selection.add.is_empty() {
        let mut seen_paths: HashSet<String> = loaded
            .always_on_rules
            .iter()
            .chain(loaded.model_decision_rules.iter())
            .map(|r| canonical_path_key(&r.path))
            .collect();

        for raw_entry in selection.add {
            let trimmed = raw_entry.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(resolved) = resolve_override_rule_path(trimmed, config_dir, project_path)
            else {
                tracing::warn!(rule = trimmed, "Per-chat rule override file not found");
                continue;
            };
            load_override_rule_file(&resolved, trimmed, &mut seen_paths, &mut loaded);
        }
    }

    loaded
}

/// Lists available rule profiles and the effective rule catalog for a given profile (without per-chat overrides).
pub fn list_rules_catalog(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    profile_name: Option<&str>,
) -> RulesCatalogResponse {
    let mut profiles = Vec::new();

    if let Some(cfg) = config_dir {
        let profiles_root = cfg.join("rules").join("profiles");
        if let Ok(entries) = std::fs::read_dir(&profiles_root) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(raw_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Some(valid_name) = sanitize_profile_name(raw_name) else {
                    continue;
                };
                let cfg_json = read_profile_config(&path);
                let mut md_files = Vec::new();
                collect_markdown_files_inner(&path, false, &mut md_files);
                profiles.push(RuleProfileInfo {
                    name: valid_name.to_string(),
                    mode: cfg_json.mode,
                    exclude: cfg_json.exclude,
                    rule_count: md_files.len(),
                });
            }
        }
    }

    profiles.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.name.cmp(&b.name))
    });

    let sanitized = profile_name.and_then(sanitize_profile_name);
    let profile_dir = sanitized
        .and_then(|name| config_dir.map(|cfg| cfg.join("rules").join("profiles").join(name)))
        .filter(|dir| dir.is_dir());
    let profile_cfg = profile_dir
        .as_deref()
        .map(read_profile_config)
        .unwrap_or_default();

    let mut tagged: Vec<(RuleEntry, &'static str)> = Vec::new();

    if let (Some(pdir), RuleProfileMode::Replace) = (profile_dir.as_deref(), profile_cfg.mode) {
        let mut prof = LoadedCustomizations::default();
        let mut seen = HashSet::new();
        load_rules_dir_inner(pdir, false, &mut seen, &mut prof);
        for rule in prof
            .always_on_rules
            .into_iter()
            .chain(prof.model_decision_rules)
        {
            tagged.push((rule, "profile"));
        }
    } else {
        let mut seen = HashSet::new();
        if let Some(project_root) = project_path {
            let mut proj = LoadedCustomizations::default();
            load_standalone_rule(
                &project_root.join("AGENTS.md"),
                "AGENTS.md",
                &mut seen,
                &mut proj,
            );
            load_standalone_rule(
                &project_root.join("GEMINI.md"),
                "GEMINI.md",
                &mut seen,
                &mut proj,
            );
            for subdir in [".agents", ".agent"] {
                load_rules_dir_inner(
                    &project_root.join(subdir).join("rules"),
                    false,
                    &mut seen,
                    &mut proj,
                );
            }
            for rule in proj
                .always_on_rules
                .into_iter()
                .chain(proj.model_decision_rules)
            {
                tagged.push((rule, "project"));
            }
        }

        if let Some(cfg) = config_dir {
            let mut base = LoadedCustomizations::default();
            load_rules_dir_inner(&cfg.join("rules"), true, &mut seen, &mut base);
            for rule in base
                .always_on_rules
                .into_iter()
                .chain(base.model_decision_rules)
            {
                tagged.push((rule, "base"));
            }
        }

        if let Some(pdir) = profile_dir.as_deref() {
            let mut prof = LoadedCustomizations::default();
            let mut prof_seen = HashSet::new();
            load_rules_dir_inner(pdir, false, &mut prof_seen, &mut prof);
            let prof_rules: Vec<RuleEntry> = prof
                .always_on_rules
                .into_iter()
                .chain(prof.model_decision_rules)
                .collect();
            for new_rule in prof_rules {
                tagged.retain(|(existing, _)| !rules_conflict_by_name(existing, &new_rule));
                tagged.push((new_rule, "profile"));
            }
        }
    }

    if profile_dir.is_some() && !profile_cfg.exclude.is_empty() {
        tagged.retain(|(rule, _)| {
            !profile_cfg
                .exclude
                .iter()
                .any(|pat| rule_matches_pattern(rule, pat))
        });
    }

    let rules = tagged
        .into_iter()
        .map(|(rule, source)| RuleCatalogItem {
            name: rule.name,
            path: display_clean_path(&rule.path),
            trigger: match rule.trigger {
                RuleTrigger::AlwaysOn => "always_on".to_string(),
                RuleTrigger::ModelDecision => "model_decision".to_string(),
            },
            description: rule.description,
            source: source.to_string(),
        })
        .collect();

    RulesCatalogResponse { profiles, rules }
}

/// Loads all subagent templates from project `.agents/subagents` and global `config/subagents` (cached by mtime/size).
pub fn load_subagent_templates(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
) -> Vec<SubagentTemplateEntry> {
    load_customizations(config_dir, project_path).subagent_templates
}

/// Finds a subagent template by name (case-insensitive, optional leading `@` stripped).
pub fn find_subagent_template(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
    name: &str,
) -> Option<SubagentTemplateEntry> {
    let target = name.trim().trim_start_matches('@');
    if target.is_empty() {
        return None;
    }
    load_subagent_templates(config_dir, project_path)
        .into_iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(target))
}

/// Loads all rules and skills from global `config_dir` and optional `project_path` with zero size limits,
/// serving from an in-memory `mtime`/size cache when no files have changed on disk.
pub fn load_customizations(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
) -> LoadedCustomizations {
    let key: CustomizationsCacheKey = (
        config_dir.map(Path::to_path_buf),
        project_path.map(Path::to_path_buf),
    );
    let (stamps, has_recent_write) = compute_customizations_stamps(config_dir, project_path);

    if !has_recent_write {
        let guard = customizations_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&key) {
            if entry.stamps == stamps {
                return entry.loaded.clone();
            }
        }
    }

    let loaded = load_customizations_uncached(config_dir, project_path);
    let mut guard = customizations_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.insert(
        key,
        CachedCustomizations {
            stamps,
            loaded: loaded.clone(),
        },
    );
    loaded
}

fn compute_customizations_stamps(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
) -> (Vec<FileStamp>, bool) {
    let now = SystemTime::now();
    let mut stamps = Vec::new();
    let mut has_recent_write = false;

    if let Some(project_root) = project_path {
        record_standalone_stamp(
            &project_root.join("AGENTS.md"),
            now,
            &mut stamps,
            &mut has_recent_write,
        );
        record_standalone_stamp(
            &project_root.join("GEMINI.md"),
            now,
            &mut stamps,
            &mut has_recent_write,
        );
        for subdir in [".agents", ".agent"] {
            let base = project_root.join(subdir);
            record_rules_dir_stamps(&base.join("rules"), now, &mut stamps, &mut has_recent_write);
            record_skills_dir_stamps(
                &base.join("skills"),
                now,
                &mut stamps,
                &mut has_recent_write,
            );
            record_rules_dir_stamps(
                &base.join("subagents"),
                now,
                &mut stamps,
                &mut has_recent_write,
            );
        }
    }

    if let Some(global_config) = config_dir {
        record_rules_dir_stamps_inner(
            &global_config.join("rules"),
            true,
            now,
            &mut stamps,
            &mut has_recent_write,
        );
        record_skills_dir_stamps(
            &global_config.join("skills"),
            now,
            &mut stamps,
            &mut has_recent_write,
        );
        record_rules_dir_stamps(
            &global_config.join("subagents"),
            now,
            &mut stamps,
            &mut has_recent_write,
        );
    }

    stamps.sort_by(|a, b| a.path.cmp(&b.path));
    (stamps, has_recent_write)
}

fn push_meta_stamp(
    path: PathBuf,
    meta: &std::fs::Metadata,
    now: SystemTime,
    stamps: &mut Vec<FileStamp>,
    has_recent_write: &mut bool,
) {
    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
    if now
        .duration_since(modified)
        .unwrap_or(Duration::ZERO)
        .as_millis()
        <= FRESH_WRITE_GUARD_MS
    {
        *has_recent_write = true;
    }
    let modified_ns = modified
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos();
    stamps.push(FileStamp {
        path,
        len: meta.len(),
        modified_ns,
    });
}

fn record_standalone_stamp(
    path: &Path,
    now: SystemTime,
    stamps: &mut Vec<FileStamp>,
    has_recent_write: &mut bool,
) {
    if let Ok(meta) = std::fs::metadata(path) {
        if meta.is_file() {
            push_meta_stamp(path.to_path_buf(), &meta, now, stamps, has_recent_write);
        }
    }
}

fn record_rules_dir_stamps(
    dir: &Path,
    now: SystemTime,
    stamps: &mut Vec<FileStamp>,
    has_recent_write: &mut bool,
) {
    record_rules_dir_stamps_inner(dir, false, now, stamps, has_recent_write);
}

fn record_rules_dir_stamps_inner(
    dir: &Path,
    skip_profiles_subdir: bool,
    now: SystemTime,
    stamps: &mut Vec<FileStamp>,
    has_recent_write: &mut bool,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let path = entry.path();
        if meta.is_dir() {
            if skip_profiles_subdir && is_profiles_dir(&path) {
                continue;
            }
            record_rules_dir_stamps_inner(&path, false, now, stamps, has_recent_write);
        } else if meta.is_file() && is_markdown_file(&path) {
            push_meta_stamp(path, &meta, now, stamps, has_recent_write);
        }
    }
}

fn record_skills_dir_stamps(
    dir: &Path,
    now: SystemTime,
    stamps: &mut Vec<FileStamp>,
    has_recent_write: &mut bool,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let path = entry.path();
        let skill_md = path.join("SKILL.md");
        if let Ok(skill_meta) = std::fs::metadata(&skill_md) {
            if skill_meta.is_file() {
                push_meta_stamp(skill_md, &skill_meta, now, stamps, has_recent_write);
                continue;
            }
        }
        record_skills_dir_stamps(&path, now, stamps, has_recent_write);
    }
}

fn load_customizations_uncached(
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
) -> LoadedCustomizations {
    let mut out = LoadedCustomizations::default();
    let mut seen_rule_paths = HashSet::new();
    let mut seen_skill_paths = HashSet::new();
    let mut seen_skill_names = HashSet::new();
    let mut seen_template_paths = HashSet::new();
    let mut seen_template_names = HashSet::new();

    // Load project customizations first so project skills and subagent templates override global ones with the same name.
    if let Some(project_root) = project_path {
        load_standalone_rule(
            &project_root.join("AGENTS.md"),
            "AGENTS.md",
            &mut seen_rule_paths,
            &mut out,
        );
        load_standalone_rule(
            &project_root.join("GEMINI.md"),
            "GEMINI.md",
            &mut seen_rule_paths,
            &mut out,
        );

        for subdir in [".agents", ".agent"] {
            let base = project_root.join(subdir);
            load_rules_dir(&base.join("rules"), &mut seen_rule_paths, &mut out);
            load_skills_dir(
                &base.join("skills"),
                &mut seen_skill_paths,
                &mut seen_skill_names,
                &mut out.skills,
            );
            load_subagent_templates_dir(
                &base.join("subagents"),
                &mut seen_template_paths,
                &mut seen_template_names,
                &mut out.subagent_templates,
            );
        }
    }

    if let Some(global_config) = config_dir {
        load_rules_dir_inner(
            &global_config.join("rules"),
            true,
            &mut seen_rule_paths,
            &mut out,
        );
        load_skills_dir(
            &global_config.join("skills"),
            &mut seen_skill_paths,
            &mut seen_skill_names,
            &mut out.skills,
        );
        load_subagent_templates_dir(
            &global_config.join("subagents"),
            &mut seen_template_paths,
            &mut seen_template_names,
            &mut out.subagent_templates,
        );
    }

    out.skills
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.path.cmp(&b.path)));
    out.subagent_templates
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.path.cmp(&b.path)));

    tracing::debug!(
        always_on_rules = out.always_on_rules.len(),
        model_decision_rules = out.model_decision_rules.len(),
        skills = out.skills.len(),
        subagent_templates = out.subagent_templates.len(),
        "Loaded rules, skills, and subagent templates from disk"
    );

    out
}

/// Appends active rule contents, model-decision rule index, and skill catalog to the system prompt.
pub fn append_prompt_sections(prompt: &mut String, loaded: &LoadedCustomizations) {
    if !loaded.always_on_rules.is_empty() {
        prompt.push_str(
            "\n\n<always_on_rules>\n\
             The following rules are always active and must be followed:",
        );
        for rule in &loaded.always_on_rules {
            let path_display = display_clean_path(&rule.path);
            prompt.push_str(&format!(
                "\n\n<rule name=\"{}\" path=\"{}\">\n{}\n</rule>",
                escape_attr(&rule.name),
                escape_attr(&path_display),
                rule.body
            ));
        }
        prompt.push_str("\n</always_on_rules>");
    }

    if !loaded.model_decision_rules.is_empty() {
        prompt.push_str(
            "\n\n<available_rules>\n\
             The following conditional rules are available. When the request or task falls under a rule's description, read the full rule file with `Read_File` using its exact `path` before proceeding:",
        );
        for rule in &loaded.model_decision_rules {
            let desc = collapse_whitespace(&rule.description);
            let path_display = display_clean_path(&rule.path);
            prompt.push_str(&format!(
                "\n- name: {} | description: {} | path: {}",
                rule.name, desc, path_display
            ));
        }
        prompt.push_str("\n</available_rules>");
    }

    if !loaded.skills.is_empty() {
        prompt.push_str(
            "\n\n<available_skills>\n\
             The following specialized skills are available. When a task matches a skill's description, read its `SKILL.md` with `Read_File` using the exact `path` before executing the task, and resolve relative links (`./scripts/...`, `./references/...`) relative to that skill's directory:",
        );
        for skill in &loaded.skills {
            let desc = collapse_whitespace(&skill.description);
            let path_display = display_clean_path(&skill.path);
            prompt.push_str(&format!(
                "\n- name: {} | description: {} | path: {}",
                skill.name, desc, path_display
            ));
        }
        prompt.push_str("\n</available_skills>");
    }
}

/// Appends a compact summary of available subagent templates for agents that can spawn subagents.
pub fn append_subagent_templates_lines(prompt: &mut String, templates: &[SubagentTemplateEntry]) {
    if templates.is_empty() {
        return;
    }

    prompt.push_str(
        "Subagent templates (pass `template=\"<name>\"` to `Spawn_Subagent`; explicit arguments override template defaults for that single spawn only):",
    );
    for tpl in templates {
        let mut defaults = Vec::new();
        if let Some(ref model) = tpl.model {
            defaults.push(format!("model={model}"));
        }
        if let Some(ref provider) = tpl.provider_id {
            defaults.push(format!("provider_id={provider}"));
        }
        if let Some(ref reasoning) = tpl.reasoning {
            defaults.push(format!("reasoning={reasoning}"));
        }
        if let Some(v) = tpl.read_only {
            defaults.push(format!("read_only={v}"));
        }
        if let Some(v) = tpl.can_spawn {
            defaults.push(format!("can_spawn={v}"));
        }
        if let Some(v) = tpl.can_create_chat {
            defaults.push(format!("can_create_chat={v}"));
        }
        if let Some(v) = tpl.include_rules {
            defaults.push(format!("include_rules={v}"));
        }
        if let Some(v) = tpl.delete {
            defaults.push(format!("delete={v}"));
        }
        if let Some(v) = tpl.wait {
            defaults.push(format!("wait={v}"));
        }
        if let Some(ref servers) = tpl.mcp_servers {
            defaults.push(format!("mcp_servers=[{}]", servers.join(",")));
        }
        if let Some(ref allowed) = tpl.allowed_tools {
            defaults.push(format!("allowed_tools=[{}]", allowed.join(",")));
        }
        if let Some(ref denied) = tpl.denied_tools {
            defaults.push(format!("denied_tools=[{}]", denied.join(",")));
        }

        let desc = collapse_whitespace(&tpl.description);
        let path_display = display_clean_path(&tpl.path);
        prompt.push_str(&format!("\n- `{}`", tpl.name));
        if !desc.is_empty() {
            prompt.push_str(&format!(": {desc}"));
        }
        if !defaults.is_empty() {
            prompt.push_str(&format!(" [{}]", defaults.join(", ")));
        }
        prompt.push_str(&format!(" (path: {path_display})"));
    }
    prompt.push('\n');
}

fn load_standalone_rule(
    path: &Path,
    name: &str,
    seen_paths: &mut HashSet<String>,
    out: &mut LoadedCustomizations,
) {
    if !path.is_file() {
        return;
    }
    let key = canonical_path_key(path);
    if !seen_paths.insert(key) {
        return;
    }

    let raw = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "Failed to read standalone rule file");
            return;
        }
    };

    let clean = strip_bom(&raw).trim().to_string();
    if clean.is_empty() {
        return;
    }

    out.always_on_rules.push(RuleEntry {
        name: name.to_string(),
        description: String::new(),
        trigger: RuleTrigger::AlwaysOn,
        path: clean_canonical_path(path),
        body: clean,
    });
}

fn load_rules_dir(
    rules_dir: &Path,
    seen_paths: &mut HashSet<String>,
    out: &mut LoadedCustomizations,
) {
    load_rules_dir_inner(rules_dir, false, seen_paths, out);
}

fn load_rules_dir_inner(
    rules_dir: &Path,
    skip_profiles_subdir: bool,
    seen_paths: &mut HashSet<String>,
    out: &mut LoadedCustomizations,
) {
    if !rules_dir.is_dir() {
        return;
    }

    let mut md_files = Vec::new();
    collect_markdown_files_inner(rules_dir, skip_profiles_subdir, &mut md_files);
    md_files.sort_by(|a, b| {
        a.to_string_lossy()
            .to_lowercase()
            .cmp(&b.to_string_lossy().to_lowercase())
            .then(a.cmp(b))
    });

    for file_path in md_files {
        let key = canonical_path_key(&file_path);
        if !seen_paths.insert(key) {
            continue;
        }

        let raw = match std::fs::read_to_string(&file_path) {
            Ok(content) => content,
            Err(err) => {
                tracing::warn!(path = %file_path.display(), error = %err, "Failed to read rule file");
                continue;
            }
        };

        let (meta, body) = parse_frontmatter(&raw);
        let body_trimmed = body.trim();
        if body_trimmed.is_empty() {
            continue;
        }

        let rule_name = file_path
            .strip_prefix(rules_dir)
            .ok()
            .and_then(|rel| rel.to_str())
            .map(|s| s.replace('\\', "/"))
            .unwrap_or_else(|| {
                file_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("rule.md")
                    .to_string()
            });

        let trigger = match meta.get("trigger").map(|s| s.trim().to_lowercase()).as_deref() {
            None | Some("always_on") => RuleTrigger::AlwaysOn,
            Some("model_decision") => RuleTrigger::ModelDecision,
            Some(other) => {
                tracing::warn!(
                    path = %file_path.display(),
                    trigger = other,
                    "Skipping rule with unsupported trigger"
                );
                continue;
            }
        };

        let description = meta.get("description").cloned().unwrap_or_default();
        if trigger == RuleTrigger::ModelDecision && description.trim().is_empty() {
            tracing::warn!(
                path = %file_path.display(),
                "Skipping model_decision rule without description"
            );
            continue;
        }

        let entry = RuleEntry {
            name: rule_name,
            description,
            trigger,
            path: clean_canonical_path(&file_path),
            body: body_trimmed.to_string(),
        };

        match trigger {
            RuleTrigger::AlwaysOn => out.always_on_rules.push(entry),
            RuleTrigger::ModelDecision => out.model_decision_rules.push(entry),
        }
    }
}

fn load_skills_dir(
    skills_dir: &Path,
    seen_paths: &mut HashSet<String>,
    seen_names: &mut HashSet<String>,
    out_skills: &mut Vec<SkillEntry>,
) {
    if !skills_dir.is_dir() {
        return;
    }

    let mut skill_files = Vec::new();
    collect_skill_files(skills_dir, &mut skill_files);
    skill_files.sort_by(|a, b| {
        a.to_string_lossy()
            .to_lowercase()
            .cmp(&b.to_string_lossy().to_lowercase())
            .then(a.cmp(b))
    });

    for skill_file in skill_files {
        let key = canonical_path_key(&skill_file);
        if !seen_paths.insert(key) {
            continue;
        }

        let raw = match std::fs::read_to_string(&skill_file) {
            Ok(content) => content,
            Err(err) => {
                tracing::warn!(path = %skill_file.display(), error = %err, "Failed to read SKILL.md");
                continue;
            }
        };

        let (meta, _) = parse_frontmatter(&raw);
        let fallback_name = skill_file
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .trim()
            .to_string();

        let name = meta
            .get("name")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_name);

        let description = meta
            .get("description")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        if name.is_empty() || description.is_empty() {
            tracing::warn!(
                path = %skill_file.display(),
                "Skipping SKILL.md missing required name or description frontmatter"
            );
            continue;
        }

        let name_key = name.to_lowercase();
        if !seen_names.insert(name_key) {
            tracing::debug!(
                name = %name,
                path = %skill_file.display(),
                "Skill overridden by higher-priority definition"
            );
            continue;
        }

        out_skills.push(SkillEntry {
            name,
            description,
            path: clean_canonical_path(&skill_file),
        });
    }
}

fn load_subagent_templates_dir(
    templates_dir: &Path,
    seen_paths: &mut HashSet<String>,
    seen_names: &mut HashSet<String>,
    out_templates: &mut Vec<SubagentTemplateEntry>,
) {
    if !templates_dir.is_dir() {
        return;
    }

    let mut files = Vec::new();
    collect_markdown_files(templates_dir, &mut files);
    files.sort_by(|a, b| {
        a.to_string_lossy()
            .to_lowercase()
            .cmp(&b.to_string_lossy().to_lowercase())
            .then(a.cmp(b))
    });

    for file in files {
        let key = canonical_path_key(&file);
        if !seen_paths.insert(key) {
            continue;
        }

        let raw = match std::fs::read_to_string(&file) {
            Ok(content) => content,
            Err(err) => {
                tracing::warn!(
                    path = %file.display(),
                    error = %err,
                    "Failed to read subagent template file"
                );
                continue;
            }
        };

        let (scalars, lists, body) = parse_frontmatter_full(&raw);
        let fallback_name = file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .trim()
            .to_string();

        let name = scalars
            .get("name")
            .map(|s| s.trim().trim_start_matches('@').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_name);

        if name.is_empty() {
            tracing::warn!(
                path = %file.display(),
                "Skipping subagent template with empty name"
            );
            continue;
        }

        let name_key = name.to_lowercase();
        if !seen_names.insert(name_key) {
            tracing::debug!(
                name = %name,
                path = %file.display(),
                "Subagent template overridden by higher-priority definition"
            );
            continue;
        }

        let description = scalars
            .get("description")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        let body_trimmed = body.trim();
        let role = if !body_trimmed.is_empty() {
            Some(body_trimmed.to_string())
        } else {
            scalars
                .get("role")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };

        let model = non_empty_scalar(&scalars, "model");
        let provider_id = non_empty_scalar(&scalars, "provider_id")
            .or_else(|| non_empty_scalar(&scalars, "provider"));
        let reasoning = non_empty_scalar(&scalars, "reasoning").map(|v| v.to_lowercase());

        let read_only = parse_yaml_bool_field(&scalars, "read_only", &file);
        let can_spawn = parse_yaml_bool_field(&scalars, "can_spawn", &file);
        let can_create_chat = parse_yaml_bool_field(&scalars, "can_create_chat", &file);
        let include_rules = parse_yaml_bool_field(&scalars, "include_rules", &file);
        let delete = parse_yaml_bool_field(&scalars, "delete", &file);
        let wait = parse_yaml_bool_field(&scalars, "wait", &file);
        let no_tools = parse_yaml_bool_field(&scalars, "no_tools", &file);

        let allowed_tools = parse_yaml_list_field(&scalars, &lists, "allowed_tools");
        let denied_tools = parse_yaml_list_field(&scalars, &lists, "denied_tools");
        let mcp_servers = parse_yaml_list_field(&scalars, &lists, "mcp_servers");

        out_templates.push(SubagentTemplateEntry {
            name,
            description,
            path: clean_canonical_path(&file),
            role,
            model,
            provider_id,
            reasoning,
            read_only,
            can_spawn,
            can_create_chat,
            include_rules,
            delete,
            wait,
            no_tools,
            allowed_tools,
            denied_tools,
            mcp_servers,
        });
    }
}

fn non_empty_scalar(scalars: &HashMap<String, String>, key: &str) -> Option<String> {
    scalars
        .get(key)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn parse_yaml_bool_field(
    scalars: &HashMap<String, String>,
    key: &str,
    path: &Path,
) -> Option<bool> {
    let raw = scalars.get(key)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" => Some(true),
        "false" | "no" | "0" => Some(false),
        other => {
            tracing::warn!(
                path = %path.display(),
                field = key,
                value = other,
                "Ignoring invalid boolean in subagent template"
            );
            None
        }
    }
}

fn parse_yaml_list_field(
    scalars: &HashMap<String, String>,
    lists: &HashMap<String, Vec<String>>,
    key: &str,
) -> Option<Vec<String>> {
    if let Some(items) = lists.get(key) {
        return Some(clean_list_items(items));
    }
    let raw = scalars.get(key)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = parse_inline_list_items(trimmed);
    Some(clean_list_items(&parsed))
}

fn clean_list_items(items: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.iter().any(|existing: &String| existing.eq_ignore_ascii_case(trimmed)) {
            out.push(trimmed.to_string());
        }
    }
    out
}

fn is_profiles_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("profiles"))
}

fn read_profile_config(profile_dir: &Path) -> RuleProfileConfig {
    let cfg_path = profile_dir.join("profile.json");
    let raw = match std::fs::read_to_string(&cfg_path) {
        Ok(content) => content,
        Err(_) => return RuleProfileConfig::default(),
    };
    if raw.trim().is_empty() {
        return RuleProfileConfig::default();
    }
    match serde_json::from_str::<RuleProfileConfig>(&raw) {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::warn!(
                path = %cfg_path.display(),
                error = %err,
                "Failed to parse profile.json; falling back to defaults"
            );
            RuleProfileConfig::default()
        }
    }
}

fn rule_file_name(rule: &RuleEntry) -> Option<&str> {
    rule.path
        .file_name()
        .and_then(|n| n.to_str())
        .or_else(|| Path::new(&rule.name).file_name().and_then(|n| n.to_str()))
}

fn rule_matches_pattern(rule: &RuleEntry, pattern: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    if rule.name.eq_ignore_ascii_case(pat) {
        return true;
    }
    if let Some(fname) = rule_file_name(rule) {
        if fname.eq_ignore_ascii_case(pat) {
            return true;
        }
    }
    false
}

fn rules_conflict_by_name(existing: &RuleEntry, incoming: &RuleEntry) -> bool {
    if existing.name.eq_ignore_ascii_case(&incoming.name) {
        return true;
    }
    match (rule_file_name(existing), rule_file_name(incoming)) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

fn merge_profile_rules(target: &mut LoadedCustomizations, profile: LoadedCustomizations) {
    let incoming_all: Vec<&RuleEntry> = profile
        .always_on_rules
        .iter()
        .chain(profile.model_decision_rules.iter())
        .collect();

    target
        .always_on_rules
        .retain(|existing| !incoming_all.iter().any(|inc| rules_conflict_by_name(existing, inc)));
    target
        .model_decision_rules
        .retain(|existing| !incoming_all.iter().any(|inc| rules_conflict_by_name(existing, inc)));

    target.always_on_rules.extend(profile.always_on_rules);
    target
        .model_decision_rules
        .extend(profile.model_decision_rules);
}

fn apply_rule_excludes(loaded: &mut LoadedCustomizations, excludes: &[String]) {
    loaded
        .always_on_rules
        .retain(|rule| !excludes.iter().any(|pat| rule_matches_pattern(rule, pat)));
    loaded
        .model_decision_rules
        .retain(|rule| !excludes.iter().any(|pat| rule_matches_pattern(rule, pat)));
}

fn resolve_override_rule_path(
    raw: &str,
    config_dir: Option<&Path>,
    project_path: Option<&Path>,
) -> Option<PathBuf> {
    let candidate = Path::new(raw);
    if candidate.is_absolute() {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }

    if let Some(cfg) = config_dir {
        let p = cfg.join("rules").join(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(proj) = project_path {
        let p = proj.join(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(cfg) = config_dir {
        let p = cfg.join(candidate);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn load_override_rule_file(
    file_path: &Path,
    raw_spec: &str,
    seen_paths: &mut HashSet<String>,
    out: &mut LoadedCustomizations,
) {
    let key = canonical_path_key(file_path);
    if !seen_paths.insert(key) {
        return;
    }

    let raw = match std::fs::read(file_path) {
        Ok(bytes) => String::from_utf8(bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned()),
        Err(err) => {
            tracing::warn!(
                path = %file_path.display(),
                error = %err,
                "Failed to read per-chat override rule file"
            );
            return;
        }
    };

    let (meta, body) = parse_frontmatter(&raw);
    let body_trimmed = body.trim();
    if body_trimmed.is_empty() {
        return;
    }

    let description = meta.get("description").cloned().unwrap_or_default();
    let trigger = match meta.get("trigger").map(|s| s.trim().to_lowercase()).as_deref() {
        Some("model_decision") if !description.trim().is_empty() => RuleTrigger::ModelDecision,
        _ => RuleTrigger::AlwaysOn,
    };

    let rule_name = file_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(raw_spec)
        .to_string();

    let entry = RuleEntry {
        name: rule_name,
        description,
        trigger,
        path: clean_canonical_path(file_path),
        body: body_trimmed.to_string(),
    };

    match trigger {
        RuleTrigger::AlwaysOn => out.always_on_rules.push(entry),
        RuleTrigger::ModelDecision => out.model_decision_rules.push(entry),
    }
}

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    collect_markdown_files_inner(dir, false, out);
}

fn collect_markdown_files_inner(dir: &Path, skip_profiles_subdir: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if skip_profiles_subdir && is_profiles_dir(&path) {
                continue;
            }
            collect_markdown_files_inner(&path, false, out);
        } else if path.is_file() && is_markdown_file(&path) {
            out.push(path);
        }
    }
}

fn collect_skill_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if skill_md.is_file() {
            out.push(skill_md);
            // Do not descend into references/scripts/examples inside a skill directory.
            continue;
        }
        collect_skill_files(&path, out);
    }
}

fn is_markdown_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

/// Parses optional YAML frontmatter (`--- ... ---`), supporting single-line values, quotes, and block scalars (`>`, `>-`, `|`, `|-`).
pub fn parse_frontmatter(raw: &str) -> (HashMap<String, String>, String) {
    let (scalars, _, body) = parse_frontmatter_full(raw);
    (scalars, body)
}

/// Parses optional YAML frontmatter into scalar values, list values (YAML block lists `- item` and inline `[a, b]`), and markdown body.
pub fn parse_frontmatter_full(
    raw: &str,
) -> (
    HashMap<String, String>,
    HashMap<String, Vec<String>>,
    String,
) {
    let text = strip_bom(raw);
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return (HashMap::new(), HashMap::new(), text.to_string());
    }

    let Some(close_idx) = lines.iter().enumerate().skip(1).find_map(|(idx, line)| {
        (line.trim() == "---").then_some(idx)
    }) else {
        return (HashMap::new(), HashMap::new(), text.to_string());
    };

    let mut scalars = HashMap::new();
    let mut lists = HashMap::new();
    let fm_lines = &lines[1..close_idx];
    let mut i = 0;

    while i < fm_lines.len() {
        let line = fm_lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        // Skip nested lines belonging to an unparsed multi-line mapping or list.
        if line.starts_with(' ') || line.starts_with('\t') {
            i += 1;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            i += 1;
            continue;
        };

        let key = raw_key.trim().to_lowercase();
        let val = strip_unquoted_yaml_comment(raw_val.trim());
        if key.is_empty() {
            i += 1;
            continue;
        }

        if let Some(block_style) = parse_block_indicator(val) {
            let (block_text, next_idx) = consume_block_scalar(fm_lines, i + 1, block_style);
            scalars.insert(key, block_text);
            i = next_idx;
            continue;
        }

        if val.is_empty() {
            let (collected, next_idx, found_list) = consume_yaml_list(fm_lines, i + 1);
            if found_list {
                lists.insert(key, collected);
                i = next_idx;
                continue;
            }
            scalars.insert(key, String::new());
            i += 1;
            continue;
        }

        if val.starts_with('[') && val.ends_with(']') {
            let inner = &val[1..val.len() - 1];
            let items = parse_inline_list_items(inner);
            lists.insert(key.clone(), items);
            scalars.insert(key, val.to_string());
            i += 1;
            continue;
        }

        scalars.insert(key, unquote_yaml_scalar(val));
        i += 1;
    }

    let body = if close_idx + 1 < lines.len() {
        lines[close_idx + 1..].join("\n")
    } else {
        String::new()
    };

    (scalars, lists, body)
}

fn strip_unquoted_yaml_comment(val: &str) -> &str {
    if val.starts_with('"') || val.starts_with('\'') || val.starts_with('[') {
        return val;
    }
    let bytes = val.as_bytes();
    for idx in 1..bytes.len() {
        if bytes[idx] == b'#' && (bytes[idx - 1] == b' ' || bytes[idx - 1] == b'\t') {
            return val[..idx].trim_end();
        }
    }
    val
}

fn consume_yaml_list(lines: &[&str], start: usize) -> (Vec<String>, usize, bool) {
    let mut items = Vec::new();
    let mut idx = start;
    let mut found_any = false;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            idx += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            found_any = true;
            let cleaned = strip_unquoted_yaml_comment(rest.trim());
            let item = unquote_yaml_scalar(cleaned);
            if !item.trim().is_empty() {
                items.push(item.trim().to_string());
            }
            idx += 1;
            continue;
        }
        if trimmed == "-" {
            found_any = true;
            idx += 1;
            continue;
        }
        break;
    }

    (items, if found_any { idx } else { start }, found_any)
}

fn parse_inline_list_items(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) => {
                if ch == '\\' && q == '"' {
                    current.push(ch);
                    escaped = true;
                } else if ch == q {
                    current.push(ch);
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '"' | '\'' => {
                    quote = Some(ch);
                    current.push(ch);
                }
                ',' => {
                    let token = unquote_yaml_scalar(current.trim());
                    if !token.trim().is_empty() {
                        out.push(token.trim().to_string());
                    }
                    current.clear();
                }
                _ => current.push(ch),
            },
        }
    }

    let tail = unquote_yaml_scalar(current.trim());
    if !tail.trim().is_empty() {
        out.push(tail.trim().to_string());
    }
    out
}

#[derive(Clone, Copy)]
enum BlockStyle {
    Folded,
    Literal,
}

fn parse_block_indicator(val: &str) -> Option<BlockStyle> {
    match val {
        ">" | ">-" | ">+" => Some(BlockStyle::Folded),
        "|" | "|-" | "|+" => Some(BlockStyle::Literal),
        _ => None,
    }
}

fn consume_block_scalar(lines: &[&str], start: usize, style: BlockStyle) -> (String, usize) {
    let mut collected = Vec::new();
    let mut base_indent: Option<usize> = None;
    let mut idx = start;

    while idx < lines.len() {
        let line = lines[idx];
        if line.trim().is_empty() {
            collected.push("");
            idx += 1;
            continue;
        }

        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        if indent == 0 {
            break;
        }

        let min_indent = *base_indent.get_or_insert(indent);
        let slice_at = indent.min(min_indent);
        collected.push(&line[slice_at..]);
        idx += 1;
    }

    while collected.last().is_some_and(|l| l.is_empty()) {
        collected.pop();
    }

    let text = match style {
        BlockStyle::Literal => collected.join("\n"),
        BlockStyle::Folded => fold_yaml_lines(&collected),
    };

    (text.trim().to_string(), idx)
}

fn fold_yaml_lines(lines: &[&str]) -> String {
    let mut out = String::new();
    let mut prev_was_blank = false;

    for line in lines {
        if line.is_empty() {
            if !out.is_empty() && !prev_was_blank {
                out.push('\n');
            }
            prev_was_blank = true;
            continue;
        }

        if !out.is_empty() && !prev_was_blank {
            out.push(' ');
        }
        out.push_str(line.trim_end());
        prev_was_blank = false;
    }

    out
}

fn unquote_yaml_scalar(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
        let inner = &val[1..val.len() - 1];
        return inner.replace("''", "'");
    }
    val.to_string()
}

fn strip_bom(raw: &str) -> &str {
    raw.strip_prefix('\u{FEFF}').unwrap_or(raw)
}

fn clean_canonical_path(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    PathBuf::from(strip_verbatim_prefix(&resolved))
}

fn display_clean_path(path: &Path) -> String {
    strip_verbatim_prefix(path)
}

fn canonical_path_key(path: &Path) -> String {
    let clean = display_clean_path(&clean_canonical_path(path));
    if cfg!(windows) {
        clean.to_lowercase()
    } else {
        clean
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escape_attr(text: &str) -> String {
    text.replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parse_frontmatter_handles_single_quoted_folded_and_no_frontmatter() {
        let folded = "\u{FEFF}---\r\nname: arena\r\ndescription: >-\r\n  First line\r\n  second line.\r\n\r\n  Second para.\r\nargument-hint: \"[--quick]\"\r\n---\r\n# Body\r\nHello";
        let (meta, body) = parse_frontmatter(folded);
        assert_eq!(meta.get("name").map(String::as_str), Some("arena"));
        assert_eq!(
            meta.get("description").map(String::as_str),
            Some("First line second line.\nSecond para.")
        );
        assert_eq!(body, "# Body\nHello");

        let plain = "# No Frontmatter\nUse spaces.";
        let (empty_meta, plain_body) = parse_frontmatter(plain);
        assert!(empty_meta.is_empty());
        assert_eq!(plain_body, plain);

        let quoted = "---\ntrigger: \"model_decision\"\ndescription: 'It''s quoted: a \"test\"'\n---\nBody";
        let (q_meta, q_body) = parse_frontmatter(quoted);
        assert_eq!(
            q_meta.get("trigger").map(String::as_str),
            Some("model_decision")
        );
        assert_eq!(
            q_meta.get("description").map(String::as_str),
            Some("It's quoted: a \"test\"")
        );
        assert_eq!(q_body, "Body");
    }

    #[test]
    fn load_customizations_supports_always_on_model_decision_skills_and_project_overrides() {
        let root = temp_test_dir("h2k_custom");
        let global_cfg = root.join("config");
        let project_dir = root.join("project");

        std::fs::create_dir_all(global_cfg.join("rules")).unwrap();
        std::fs::create_dir_all(global_cfg.join("skills").join("shared-skill")).unwrap();
        std::fs::create_dir_all(global_cfg.join("skills").join("global-only")).unwrap();
        std::fs::create_dir_all(project_dir.join(".agents").join("rules")).unwrap();
        std::fs::create_dir_all(project_dir.join(".agents").join("skills").join("shared-skill"))
            .unwrap();

        std::fs::write(
            global_cfg.join("rules").join("[1]style.md"),
            "---\ntrigger: always_on\ndescription: Code style\n---\n\nAlways flat code.",
        )
        .unwrap();
        std::fs::write(
            global_cfg.join("rules").join("disabled.mdOFF"),
            "---\ntrigger: always_on\n---\n\nShould be ignored.",
        )
        .unwrap();
        std::fs::write(
            global_cfg.join("rules").join("browser.md"),
            "---\ntrigger: model_decision\ndescription: Browser automation rules\n---\n\nUse headless.",
        )
        .unwrap();
        std::fs::write(
            global_cfg.join("rules").join("unsupported.md"),
            "---\ntrigger: glob\ndescription: Should skip\n---\n\nSkipped.",
        )
        .unwrap();
        std::fs::write(project_dir.join("AGENTS.md"), "Project root guidance.").unwrap();
        std::fs::write(
            project_dir.join(".agents").join("rules").join("local.md"),
            "No frontmatter defaults to always_on.",
        )
        .unwrap();

        std::fs::write(
            global_cfg
                .join("skills")
                .join("shared-skill")
                .join("SKILL.md"),
            "---\nname: shared-skill\ndescription: Global version\n---\nGlobal body",
        )
        .unwrap();
        std::fs::write(
            global_cfg
                .join("skills")
                .join("global-only")
                .join("SKILL.md"),
            "---\nname: global-only\ndescription: >-\n  Global only\n  multiline skill\n---\nBody",
        )
        .unwrap();
        std::fs::write(
            project_dir
                .join(".agents")
                .join("skills")
                .join("shared-skill")
                .join("SKILL.md"),
            "---\nname: shared-skill\ndescription: Project override version\n---\nProject body",
        )
        .unwrap();

        let loaded = load_customizations(Some(&global_cfg), Some(&project_dir));

        let always_names: Vec<&str> = loaded
            .always_on_rules
            .iter()
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(always_names, vec!["AGENTS.md", "local.md", "[1]style.md"]);
        assert!(loaded
            .always_on_rules
            .iter()
            .all(|r| !r.body.contains("Should be ignored") && !r.body.contains("Skipped")));

        assert_eq!(loaded.model_decision_rules.len(), 1);
        assert_eq!(loaded.model_decision_rules[0].name, "browser.md");
        assert_eq!(
            loaded.model_decision_rules[0].description,
            "Browser automation rules"
        );

        assert_eq!(loaded.skills.len(), 2);
        assert_eq!(loaded.skills[0].name, "global-only");
        assert_eq!(loaded.skills[0].description, "Global only multiline skill");
        assert_eq!(loaded.skills[1].name, "shared-skill");
        assert_eq!(loaded.skills[1].description, "Project override version");

        let mut prompt = String::from("Base prompt.");
        append_prompt_sections(&mut prompt, &loaded);
        assert!(prompt.contains("<always_on_rules>"));
        assert!(prompt.contains("Always flat code."));
        assert!(prompt.contains("Project root guidance."));
        assert!(prompt.contains("<available_rules>"));
        assert!(prompt.contains("Browser automation rules"));
        assert!(prompt.contains("<available_skills>"));
        assert!(prompt.contains("Project override version"));
        assert!(!prompt.contains("Global version"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_customizations_deduplicates_identical_paths_without_size_limit() {
        let root = temp_test_dir("h2k_dedup");
        let cfg = root.join("config");
        std::fs::create_dir_all(cfg.join("rules")).unwrap();

        let big_body = "x".repeat(120_000);
        std::fs::write(
            cfg.join("rules").join("large.md"),
            format!("---\ntrigger: always_on\n---\n{big_body}"),
        )
        .unwrap();

        let loaded = load_customizations(Some(&cfg), None);
        assert_eq!(loaded.always_on_rules.len(), 1);
        assert_eq!(loaded.always_on_rules[0].body.len(), 120_000);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_subagent_templates_parses_lists_overrides_and_formats_prompt() {
        let root = temp_test_dir("h2k_tpl");
        let global_cfg = root.join("config");
        let project_dir = root.join("project");

        std::fs::create_dir_all(global_cfg.join("subagents")).unwrap();
        std::fs::create_dir_all(project_dir.join(".agents").join("subagents")).unwrap();

        std::fs::write(
            global_cfg.join("subagents").join("scout.md"),
            "---\n\
             name: scout\n\
             description: Global scout\n\
             model: gemini-4-hydrogen-low\n\
             reasoning: off\n\
             read_only: true\n\
             can_spawn: false\n\
             can_create_chat: false\n\
             include_rules: false\n\
             delete: true\n\
             wait: true\n\
             allowed_tools:\n\
               - Read_File\n\
               - Grep\n\
               - \"mcp__roblox_studio__*\"\n\
             denied_tools:\n\
               - mcp__roblox_studio__execute_luau\n\
             ---\n\
             Global scout role body.\n",
        )
        .unwrap();

        std::fs::write(
            global_cfg.join("subagents").join("disabled.mdOFF"),
            "---\nname: disabled\n---\nIgnored",
        )
        .unwrap();

        std::fs::write(
            project_dir
                .join(".agents")
                .join("subagents")
                .join("scout.md"),
            "---\n\
             name: scout\n\
             description: Project scout override\n\
             model: gemini-4-neon-medium\n\
             allowed_tools: [Read_File, Find_Files, \"mcp__roblox_studio__*\"]\n\
             denied_tools: [mcp__roblox_studio__execute_luau, Powershell]\n\
             mcp_servers: roblox_studio\n\
             ---\n\
             Project scout body.\n",
        )
        .unwrap();

        let templates = load_subagent_templates(Some(&global_cfg), Some(&project_dir));
        assert_eq!(templates.len(), 1);
        let tpl = &templates[0];
        assert_eq!(tpl.name, "scout");
        assert_eq!(tpl.description, "Project scout override");
        assert_eq!(tpl.model.as_deref(), Some("gemini-4-neon-medium"));
        assert_eq!(tpl.role.as_deref(), Some("Project scout body."));
        assert_eq!(
            tpl.allowed_tools,
            Some(vec![
                "Read_File".to_string(),
                "Find_Files".to_string(),
                "mcp__roblox_studio__*".to_string()
            ])
        );
        assert_eq!(
            tpl.denied_tools,
            Some(vec![
                "mcp__roblox_studio__execute_luau".to_string(),
                "Powershell".to_string()
            ])
        );
        assert_eq!(tpl.mcp_servers, Some(vec!["roblox_studio".to_string()]));

        // Case-insensitive + optional leading '@' lookup
        assert!(find_subagent_template(Some(&global_cfg), Some(&project_dir), "@SCOUT").is_some());

        // Global-only lookup returns global version
        let global_tpl = find_subagent_template(Some(&global_cfg), None, "scout").unwrap();
        assert_eq!(global_tpl.description, "Global scout");
        assert_eq!(global_tpl.read_only, Some(true));
        assert_eq!(global_tpl.can_spawn, Some(false));
        assert_eq!(global_tpl.can_create_chat, Some(false));
        assert_eq!(global_tpl.include_rules, Some(false));
        assert_eq!(global_tpl.delete, Some(true));
        assert_eq!(global_tpl.wait, Some(true));

        let mut prompt = String::new();
        append_subagent_templates_lines(&mut prompt, &templates);
        assert!(prompt.contains("`scout`: Project scout override"));
        assert!(prompt.contains("allowed_tools=[Read_File,Find_Files,mcp__roblox_studio__*]"));
        assert!(prompt.contains("denied_tools=[mcp__roblox_studio__execute_luau,Powershell]"));
        assert!(prompt.contains("mcp_servers=[roblox_studio]"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_profile_name_rejects_default_empty_and_traversal() {
        assert_eq!(sanitize_profile_name(""), None);
        assert_eq!(sanitize_profile_name("   "), None);
        assert_eq!(sanitize_profile_name("default"), None);
        assert_eq!(sanitize_profile_name(" DEFAULT "), None);
        assert_eq!(sanitize_profile_name("../evil"), None);
        assert_eq!(sanitize_profile_name("a/b"), None);
        assert_eq!(sanitize_profile_name("a\\b"), None);
        assert_eq!(sanitize_profile_name("C:drive"), None);
        assert_eq!(sanitize_profile_name("bad\0name"), None);
        assert_eq!(sanitize_profile_name("  neon-cpp  "), Some("neon-cpp"));
    }

    #[test]
    fn default_profile_ignores_rules_profiles_directory() {
        let root = temp_test_dir("h2k_prof_default");
        let cfg = root.join("config");
        std::fs::create_dir_all(cfg.join("rules").join("profiles").join("neon")).unwrap();
        std::fs::create_dir_all(cfg.join("rules").join("Profiles").join("other")).unwrap();
        std::fs::create_dir_all(cfg.join("rules").join("nested")).unwrap();

        std::fs::write(cfg.join("rules").join("base.md"), "Base rule body.").unwrap();
        std::fs::write(
            cfg.join("rules").join("nested").join("sub.md"),
            "Nested regular rule.",
        )
        .unwrap();
        std::fs::write(
            cfg.join("rules").join("profiles").join("neon").join("secret.md"),
            "Must NOT be in default.",
        )
        .unwrap();

        let loaded = load_customizations(Some(&cfg), None);
        let names: Vec<&str> = loaded.always_on_rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["base.md", "nested/sub.md"]);
        assert!(loaded
            .always_on_rules
            .iter()
            .all(|r| !r.body.contains("Must NOT be in default")));

        let loaded_via_sel = load_customizations_with_selection(
            Some(&cfg),
            None,
            &RuleSelection {
                profile: Some("default"),
                add: &[],
                exclude: &[],
            },
        );
        assert_eq!(loaded_via_sel, loaded);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_merge_mode_overrides_matching_rule_and_applies_exclude() {
        let root = temp_test_dir("h2k_prof_merge");
        let cfg = root.join("config");
        let proj = root.join("project");
        let prof_dir = cfg.join("rules").join("profiles").join("cpp");
        std::fs::create_dir_all(cfg.join("rules")).unwrap();
        std::fs::create_dir_all(&prof_dir).unwrap();
        std::fs::create_dir_all(proj.join(".agents").join("rules")).unwrap();

        std::fs::write(cfg.join("rules").join("CodeStyle.md"), "Base code style.").unwrap();
        std::fs::write(cfg.join("rules").join("DropMe.md"), "Will be excluded by profile.").unwrap();
        std::fs::write(cfg.join("rules").join("KeepBase.md"), "Kept base rule.").unwrap();
        std::fs::write(
            proj.join(".agents").join("rules").join("ProjectRule.md"),
            "Project rule body.",
        )
        .unwrap();

        std::fs::write(
            prof_dir.join("profile.json"),
            r#"{"mode":"merge","exclude":["dropme.md"]}"#,
        )
        .unwrap();
        std::fs::write(prof_dir.join("codestyle.md"), "Profile overridden style.").unwrap();
        std::fs::write(prof_dir.join("ExtraCpp.md"), "Extra C++ rule.").unwrap();

        let loaded = load_customizations_with_selection(
            Some(&cfg),
            Some(&proj),
            &RuleSelection {
                profile: Some("cpp"),
                add: &[],
                exclude: &[],
            },
        );

        let names: Vec<&str> = loaded.always_on_rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["ProjectRule.md", "KeepBase.md", "codestyle.md", "ExtraCpp.md"]
        );
        let style = loaded
            .always_on_rules
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case("CodeStyle.md"))
            .unwrap();
        assert_eq!(style.body, "Profile overridden style.");
        assert!(loaded
            .always_on_rules
            .iter()
            .all(|r| !r.name.eq_ignore_ascii_case("DropMe.md")));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn profile_replace_mode_loads_only_profile_rules_and_keeps_skills() {
        let root = temp_test_dir("h2k_prof_replace");
        let cfg = root.join("config");
        let proj = root.join("project");
        let prof_dir = cfg.join("rules").join("profiles").join("isolated");
        std::fs::create_dir_all(cfg.join("rules")).unwrap();
        std::fs::create_dir_all(cfg.join("skills").join("my-skill")).unwrap();
        std::fs::create_dir_all(&prof_dir).unwrap();
        std::fs::create_dir_all(proj.join(".agents").join("rules")).unwrap();

        std::fs::write(cfg.join("rules").join("Base.md"), "Base ignored.").unwrap();
        std::fs::write(proj.join("AGENTS.md"), "Project AGENTS ignored.").unwrap();
        std::fs::write(
            proj.join(".agents").join("rules").join("Proj.md"),
            "Project rule ignored.",
        )
        .unwrap();
        std::fs::write(
            cfg.join("skills").join("my-skill").join("SKILL.md"),
            "---\nname: my-skill\ndescription: Kept skill\n---\nSkill body",
        )
        .unwrap();

        std::fs::write(
            prof_dir.join("profile.json"),
            r#"{"mode":"replace","exclude":[]}"#,
        )
        .unwrap();
        std::fs::write(prof_dir.join("OnlyRule.md"), "Only profile rule.").unwrap();

        let loaded = load_customizations_with_selection(
            Some(&cfg),
            Some(&proj),
            &RuleSelection {
                profile: Some("isolated"),
                add: &[],
                exclude: &[],
            },
        );

        assert_eq!(loaded.always_on_rules.len(), 1);
        assert_eq!(loaded.always_on_rules[0].name, "OnlyRule.md");
        assert_eq!(loaded.always_on_rules[0].body, "Only profile rule.");
        assert!(loaded.model_decision_rules.is_empty());
        assert_eq!(loaded.skills.len(), 1);
        assert_eq!(loaded.skills[0].name, "my-skill");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_chat_add_and_exclude_supports_any_text_extension_and_absolute_paths() {
        let root = temp_test_dir("h2k_prof_overrides");
        let cfg = root.join("config");
        let proj = root.join("project");
        let external = root.join("external_prompt.txt");
        std::fs::create_dir_all(cfg.join("rules")).unwrap();
        std::fs::create_dir_all(&proj).unwrap();

        std::fs::write(cfg.join("rules").join("Keep.md"), "Base keep.").unwrap();
        std::fs::write(cfg.join("rules").join("Skip.md"), "Base skip.").unwrap();
        std::fs::write(
            cfg.join("rules").join("Disabled.mdOFF"),
            "---\ntrigger: always_on\n---\nRe-enabled mdOFF body.",
        )
        .unwrap();
        std::fs::write(proj.join("notes.txt"), "Project plain txt rule.").unwrap();
        std::fs::write(&external, "External absolute rule body.").unwrap();

        let add = vec![
            "Disabled.mdOFF".to_string(),
            "notes.txt".to_string(),
            external.to_string_lossy().to_string(),
            external.to_string_lossy().to_string(), // duplicate must be deduplicated
        ];
        let exclude = vec!["skip.md".to_string()];

        let loaded = load_customizations_with_selection(
            Some(&cfg),
            Some(&proj),
            &RuleSelection {
                profile: None,
                add: &add,
                exclude: &exclude,
            },
        );

        let names: Vec<&str> = loaded.always_on_rules.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Keep.md", "Disabled.mdOFF", "notes.txt", "external_prompt.txt"]
        );
        assert_eq!(loaded.always_on_rules[1].body, "Re-enabled mdOFF body.");
        assert_eq!(loaded.always_on_rules[2].body, "Project plain txt rule.");
        assert_eq!(
            loaded.always_on_rules[3].body,
            "External absolute rule body."
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn list_rules_catalog_lists_profiles_and_effective_rule_sources() {
        let root = temp_test_dir("h2k_prof_catalog");
        let cfg = root.join("config");
        let proj = root.join("project");
        let p_merge = cfg.join("rules").join("profiles").join("beta-merge");
        let p_replace = cfg.join("rules").join("profiles").join("alpha-replace");
        std::fs::create_dir_all(cfg.join("rules")).unwrap();
        std::fs::create_dir_all(&p_merge).unwrap();
        std::fs::create_dir_all(&p_replace).unwrap();
        std::fs::create_dir_all(&proj).unwrap();

        std::fs::write(proj.join("AGENTS.md"), "Project agent rules.").unwrap();
        std::fs::write(cfg.join("rules").join("Base.md"), "Base rule.").unwrap();
        std::fs::write(
            cfg.join("rules").join("Search.md"),
            "---\ntrigger: model_decision\ndescription: Web search guide\n---\nSearch body.",
        )
        .unwrap();

        std::fs::write(
            p_merge.join("profile.json"),
            r#"{"mode":"merge","exclude":[]}"#,
        )
        .unwrap();
        std::fs::write(p_merge.join("Base.md"), "Profile overrides Base.").unwrap();
        std::fs::write(p_merge.join("Extra.md"), "Profile extra.").unwrap();

        std::fs::write(
            p_replace.join("profile.json"),
            r#"{"mode":"replace","exclude":[]}"#,
        )
        .unwrap();
        std::fs::write(p_replace.join("Solo.md"), "Solo replace rule.").unwrap();

        let catalog_merge = list_rules_catalog(Some(&cfg), Some(&proj), Some("beta-merge"));
        assert_eq!(catalog_merge.profiles.len(), 2);
        assert_eq!(catalog_merge.profiles[0].name, "alpha-replace");
        assert_eq!(catalog_merge.profiles[0].mode, RuleProfileMode::Replace);
        assert_eq!(catalog_merge.profiles[0].rule_count, 1);
        assert_eq!(catalog_merge.profiles[1].name, "beta-merge");
        assert_eq!(catalog_merge.profiles[1].mode, RuleProfileMode::Merge);
        assert_eq!(catalog_merge.profiles[1].rule_count, 2);

        let pairs: Vec<(&str, &str, &str)> = catalog_merge
            .rules
            .iter()
            .map(|r| (r.name.as_str(), r.source.as_str(), r.trigger.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("AGENTS.md", "project", "always_on"),
                ("Search.md", "base", "model_decision"),
                ("Base.md", "profile", "always_on"),
                ("Extra.md", "profile", "always_on"),
            ]
        );

        let catalog_replace = list_rules_catalog(Some(&cfg), Some(&proj), Some("alpha-replace"));
        assert_eq!(catalog_replace.rules.len(), 1);
        assert_eq!(catalog_replace.rules[0].name, "Solo.md");
        assert_eq!(catalog_replace.rules[0].source, "profile");

        let _ = std::fs::remove_dir_all(&root);
    }
}
