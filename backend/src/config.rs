use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The database sits next to the backend sources, so the process CWD never picks the file.
const DB_FILE_NAME: &str = "harness2000.db";

fn default_database_url() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(DB_FILE_NAME);
    format!("sqlite://{}?mode=rwc", path.to_string_lossy().replace('\\', "/"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub database_url: String,
    pub host: String,
    pub port: u16,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            database_url: default_database_url(),
            host: "127.0.0.1".to_string(),
            port: 8377,
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self {
            database_url: std::env::var("DATABASE_URL").unwrap_or_else(|_| default_database_url()),
            host: std::env::var("HOST")
                .unwrap_or_else(|_| "127.0.0.1".to_string()),
            port: std::env::var("PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(8377),
        }
    }
}
