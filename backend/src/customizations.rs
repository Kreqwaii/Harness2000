use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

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

/// Combined rules and skills loaded fresh from disk for a single turn.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadedCustomizations {
    pub always_on_rules: Vec<RuleEntry>,
    pub model_decision_rules: Vec<RuleEntry>,
    pub skills: Vec<SkillEntry>,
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
        }
    }

    if let Some(global_config) = config_dir {
        record_rules_dir_stamps(
            &global_config.join("rules"),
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
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let path = entry.path();
        if meta.is_dir() {
            record_rules_dir_stamps(&path, now, stamps, has_recent_write);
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

    // Load project customizations first so project skills override global skills with the same name.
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
        }
    }

    if let Some(global_config) = config_dir {
        load_rules_dir(&global_config.join("rules"), &mut seen_rule_paths, &mut out);
        load_skills_dir(
            &global_config.join("skills"),
            &mut seen_skill_paths,
            &mut seen_skill_names,
            &mut out.skills,
        );
    }

    out.skills
        .sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.path.cmp(&b.path)));

    tracing::debug!(
        always_on_rules = out.always_on_rules.len(),
        model_decision_rules = out.model_decision_rules.len(),
        skills = out.skills.len(),
        "Loaded rules and skills from disk"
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
    if !rules_dir.is_dir() {
        return;
    }

    let mut md_files = Vec::new();
    collect_markdown_files(rules_dir, &mut md_files);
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

fn collect_markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_markdown_files(&path, out);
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
    let text = strip_bom(raw);
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    if lines.first().map(|l| l.trim()) != Some("---") {
        return (HashMap::new(), text.to_string());
    }

    let Some(close_idx) = lines.iter().enumerate().skip(1).find_map(|(idx, line)| {
        (line.trim() == "---").then_some(idx)
    }) else {
        return (HashMap::new(), text.to_string());
    };

    let mut meta = HashMap::new();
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
        let val = raw_val.trim();
        if key.is_empty() {
            i += 1;
            continue;
        }

        if let Some(block_style) = parse_block_indicator(val) {
            let (block_text, next_idx) = consume_block_scalar(fm_lines, i + 1, block_style);
            meta.insert(key, block_text);
            i = next_idx;
            continue;
        }

        meta.insert(key, unquote_yaml_scalar(val));
        i += 1;
    }

    let body = if close_idx + 1 < lines.len() {
        lines[close_idx + 1..].join("\n")
    } else {
        String::new()
    };

    (meta, body)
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
}
