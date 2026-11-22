use std::path::{Path, PathBuf};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8377;
const DEFAULT_DB_FILENAME: &str = "harness2000.db";
const DEFAULT_LOG_FILENAME: &str = "AppLogs.txt";
const DEFAULT_SNAPSHOTS_SUFFIX: &str = "_snapshots";
const DEFAULT_ATTACHMENTS_SUFFIX: &str = "_attachments";
const DEFAULT_CONFIG_DIRNAME: &str = "config";
const DEFAULT_STT_DIRNAME: &str = "stt";
const DEFAULT_STT_MODELS_DIRNAME: &str = "models";
const DEFAULT_WHISPER_MODEL_FILENAME: &str = "ggml-large-v3-turbo-q8_0.bin";
const DEFAULT_FRONTEND_DIRNAME: &str = "frontend";
const DEFAULT_FRONTEND_DIST_DIRNAME: &str = "dist";

const ENV_HOST: &str = "HARNESS_HOST";
const ENV_PORT: &str = "HARNESS_PORT";
const ENV_DB_PATH: &str = "HARNESS_DB_PATH";
const ENV_LOG_PATH: &str = "HARNESS_LOG_PATH";
const ENV_SNAPSHOTS_DIR: &str = "HARNESS_SNAPSHOTS_DIR";
const ENV_ATTACHMENTS_DIR: &str = "HARNESS_ATTACHMENTS_DIR";
const ENV_CONFIG_DIR: &str = "HARNESS_CONFIG_DIR";
const ENV_WHISPER_BIN_DIR: &str = "HARNESS_WHISPER_BIN_DIR";
const ENV_STT_DIR: &str = "HARNESS_STT_DIR";
const ENV_WHISPER_MODEL_PATH: &str = "HARNESS_WHISPER_MODEL_PATH";
const ENV_STT_PRELOAD: &str = "HARNESS_STT_PRELOAD";
const ENV_FRONTEND_DIST_DIR: &str = "HARNESS_FRONTEND_DIST_DIR";

/// Runtime configuration loaded from environment variables with workspace defaults.
#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    pub db_path: PathBuf,
    pub log_path: PathBuf,
    pub snapshots_dir: PathBuf,
    pub attachments_dir: PathBuf,
    pub config_dir: PathBuf,
    pub whisper_bin_dir: PathBuf,
    pub whisper_model_path: PathBuf,
    pub stt_preload: bool,
    pub frontend_dist_dir: PathBuf,
}

impl Config {
    /// Loads configuration using the workspace root and `HARNESS_*` environment overrides.
    pub fn load() -> Self {
        let root = resolve_workspace_root();
        Self::from_lookup(root, |key| std::env::var(key).ok())
    }

    fn from_lookup<F>(root: PathBuf, lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let host = non_empty_env(&lookup, ENV_HOST).unwrap_or_else(|| DEFAULT_HOST.to_string());
        let port = non_empty_env(&lookup, ENV_PORT)
            .and_then(|raw| raw.parse::<u16>().ok())
            .unwrap_or(DEFAULT_PORT);
        let db_path = non_empty_env(&lookup, ENV_DB_PATH)
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join(DEFAULT_DB_FILENAME));
        let log_path = non_empty_env(&lookup, ENV_LOG_PATH)
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join(DEFAULT_LOG_FILENAME));
        let snapshots_dir = non_empty_env(&lookup, ENV_SNAPSHOTS_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|| default_derived_dir(&db_path, DEFAULT_SNAPSHOTS_SUFFIX));
        let attachments_dir = non_empty_env(&lookup, ENV_ATTACHMENTS_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|| default_derived_dir(&db_path, DEFAULT_ATTACHMENTS_SUFFIX));
        let config_dir = non_empty_env(&lookup, ENV_CONFIG_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join(DEFAULT_CONFIG_DIRNAME));
        let whisper_bin_dir = non_empty_env(&lookup, ENV_WHISPER_BIN_DIR)
            .or_else(|| non_empty_env(&lookup, ENV_STT_DIR))
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join(DEFAULT_STT_DIRNAME));
        let whisper_model_path = non_empty_env(&lookup, ENV_WHISPER_MODEL_PATH)
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                whisper_bin_dir
                    .join(DEFAULT_STT_MODELS_DIRNAME)
                    .join(DEFAULT_WHISPER_MODEL_FILENAME)
            });
        let stt_preload = non_empty_env(&lookup, ENV_STT_PRELOAD)
            .map(|raw| !matches!(raw.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
            .unwrap_or(true);
        let frontend_dist_dir = non_empty_env(&lookup, ENV_FRONTEND_DIST_DIR)
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                root.join(DEFAULT_FRONTEND_DIRNAME)
                    .join(DEFAULT_FRONTEND_DIST_DIRNAME)
            });

        Self {
            host,
            port,
            db_path,
            log_path,
            snapshots_dir,
            attachments_dir,
            config_dir,
            whisper_bin_dir,
            whisper_model_path,
            stt_preload,
            frontend_dist_dir,
        }
    }

    /// Ensures the global `config/rules`, `config/skills`, `config/subagents` directories
    /// and default `config/settings.json` exist on disk.
    pub fn ensure_config_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(self.config_dir.join("rules"))?;
        std::fs::create_dir_all(self.config_dir.join("skills"))?;
        std::fs::create_dir_all(self.config_dir.join("subagents"))?;
        crate::state::ensure_default_settings_file(&self.config_dir)?;
        Ok(())
    }
}

fn default_derived_dir(db_path: &Path, suffix: &str) -> PathBuf {
    let stem = db_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("harness2000");
    let folder_name = format!("{stem}{suffix}");
    match db_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(folder_name),
        _ => PathBuf::from(folder_name),
    }
}

fn resolve_workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn non_empty_env<F>(lookup: &F, key: &str) -> Option<String>
where
    F: Fn(&str) -> Option<String>,
{
    lookup(key).and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn loads_defaults_when_env_absent() {
        let root = PathBuf::from("/workspace");
        let cfg = Config::from_lookup(root.clone(), |_| None);

        assert_eq!(cfg.host, DEFAULT_HOST);
        assert_eq!(cfg.port, DEFAULT_PORT);
        assert_eq!(cfg.db_path, root.join(DEFAULT_DB_FILENAME));
        assert_eq!(cfg.log_path, root.join(DEFAULT_LOG_FILENAME));
        assert_eq!(cfg.snapshots_dir, root.join("harness2000_snapshots"));
        assert_eq!(cfg.attachments_dir, root.join("harness2000_attachments"));
        assert_eq!(cfg.config_dir, root.join(DEFAULT_CONFIG_DIRNAME));
        assert_eq!(cfg.whisper_bin_dir, root.join("stt"));
        assert_eq!(
            cfg.whisper_model_path,
            root.join("stt")
                .join("models")
                .join("ggml-large-v3-turbo-q8_0.bin")
        );
        assert!(cfg.stt_preload);
        assert_eq!(cfg.frontend_dist_dir, root.join("frontend").join("dist"));
    }

    #[test]
    fn applies_env_overrides_and_ignores_invalid_port() {
        let env = HashMap::from([
            (ENV_HOST, "0.0.0.0"),
            (ENV_PORT, "9090"),
            (ENV_DB_PATH, "/tmp/custom.db"),
            (ENV_LOG_PATH, "/tmp/custom.log"),
            (ENV_SNAPSHOTS_DIR, "/tmp/custom_snaps"),
            (ENV_ATTACHMENTS_DIR, "/tmp/custom_attachments"),
            (ENV_CONFIG_DIR, "/tmp/custom_config"),
            (ENV_WHISPER_BIN_DIR, "/tmp/custom_stt"),
            (ENV_WHISPER_MODEL_PATH, "/tmp/custom_stt/custom.bin"),
            (ENV_STT_PRELOAD, "0"),
            (ENV_FRONTEND_DIST_DIR, "/tmp/custom_dist"),
        ]);
        let cfg = Config::from_lookup(PathBuf::from("/workspace"), |k| {
            env.get(k).map(|v| (*v).to_string())
        });

        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 9090);
        assert_eq!(cfg.db_path, PathBuf::from("/tmp/custom.db"));
        assert_eq!(cfg.log_path, PathBuf::from("/tmp/custom.log"));
        assert_eq!(cfg.snapshots_dir, PathBuf::from("/tmp/custom_snaps"));
        assert_eq!(cfg.attachments_dir, PathBuf::from("/tmp/custom_attachments"));
        assert_eq!(cfg.config_dir, PathBuf::from("/tmp/custom_config"));
        assert_eq!(cfg.whisper_bin_dir, PathBuf::from("/tmp/custom_stt"));
        assert_eq!(
            cfg.whisper_model_path,
            PathBuf::from("/tmp/custom_stt/custom.bin")
        );
        assert!(!cfg.stt_preload);
        assert_eq!(cfg.frontend_dist_dir, PathBuf::from("/tmp/custom_dist"));

        let bad_port_cfg = Config::from_lookup(PathBuf::from("/workspace"), |k| {
            if k == ENV_PORT {
                Some("not-a-port".to_string())
            } else {
                None
            }
        });
        assert_eq!(bad_port_cfg.port, DEFAULT_PORT);
        assert_eq!(
            bad_port_cfg.snapshots_dir,
            PathBuf::from("/workspace").join("harness2000_snapshots")
        );
        assert_eq!(
            bad_port_cfg.attachments_dir,
            PathBuf::from("/workspace").join("harness2000_attachments")
        );
        assert_eq!(
            bad_port_cfg.config_dir,
            PathBuf::from("/workspace").join(DEFAULT_CONFIG_DIRNAME)
        );
        assert_eq!(
            bad_port_cfg.frontend_dist_dir,
            PathBuf::from("/workspace").join("frontend").join("dist")
        );
    }

    #[test]
    fn ensure_config_dirs_creates_rules_and_skills_subdirs() {
        let root = std::env::temp_dir().join(format!("h2k_cfg_dirs_{}", uuid::Uuid::new_v4()));
        let cfg = Config::from_lookup(root.clone(), |_| None);
        cfg.ensure_config_dirs().expect("create config dirs");

        assert!(cfg.config_dir.join("rules").is_dir());
        assert!(cfg.config_dir.join("skills").is_dir());
        assert!(cfg.config_dir.join("subagents").is_dir());
        let settings_path = cfg.config_dir.join(crate::state::SETTINGS_FILENAME);
        assert!(settings_path.is_file());
        let raw = std::fs::read_to_string(&settings_path).expect("read default settings.json");
        assert!(raw.contains("\"max_concurrent_subagents\""));

        let _ = std::fs::remove_dir_all(&root);
    }
}
