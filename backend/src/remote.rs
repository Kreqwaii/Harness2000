use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex, RwLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::Utc;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tokio::sync::watch;
use uuid::Uuid;

use crate::error::AppError;

type HmacSha256 = Hmac<Sha256>;

pub const DEFAULT_PIN: &str = "0514";
pub const SESSION_COOKIE_NAME: &str = "h2k_session";
pub const SESSION_TTL_SECS: u64 = 2_592_000;
pub const RATE_LIMIT_MAX_ATTEMPTS: usize = 5;
pub const RATE_LIMIT_WINDOW_SECS: u64 = 900;
pub const RATE_LIMIT_LOCK_SECS: u64 = 300;
pub const MIN_PIN_LEN: usize = 4;
pub const MAX_PIN_LEN: usize = 12;

const TUNNEL_JSON_FILENAME: &str = "tunnel.json";

const SETTING_SESSION_HMAC_SECRET: &str = "session_hmac_secret";
const SETTING_TUNNEL_PIN_HASH: &str = "tunnel_pin_hash";
const SETTING_TUNNEL_URL: &str = "tunnel_url";
const SETTING_TUNNEL_SECRET: &str = "tunnel_secret";
const SETTING_TUNNEL_ENABLED: &str = "tunnel_enabled";

const ENV_TUNNEL_PIN: &str = "HARNESS_TUNNEL_PIN";
const ENV_TUNNEL_URL: &str = "HARNESS_TUNNEL_URL";
const ENV_TUNNEL_SECRET: &str = "HARNESS_TUNNEL_SECRET";
const ENV_TUNNEL_ENABLED: &str = "HARNESS_TUNNEL_ENABLED";

/// Request extension attached exclusively by the WebSocket tunnel proxy (`tunnel.rs`).
#[derive(Clone, Debug)]
pub struct TunnelRequest {
    pub client_ip: String,
}

/// Desired tunnel configuration observed by the background `TunnelManager` worker.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TunnelDesiredConfig {
    pub enabled: bool,
    pub url: String,
    pub secret: String,
}

/// Public remote-access settings returned to the local configuration UI.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteSettingsPublic {
    pub enabled: bool,
    pub url: String,
    pub has_secret: bool,
    pub connected: bool,
    pub last_error: Option<String>,
    pub connected_since: Option<String>,
    pub using_default_pin: bool,
}

/// Partial update payload for `PUT /api/remote/settings`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct UpdateRemoteSettingsRequest {
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default)]
    pub pin: Option<String>,
}

/// Failures returned by PIN authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinAuthError {
    InvalidPin { remaining_attempts: usize },
    RateLimited { retry_after_secs: u64 },
}

#[derive(Debug, Default, Deserialize)]
struct TunnelFileConfig {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    default_pin: Option<String>,
}

#[derive(Debug, Default)]
struct IpAttemptState {
    failures: Vec<Instant>,
    locked_until: Option<Instant>,
}

#[derive(Debug, Clone)]
struct RemoteMutableState {
    session_hmac_secret: String,
    tunnel_pin_hash: String,
    desired: TunnelDesiredConfig,
    connected: bool,
    last_error: Option<String>,
    connected_since: Option<String>,
}

/// Manages remote tunnel configuration, PIN hashing/rate-limiting, and HMAC session cookies.
pub struct RemoteManager {
    db: Option<SqlitePool>,
    inner: RwLock<RemoteMutableState>,
    attempts: Mutex<HashMap<String, IpAttemptState>>,
    desired_tx: watch::Sender<TunnelDesiredConfig>,
}

impl RemoteManager {
    /// Initializes remote settings from SQLite `app_settings`, environment overrides, and `<config_dir>/tunnel.json`.
    pub async fn init(db: &SqlitePool, config_dir: &Path) -> Result<Self, AppError> {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT key, value FROM app_settings")
                .fetch_all(db)
                .await?;
        let settings: HashMap<String, String> = rows.into_iter().collect();

        let file_cfg = load_tunnel_json(config_dir);
        let mut to_persist: Vec<(&'static str, String)> = Vec::new();

        let session_hmac_secret = match settings
            .get(SETTING_SESSION_HMAC_SECRET)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(existing) => existing.to_string(),
            None => {
                let generated = generate_hmac_secret_hex();
                to_persist.push((SETTING_SESSION_HMAC_SECRET, generated.clone()));
                generated
            }
        };

        let tunnel_pin_hash = match settings
            .get(SETTING_TUNNEL_PIN_HASH)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            Some(existing) => existing.to_string(),
            None => {
                let initial_pin = non_empty_env(ENV_TUNNEL_PIN)
                    .or_else(|| trim_non_empty(file_cfg.default_pin.as_deref()))
                    .unwrap_or_else(|| DEFAULT_PIN.to_string());
                let hashed = hash_pin(&initial_pin);
                to_persist.push((SETTING_TUNNEL_PIN_HASH, hashed.clone()));
                hashed
            }
        };

        let url = match settings.get(SETTING_TUNNEL_URL) {
            Some(existing) => normalize_url_value(existing),
            None => {
                let initial_url = non_empty_env(ENV_TUNNEL_URL)
                    .or_else(|| trim_non_empty(file_cfg.url.as_deref()))
                    .map(|u| normalize_url_value(&u))
                    .unwrap_or_default();
                to_persist.push((SETTING_TUNNEL_URL, initial_url.clone()));
                initial_url
            }
        };

        let secret = match settings.get(SETTING_TUNNEL_SECRET) {
            Some(existing) => existing.trim().to_string(),
            None => {
                let initial_secret = non_empty_env(ENV_TUNNEL_SECRET)
                    .or_else(|| trim_non_empty(file_cfg.secret.as_deref()))
                    .unwrap_or_default();
                to_persist.push((SETTING_TUNNEL_SECRET, initial_secret.clone()));
                initial_secret
            }
        };

        let enabled = match settings.get(SETTING_TUNNEL_ENABLED) {
            Some(existing) => parse_bool_str(existing).unwrap_or(false),
            None => {
                let initial_enabled = non_empty_env(ENV_TUNNEL_ENABLED)
                    .and_then(|v| parse_bool_str(&v))
                    .or(file_cfg.enabled)
                    .unwrap_or(false);
                to_persist.push((SETTING_TUNNEL_ENABLED, initial_enabled.to_string()));
                initial_enabled
            }
        };

        if !to_persist.is_empty() {
            let _write_guard = crate::db::acquire_write_guard().await;
            for (key, value) in &to_persist {
                upsert_setting(db, key, value).await?;
            }
        }

        let desired = TunnelDesiredConfig {
            enabled,
            url,
            secret,
        };
        let (desired_tx, _) = watch::channel(desired.clone());

        Ok(Self {
            db: Some(db.clone()),
            inner: RwLock::new(RemoteMutableState {
                session_hmac_secret,
                tunnel_pin_hash,
                desired,
                connected: false,
                last_error: None,
                connected_since: None,
            }),
            attempts: Mutex::new(HashMap::new()),
            desired_tx,
        })
    }

    /// Creates an in-memory disabled `RemoteManager` suitable for unit tests and `AppState::new`.
    pub fn disabled() -> Self {
        let desired = TunnelDesiredConfig::default();
        let (desired_tx, _) = watch::channel(desired.clone());
        Self {
            db: None,
            inner: RwLock::new(RemoteMutableState {
                session_hmac_secret: generate_hmac_secret_hex(),
                tunnel_pin_hash: hash_pin(DEFAULT_PIN),
                desired,
                connected: false,
                last_error: None,
                connected_since: None,
            }),
            attempts: Mutex::new(HashMap::new()),
            desired_tx,
        }
    }

    /// Subscribes to live desired tunnel configuration updates.
    pub fn subscribe_desired(&self) -> watch::Receiver<TunnelDesiredConfig> {
        self.desired_tx.subscribe()
    }

    /// Updates runtime tunnel connection status reported by `tunnel.rs`.
    pub fn set_runtime_status(&self, connected: bool, last_error: Option<String>) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if connected && !guard.connected {
            guard.connected_since = Some(Utc::now().to_rfc3339());
        } else if !connected {
            guard.connected_since = None;
        }
        guard.connected = connected;
        guard.last_error = last_error;
    }

    /// Returns remaining rate-limit lockout seconds for `client_ip`, or `0` if not locked.
    pub fn retry_after_secs(&self, client_ip: &str) -> u64 {
        let key = normalize_client_ip(client_ip);
        let now = Instant::now();
        let mut attempts = self
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(entry) = attempts.get_mut(&key) else {
            return 0;
        };
        if let Some(until) = entry.locked_until {
            if until > now {
                return ceil_remaining_secs(until.duration_since(now));
            }
            entry.locked_until = None;
            entry.failures.clear();
        }
        0
    }

    /// Verifies the submitted PIN for `client_ip` with rate-limiting and returns a signed `Set-Cookie` value on success.
    pub fn verify_pin_and_issue_cookie(
        &self,
        client_ip: &str,
        pin: &str,
        is_https: bool,
    ) -> Result<String, PinAuthError> {
        let ip_key = normalize_client_ip(client_ip);
        let now = Instant::now();

        {
            let mut attempts = self
                .attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = attempts.get_mut(&ip_key) {
                if let Some(until) = entry.locked_until {
                    if until > now {
                        return Err(PinAuthError::RateLimited {
                            retry_after_secs: ceil_remaining_secs(until.duration_since(now)),
                        });
                    }
                    entry.locked_until = None;
                    entry.failures.clear();
                }
            }
        }

        let (pin_hash, hmac_secret) = {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                guard.tunnel_pin_hash.clone(),
                guard.session_hmac_secret.clone(),
            )
        };

        if verify_pin_hash(&pin_hash, pin) {
            let mut attempts = self
                .attempts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            attempts.remove(&ip_key);

            let now_unix = current_unix_secs();
            return Ok(build_session_cookie(&hmac_secret, now_unix, is_https));
        }

        let mut attempts = self
            .attempts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = attempts.entry(ip_key).or_default();
        let window = Duration::from_secs(RATE_LIMIT_WINDOW_SECS);
        entry
            .failures
            .retain(|ts| now.saturating_duration_since(*ts) < window);
        entry.failures.push(now);

        if entry.failures.len() >= RATE_LIMIT_MAX_ATTEMPTS {
            entry.locked_until = Some(now + Duration::from_secs(RATE_LIMIT_LOCK_SECS));
            entry.failures.clear();
            return Err(PinAuthError::RateLimited {
                retry_after_secs: RATE_LIMIT_LOCK_SECS,
            });
        }

        let remaining_attempts = RATE_LIMIT_MAX_ATTEMPTS.saturating_sub(entry.failures.len());
        Err(PinAuthError::InvalidPin { remaining_attempts })
    }

    /// Validates a raw HTTP `Cookie` header value against the current HMAC secret and expiration timestamp.
    #[allow(dead_code)]
    pub fn verify_cookie_header(&self, cookie_header: Option<&str>) -> bool {
        let Some(header) = cookie_header else {
            return false;
        };
        let secret = {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.session_hmac_secret.clone()
        };
        verify_cookie_header_at(&secret, header, current_unix_secs())
    }

    /// Validates all `Cookie` headers from an HTTP header map.
    pub fn verify_cookie_headers(&self, headers: &axum::http::HeaderMap) -> bool {
        let secret = {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.session_hmac_secret.clone()
        };
        let now_unix = current_unix_secs();
        headers
            .get_all(axum::http::header::COOKIE)
            .iter()
            .filter_map(|val| val.to_str().ok())
            .any(|header| verify_cookie_header_at(&secret, header, now_unix))
    }

    /// Builds a `Set-Cookie` header value that immediately expires the remote session cookie.
    pub fn logout_cookie(is_https: bool) -> String {
        if is_https {
            format!(
                "{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0; Secure"
            )
        } else {
            format!("{SESSION_COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
        }
    }

    /// Returns public remote tunnel settings and live connection status.
    pub fn get_settings_public(&self) -> RemoteSettingsPublic {
        let guard = self
            .inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let using_default_pin = verify_pin_hash(&guard.tunnel_pin_hash, DEFAULT_PIN);
        RemoteSettingsPublic {
            enabled: guard.desired.enabled,
            url: guard.desired.url.clone(),
            has_secret: !guard.desired.secret.is_empty(),
            connected: guard.connected,
            last_error: guard.last_error.clone(),
            connected_since: guard.connected_since.clone(),
            using_default_pin,
        }
    }

    /// Validates and applies partial settings updates, persists to SQLite, and notifies the tunnel worker.
    pub async fn update_settings(
        &self,
        req: UpdateRemoteSettingsRequest,
    ) -> Result<RemoteSettingsPublic, AppError> {
        let validated_url = match req.url {
            Some(raw) => {
                let normalized = normalize_url_value(&raw);
                if !normalized.is_empty() {
                    validate_tunnel_url(&normalized)?;
                }
                Some(normalized)
            }
            None => None,
        };

        let new_pin_hash = match req.pin {
            Some(raw_pin) => {
                validate_pin(&raw_pin)?;
                Some(hash_pin(&raw_pin))
            }
            None => None,
        };

        let validated_secret = req.secret.map(|s| s.trim().to_string());

        let (new_desired, mut updates) = {
            let guard = self
                .inner
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut desired = guard.desired.clone();
            let mut updates: Vec<(&'static str, String)> = Vec::new();

            if let Some(enabled) = req.enabled {
                desired.enabled = enabled;
                updates.push((SETTING_TUNNEL_ENABLED, enabled.to_string()));
            }
            if let Some(url) = validated_url {
                desired.url = url.clone();
                updates.push((SETTING_TUNNEL_URL, url));
            }
            if let Some(secret) = validated_secret {
                desired.secret = secret.clone();
                updates.push((SETTING_TUNNEL_SECRET, secret));
            }
            (desired, updates)
        };

        if let Some(ref hash) = new_pin_hash {
            updates.push((SETTING_TUNNEL_PIN_HASH, hash.clone()));
        }

        if let Some(db) = &self.db {
            if !updates.is_empty() {
                let _write_guard = crate::db::acquire_write_guard().await;
                for (key, value) in &updates {
                    upsert_setting(db, key, value).await?;
                }
            }
        }

        {
            let mut guard = self
                .inner
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.desired = new_desired.clone();
            if let Some(hash) = new_pin_hash {
                guard.tunnel_pin_hash = hash;
            }
        }

        self.desired_tx.send_if_modified(|cur| {
            if *cur == new_desired {
                false
            } else {
                *cur = new_desired;
                true
            }
        });

        Ok(self.get_settings_public())
    }
}

fn load_tunnel_json(config_dir: &Path) -> TunnelFileConfig {
    let path = config_dir.join(TUNNEL_JSON_FILENAME);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return TunnelFileConfig::default();
    };
    let trimmed = raw.trim_start_matches('\u{feff}');
    match serde_json::from_str::<TunnelFileConfig>(trimmed) {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::warn!(path = %path.display(), error = %err, "Failed to parse tunnel.json");
            TunnelFileConfig::default()
        }
    }
}

async fn upsert_setting(db: &SqlitePool, key: &str, value: &str) -> Result<(), AppError> {
    let now = Utc::now().to_rfc3339();
    sqlx::query(
        r#"
        INSERT INTO app_settings (key, value, updated_at)
        VALUES (?1, ?2, ?3)
        ON CONFLICT(key) DO UPDATE SET
            value = excluded.value,
            updated_at = excluded.updated_at
        "#,
    )
    .bind(key)
    .bind(value)
    .bind(&now)
    .execute(db)
    .await?;
    Ok(())
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn trim_non_empty(value: Option<&str>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn normalize_url_value(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

fn validate_tunnel_url(url_str: &str) -> Result<(), AppError> {
    if !url_str.starts_with("http://") && !url_str.starts_with("https://") {
        return Err(AppError::BadRequest(
            "Tunnel URL must start with http:// or https://".to_string(),
        ));
    }
    let parsed = url::Url::parse(url_str)
        .map_err(|err| AppError::BadRequest(format!("Invalid tunnel URL: {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(AppError::BadRequest(
            "Tunnel URL must be a valid http:// or https:// URL with a host".to_string(),
        ));
    }
    Ok(())
}

fn validate_pin(pin: &str) -> Result<(), AppError> {
    if pin.chars().any(char::is_whitespace) {
        return Err(AppError::BadRequest(
            "PIN must not contain whitespace".to_string(),
        ));
    }
    let char_count = pin.chars().count();
    if !(MIN_PIN_LEN..=MAX_PIN_LEN).contains(&char_count) {
        return Err(AppError::BadRequest(format!(
            "PIN must be between {MIN_PIN_LEN} and {MAX_PIN_LEN} characters"
        )));
    }
    Ok(())
}

fn generate_hmac_secret_hex() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

fn hash_pin(pin: &str) -> String {
    let salt_hex = hex::encode(Uuid::new_v4().as_bytes());
    hash_pin_with_salt(&salt_hex, pin)
}

fn hash_pin_with_salt(salt_hex: &str, pin: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt_hex.as_bytes());
    hasher.update(b":");
    hasher.update(pin.as_bytes());
    let digest_hex = hex::encode(hasher.finalize());
    format!("{salt_hex}:{digest_hex}")
}

fn verify_pin_hash(stored_hash: &str, pin: &str) -> bool {
    let Some((salt_hex, expected_digest_hex)) = stored_hash.split_once(':') else {
        return false;
    };
    if salt_hex.is_empty() || expected_digest_hex.is_empty() {
        return false;
    }
    let candidate = hash_pin_with_salt(salt_hex, pin);
    let Some((_, candidate_digest_hex)) = candidate.split_once(':') else {
        return false;
    };
    constant_time_eq(expected_digest_hex.as_bytes(), candidate_digest_hex.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_client_ip(client_ip: &str) -> String {
    let trimmed = client_ip.trim();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn ceil_remaining_secs(duration: Duration) -> u64 {
    let secs = duration.as_secs() + u64::from(duration.subsec_nanos() > 0);
    secs.max(1)
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn sign_session_payload(secret: &str, payload: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(payload.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

fn build_session_cookie(secret: &str, now_unix: u64, is_https: bool) -> String {
    let exp = now_unix.saturating_add(SESSION_TTL_SECS);
    let nonce = Uuid::new_v4().simple().to_string();
    let payload = format!("{exp}.{nonce}");
    let sig_hex = sign_session_payload(secret, &payload);
    let value = format!("{payload}.{sig_hex}");

    if is_https {
        format!(
            "{SESSION_COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}; Secure"
        )
    } else {
        format!(
            "{SESSION_COOKIE_NAME}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_TTL_SECS}"
        )
    }
}

fn verify_session_token(secret: &str, token: &str, now_unix: u64) -> bool {
    let mut parts = token.split('.');
    let Some(exp_str) = parts.next() else {
        return false;
    };
    let Some(nonce) = parts.next() else {
        return false;
    };
    let Some(sig_hex) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || nonce.is_empty() {
        return false;
    }

    let Ok(exp) = exp_str.parse::<u64>() else {
        return false;
    };
    if exp <= now_unix {
        return false;
    }

    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };

    let payload = format!("{exp_str}.{nonce}");
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(payload.as_bytes());
    mac.verify_slice(&sig_bytes).is_ok()
}

fn verify_cookie_header_at(secret: &str, cookie_header: &str, now_unix: u64) -> bool {
    for part in cookie_header.split(';') {
        let trimmed = part.trim();
        let Some((name, value)) = trimmed.split_once('=') else {
            continue;
        };
        if name.trim() == SESSION_COOKIE_NAME && verify_session_token(secret, value.trim(), now_unix)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn setup_db() -> SqlitePool {
        let pool = SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .expect("migrations");
        pool
    }

    fn extract_cookie_pair(set_cookie: &str) -> &str {
        set_cookie.split(';').next().unwrap_or("")
    }

    #[tokio::test]
    async fn init_loads_tunnel_json_and_preserves_db_overrides_on_reinit() {
        let db = setup_db().await;
        let dir = std::env::temp_dir().join(format!("h2k_remote_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp config dir");
        std::fs::write(
            dir.join("tunnel.json"),
            r#"{
                "enabled": true,
                "url": "https://example.workers.dev/",
                "secret": "top-secret-token",
                "default_pin": "0514"
            }"#,
        )
        .expect("write tunnel.json");

        let mgr = RemoteManager::init(&db, &dir).await.expect("init remote");
        let public = mgr.get_settings_public();
        assert!(public.enabled);
        assert_eq!(public.url, "https://example.workers.dev");
        assert!(public.has_secret);
        assert!(public.using_default_pin);

        // Update settings and ensure DB takes precedence over tunnel.json on next init.
        mgr.update_settings(UpdateRemoteSettingsRequest {
            enabled: Some(false),
            url: Some("https://updated.workers.dev".to_string()),
            secret: None,
            pin: Some("987654".to_string()),
        })
        .await
        .expect("update settings");

        let mgr2 = RemoteManager::init(&db, &dir).await.expect("re-init");
        let public2 = mgr2.get_settings_public();
        assert!(!public2.enabled);
        assert_eq!(public2.url, "https://updated.workers.dev");
        assert!(public2.has_secret);
        assert!(!public2.using_default_pin);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pin_verification_and_rate_limit_lockout() {
        let mgr = RemoteManager::disabled();

        // Valid default PIN works and issues HttpOnly cookie.
        let cookie = mgr
            .verify_pin_and_issue_cookie("1.2.3.4", DEFAULT_PIN, true)
            .expect("valid pin");
        assert!(cookie.contains("HttpOnly"));
        assert!(cookie.contains("SameSite=Lax"));
        assert!(cookie.contains("Max-Age=2592000"));
        assert!(cookie.contains("Secure"));
        assert!(mgr.verify_cookie_header(Some(extract_cookie_pair(&cookie))));

        // 4 wrong attempts yield remaining_attempts 4..=1.
        for expected_rem in (1..=4).rev() {
            let err = mgr
                .verify_pin_and_issue_cookie("5.6.7.8", "9999", false)
                .expect_err("wrong pin should fail");
            assert_eq!(
                err,
                PinAuthError::InvalidPin {
                    remaining_attempts: expected_rem
                }
            );
            assert_eq!(mgr.retry_after_secs("5.6.7.8"), 0);
        }

        // 5th wrong attempt triggers 300s lockout.
        let err5 = mgr
            .verify_pin_and_issue_cookie("5.6.7.8", "9999", false)
            .expect_err("5th wrong pin triggers lock");
        assert_eq!(
            err5,
            PinAuthError::RateLimited {
                retry_after_secs: RATE_LIMIT_LOCK_SECS
            }
        );
        assert!(mgr.retry_after_secs("5.6.7.8") > 0);

        // Even the correct PIN is blocked while locked out.
        let locked_correct = mgr
            .verify_pin_and_issue_cookie("5.6.7.8", DEFAULT_PIN, false)
            .expect_err("correct pin must be blocked during lock");
        assert!(matches!(
            locked_correct,
            PinAuthError::RateLimited {
                retry_after_secs
            } if retry_after_secs > 0 && retry_after_secs <= RATE_LIMIT_LOCK_SECS
        ));

        // Different IP is unaffected.
        let other = mgr.verify_pin_and_issue_cookie("9.9.9.9", DEFAULT_PIN, false);
        assert!(other.is_ok());
        assert!(!other.unwrap().contains("Secure"));
    }

    #[test]
    fn cookie_sign_verify_tamper_and_expiration() {
        let secret = generate_hmac_secret_hex();
        let now = 1_700_000_000u64;
        let set_cookie = build_session_cookie(&secret, now, false);
        let pair = extract_cookie_pair(&set_cookie);

        assert!(verify_cookie_header_at(
            &secret,
            &format!("theme=dark; {pair}; other=1"),
            now + 100
        ));
        assert!(!verify_cookie_header_at(&secret, pair, now + SESSION_TTL_SECS));
        assert!(!verify_cookie_header_at(&secret, pair, now + SESSION_TTL_SECS + 1));

        // Tamper signature.
        let mut tampered = pair.to_string();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'a' { 'b' } else { 'a' });
        assert!(!verify_cookie_header_at(&secret, &tampered, now + 10));

        // Wrong secret.
        assert!(!verify_cookie_header_at("wrong-secret", pair, now + 10));

        // Malformed cookie.
        assert!(!verify_cookie_header_at(&secret, "h2k_session=bad.token", now + 10));

        // Logout cookie expires immediately.
        let logout = RemoteManager::logout_cookie(true);
        assert!(logout.contains("Max-Age=0"));
        assert!(logout.contains("Secure"));
    }

    #[tokio::test]
    async fn update_settings_validates_pin_and_url_and_notifies_watch() {
        let mgr = RemoteManager::disabled();
        let mut rx = mgr.subscribe_desired();

        assert!(mgr
            .update_settings(UpdateRemoteSettingsRequest {
                pin: Some("123".to_string()),
                ..Default::default()
            })
            .await
            .is_err());
        assert!(mgr
            .update_settings(UpdateRemoteSettingsRequest {
                pin: Some("12 34".to_string()),
                ..Default::default()
            })
            .await
            .is_err());
        assert!(mgr
            .update_settings(UpdateRemoteSettingsRequest {
                url: Some("ftp://bad.example.com".to_string()),
                ..Default::default()
            })
            .await
            .is_err());

        let updated = mgr
            .update_settings(UpdateRemoteSettingsRequest {
                enabled: Some(true),
                url: Some("https://bridge.example.workers.dev/".to_string()),
                secret: Some("sec-123".to_string()),
                pin: Some("2468".to_string()),
            })
            .await
            .expect("valid update");

        assert!(updated.enabled);
        assert_eq!(updated.url, "https://bridge.example.workers.dev");
        assert!(updated.has_secret);
        assert!(!updated.using_default_pin);

        rx.changed().await.expect("watch notified");
        let desired = rx.borrow().clone();
        assert!(desired.enabled);
        assert_eq!(desired.url, "https://bridge.example.workers.dev");
        assert_eq!(desired.secret, "sec-123");

        assert!(mgr
            .verify_pin_and_issue_cookie("10.0.0.1", "2468", true)
            .is_ok());
        assert!(mgr
            .verify_pin_and_issue_cookie("10.0.0.1", DEFAULT_PIN, true)
            .is_err());
    }

    #[tokio::test]
    async fn update_settings_pin_only_does_not_notify_desired_watch() {
        let mgr = RemoteManager::disabled();
        let mut rx = mgr.subscribe_desired();

        let pin_only = mgr
            .update_settings(UpdateRemoteSettingsRequest {
                pin: Some("4321".to_string()),
                ..Default::default()
            })
            .await
            .expect("pin-only update");

        assert!(!pin_only.using_default_pin);
        assert!(mgr
            .verify_pin_and_issue_cookie("10.0.0.2", "4321", true)
            .is_ok());
        assert!(mgr
            .verify_pin_and_issue_cookie("10.0.0.2", DEFAULT_PIN, true)
            .is_err());
        assert!(
            !rx.has_changed().expect("watch open"),
            "pin-only update must not wake tunnel desired_rx"
        );

        mgr.update_settings(UpdateRemoteSettingsRequest {
            enabled: Some(true),
            ..Default::default()
        })
        .await
        .expect("enable tunnel");
        assert!(rx.has_changed().expect("watch open"));
        rx.changed().await.expect("enabled change notified");
        assert!(rx.borrow().enabled);

        mgr.update_settings(UpdateRemoteSettingsRequest {
            url: Some("https://tunnel.example.com/".to_string()),
            ..Default::default()
        })
        .await
        .expect("update url");
        assert!(rx.has_changed().expect("watch open"));
        rx.changed().await.expect("url change notified");
        assert_eq!(rx.borrow().url, "https://tunnel.example.com");

        mgr.update_settings(UpdateRemoteSettingsRequest {
            secret: Some("new-secret".to_string()),
            ..Default::default()
        })
        .await
        .expect("update secret");
        assert!(rx.has_changed().expect("watch open"));
        rx.changed().await.expect("secret change notified");
        assert_eq!(rx.borrow().secret, "new-secret");
    }
}
