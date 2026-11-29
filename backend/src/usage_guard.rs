use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::http::Method;
use chrono::{
    DateTime, Datelike, Duration, Local, LocalResult, NaiveDate, NaiveTime, TimeZone, Timelike,
    Utc, Weekday,
};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use uuid::Uuid;

use crate::db::acquire_write_guard;
use crate::error::AppError;

/// Default hard daily active UI budget on weekdays (Mon-Fri): 1 hour per 23-hour rolling window.
pub const DEFAULT_DAILY_LIMIT_SECS: i64 = 60 * 60;
/// Default hard daily active UI budget on weekends (Sat-Sun): 2 hours per 23-hour rolling window.
pub const DEFAULT_WEEKEND_DAILY_LIMIT_SECS: i64 = 2 * 60 * 60;
/// Default rolling window length: 23 hours from the start of the first active session.
pub const DEFAULT_WINDOW_DURATION_SECS: i64 = 23 * 60 * 60;
/// Local-time night curfew start hour (inclusive): 23:00.
pub const NIGHT_LOCK_START_HOUR: u32 = 23;
/// Local-time night curfew end hour (exclusive): 06:00.
pub const NIGHT_LOCK_END_HOUR: u32 = 6;
/// How long an active tab stays counted without another heartbeat before pausing.
const CLIENT_ACTIVE_TTL_SECS: i64 = 15;
/// Maximum delta credited per tick so OS sleep/hibernation never unfairly burns the budget.
const MAX_TICK_DELTA_SECS: i64 = 15;
/// Persist accumulated usage to SQLite at least every 5 seconds while dirty.
const DB_FLUSH_INTERVAL_SECS: i64 = 5;
/// Unclaimed urgent push notifications remain valid for 12 hours.
const URGENT_ALERT_CLAIM_TTL_SECS: i64 = 12 * 60 * 60;
/// Minimum/maximum urgent reply timer in normal production mode (1 to 30 minutes).
pub const MIN_URGENT_DURATION_SECS: i64 = 60;
pub const MAX_URGENT_DURATION_SECS: i64 = 30 * 60;
/// Anti-spam cooldown between urgent pushes from the same chat (60 seconds).
const URGENT_COOLDOWN_SECS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageGuardMode {
    Normal,
    Locked,
    Urgent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageLockReason {
    DailyLimit,
    NightCurfew,
    DailyAndNight,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrgentSessionDto {
    pub alert_id: String,
    pub chat_id: String,
    pub root_chat_id: Option<String>,
    pub is_side_chat: bool,
    pub chat_title: String,
    pub reason: String,
    pub duration_secs: i64,
    pub claimed_at: String,
    pub expires_at: String,
    pub remaining_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageGuardStatus {
    pub enabled: bool,
    pub mode: UsageGuardMode,
    pub lock_reason: Option<UsageLockReason>,
    pub daily_limit_secs: i64,
    pub window_duration_secs: i64,
    pub used_secs: i64,
    pub remaining_secs: i64,
    pub window_started_at: Option<String>,
    pub window_resets_at: Option<String>,
    pub night_lock_active: bool,
    pub night_start_hour: u32,
    pub night_end_hour: u32,
    pub unlocks_at: Option<String>,
    pub server_now: String,
    pub urgent_session: Option<UrgentSessionDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UrgentAlertRecord {
    pub id: String,
    pub chat_id: String,
    pub root_chat_id: Option<String>,
    pub is_side_chat: bool,
    pub chat_title: String,
    pub reason: String,
    pub duration_secs: i64,
    pub created_at: String,
    pub alert_expires_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimUrgentResponse {
    pub status: UsageGuardStatus,
    pub opened_in_normal_mode: bool,
    pub chat_id: String,
    pub root_chat_id: Option<String>,
    pub is_side_chat: bool,
    pub chat_title: String,
    pub reason: String,
    pub duration_secs: i64,
}

#[derive(Debug, Clone)]
pub struct UsageGuardConfig {
    pub enabled: bool,
    pub env_override_enabled: Option<bool>,
    pub daily_limit_secs: i64,
    pub weekend_daily_limit_secs: i64,
    pub window_duration_secs: i64,
    pub night_start_hour: u32,
    pub night_end_hour: u32,
    pub mock_local_hour: Option<u32>,
    pub mock_is_weekend: Option<bool>,
    pub allow_short_urgent: bool,
    pub disable_cooldown: bool,
}

impl Default for UsageGuardConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            env_override_enabled: None,
            daily_limit_secs: DEFAULT_DAILY_LIMIT_SECS,
            weekend_daily_limit_secs: DEFAULT_WEEKEND_DAILY_LIMIT_SECS,
            window_duration_secs: DEFAULT_WINDOW_DURATION_SECS,
            night_start_hour: NIGHT_LOCK_START_HOUR,
            night_end_hour: NIGHT_LOCK_END_HOUR,
            mock_local_hour: None,
            mock_is_weekend: None,
            allow_short_urgent: false,
            disable_cooldown: false,
        }
    }
}

impl UsageGuardConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();

        if env_flag("HARNESS_DISABLE_USAGE_GUARD") {
            cfg.enabled = false;
            cfg.env_override_enabled = Some(false);
        } else if env_flag("HARNESS_ENABLE_USAGE_GUARD") {
            cfg.enabled = true;
            cfg.env_override_enabled = Some(true);
        }
        if let Ok(raw) = std::env::var("HARNESS_USAGE_LIMIT_SECS") {
            if let Ok(v) = raw.trim().parse::<i64>() {
                if v >= 5 {
                    cfg.daily_limit_secs = v;
                    cfg.weekend_daily_limit_secs = v;
                }
            }
        }
        if let Ok(raw) = std::env::var("HARNESS_USAGE_WEEKEND_LIMIT_SECS") {
            if let Ok(v) = raw.trim().parse::<i64>() {
                if v >= 5 {
                    cfg.weekend_daily_limit_secs = v;
                }
            }
        }
        if let Ok(raw) = std::env::var("HARNESS_USAGE_WINDOW_SECS") {
            if let Ok(v) = raw.trim().parse::<i64>() {
                if v >= 10 {
                    cfg.window_duration_secs = v;
                }
            }
        }
        if let Ok(raw) = std::env::var("HARNESS_USAGE_MOCK_LOCAL_HOUR") {
            if let Ok(v) = raw.trim().parse::<u32>() {
                if v < 24 {
                    cfg.mock_local_hour = Some(v);
                }
            }
        }
        if let Ok(raw) = std::env::var("HARNESS_USAGE_MOCK_WEEKEND") {
            let trimmed = raw.trim();
            if trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("yes")
            {
                cfg.mock_is_weekend = Some(true);
            } else if trimmed == "0"
                || trimmed.eq_ignore_ascii_case("false")
                || trimmed.eq_ignore_ascii_case("no")
            {
                cfg.mock_is_weekend = Some(false);
            }
        }
        if env_flag("HARNESS_USAGE_ALLOW_SHORT_URGENT") {
            cfg.allow_short_urgent = true;
        }
        if env_flag("HARNESS_USAGE_DISABLE_COOLDOWN") {
            cfg.disable_cooldown = true;
        }
        cfg
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            let trimmed = v.trim();
            trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
struct ActiveUrgentInternal {
    alert_id: String,
    chat_id: String,
    root_chat_id: Option<String>,
    is_side_chat: bool,
    chat_title: String,
    reason: String,
    duration_secs: i64,
    claimed_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
}

#[derive(Debug)]
struct UsageStateInner {
    enabled: bool,
    window_started_at: Option<DateTime<Utc>>,
    used_secs: i64,
    active_clients: HashMap<String, DateTime<Utc>>,
    last_active_tick_at: Option<DateTime<Utc>>,
    active_urgent: Option<ActiveUrgentInternal>,
    last_urgent_by_chat: HashMap<String, DateTime<Utc>>,
    dirty: bool,
    last_flushed_at: DateTime<Utc>,
    last_broadcast_enabled: Option<bool>,
    last_broadcast_mode: Option<UsageGuardMode>,
    last_broadcast_reason: Option<UsageLockReason>,
    last_broadcast_urgent_id: Option<String>,
    last_broadcast_limit_secs: Option<i64>,
}

#[derive(Debug, Clone)]
pub enum UsageAccessDecision {
    Allowed,
    Locked(UsageGuardStatus),
    UrgentRestricted {
        allowed_chat_id: String,
        status: UsageGuardStatus,
    },
    CheckAttachmentOwnership {
        attachment_id: String,
        allowed_chat_id: String,
        status: UsageGuardStatus,
    },
}

#[derive(Clone)]
pub struct UsageGuardManager {
    db: SqlitePool,
    config: Arc<UsageGuardConfig>,
    inner: Arc<Mutex<UsageStateInner>>,
}

impl UsageGuardManager {
    pub fn new(db: SqlitePool, config: UsageGuardConfig) -> Self {
        let now = Utc::now();
        let initial_enabled = config.env_override_enabled.unwrap_or(config.enabled);
        Self {
            db,
            config: Arc::new(config),
            inner: Arc::new(Mutex::new(UsageStateInner {
                enabled: initial_enabled,
                window_started_at: None,
                used_secs: 0,
                active_clients: HashMap::new(),
                last_active_tick_at: None,
                active_urgent: None,
                last_urgent_by_chat: HashMap::new(),
                dirty: false,
                last_flushed_at: now,
                last_broadcast_enabled: None,
                last_broadcast_mode: None,
                last_broadcast_reason: None,
                last_broadcast_urgent_id: None,
                last_broadcast_limit_secs: None,
            })),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enabled
    }

    /// Updates runtime enabled state from settings (unless forced via env override).
    /// Returns `Some(status)` whenever the effective enabled state changed so callers can broadcast SSE.
    pub fn set_enabled(&self, enabled: bool) -> Option<UsageGuardStatus> {
        let effective = self.config.env_override_enabled.unwrap_or(enabled);
        let now = Utc::now();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.enabled == effective {
            return None;
        }
        inner.enabled = effective;
        if !effective {
            inner.last_active_tick_at = None;
        }
        self.reconcile_time_locked(&mut inner, now, false);
        let status = self.build_status_locked(&inner, now);
        inner.last_broadcast_enabled = Some(status.enabled);
        inner.last_broadcast_mode = Some(status.mode);
        inner.last_broadcast_reason = status.lock_reason;
        inner.last_broadcast_urgent_id = status.urgent_session.as_ref().map(|u| u.alert_id.clone());
        inner.last_broadcast_limit_secs = Some(status.daily_limit_secs);
        Some(status)
    }

    pub fn config(&self) -> &UsageGuardConfig {
        &self.config
    }

    /// Loads persisted usage window and any unexpired active urgent session from SQLite.
    pub async fn load_from_db(&self) -> Result<(), AppError> {
        let now = Utc::now();

        let state_row = sqlx::query(
            "SELECT window_started_at, used_secs FROM usage_guard_state WHERE id = 1",
        )
        .fetch_optional(&self.db)
        .await?;

        let mut loaded_window_started: Option<DateTime<Utc>> = None;
        let mut loaded_used_secs: i64 = 0;

        if let Some(row) = state_row {
            let started_raw: Option<String> = row.try_get("window_started_at")?;
            let used: i64 = row.try_get("used_secs")?;
            if let Some(raw) = started_raw {
                if let Ok(dt) = DateTime::parse_from_rfc3339(&raw) {
                    let utc = dt.with_timezone(&Utc);
                    if now < utc + Duration::seconds(self.config.window_duration_secs) {
                        let max_limit = self
                            .config
                            .daily_limit_secs
                            .max(self.config.weekend_daily_limit_secs);
                        loaded_window_started = Some(utc);
                        loaded_used_secs = used.clamp(0, max_limit);
                    }
                }
            }
        }

        // Restore any currently active urgent session whose timer hasn't expired yet.
        let urgent_row = sqlx::query(
            "SELECT id, chat_id, root_chat_id, is_side_chat, chat_title, reason, duration_secs, claimed_at, expires_at \
             FROM urgent_alerts \
             WHERE status = 'active' \
             ORDER BY claimed_at DESC \
             LIMIT 1",
        )
        .fetch_optional(&self.db)
        .await?;

        let mut loaded_urgent: Option<ActiveUrgentInternal> = None;
        let mut expired_urgent_ids: Vec<String> = Vec::new();

        if let Some(row) = urgent_row {
            let id: String = row.try_get("id")?;
            let claimed_raw: Option<String> = row.try_get("claimed_at")?;
            let expires_raw: Option<String> = row.try_get("expires_at")?;
            let claimed_dt = claimed_raw
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc));
            let expires_dt = expires_raw
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc));

            if let (Some(claimed_at), Some(expires_at)) = (claimed_dt, expires_dt) {
                if expires_at > now {
                    let is_side_i: i64 = row.try_get("is_side_chat")?;
                    loaded_urgent = Some(ActiveUrgentInternal {
                        alert_id: id,
                        chat_id: row.try_get("chat_id")?,
                        root_chat_id: row.try_get("root_chat_id")?,
                        is_side_chat: is_side_i != 0,
                        chat_title: row.try_get("chat_title")?,
                        reason: row.try_get("reason")?,
                        duration_secs: row.try_get("duration_secs")?,
                        claimed_at,
                        expires_at,
                    });
                } else {
                    expired_urgent_ids.push(id);
                }
            } else {
                expired_urgent_ids.push(id);
            }
        }

        if !expired_urgent_ids.is_empty() {
            let _guard = acquire_write_guard().await;
            for id in expired_urgent_ids {
                let _ = sqlx::query("UPDATE urgent_alerts SET status = 'expired' WHERE id = ?")
                    .bind(&id)
                    .execute(&self.db)
                    .await;
            }
        }

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.window_started_at = loaded_window_started;
        inner.used_secs = loaded_used_secs;
        inner.active_urgent = loaded_urgent;
        inner.dirty = false;
        inner.last_flushed_at = now;
        let status = self.build_status_locked(&inner, now);
        inner.last_broadcast_enabled = Some(status.enabled);
        inner.last_broadcast_mode = Some(status.mode);
        inner.last_broadcast_reason = status.lock_reason;
        inner.last_broadcast_urgent_id = status.urgent_session.as_ref().map(|u| u.alert_id.clone());
        inner.last_broadcast_limit_secs = Some(status.daily_limit_secs);
        Ok(())
    }

    pub fn current_status(&self) -> UsageGuardStatus {
        self.current_status_at(Utc::now())
    }

    pub fn current_status_at(&self, now: DateTime<Utc>) -> UsageGuardStatus {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.reconcile_time_locked(&mut inner, now, false);
        self.build_status_locked(&inner, now)
    }

    /// Records a tab visibility heartbeat from a browser client (PC or mobile).
    /// Multiple simultaneous visible tabs count as 1x real time, never 2x.
    pub async fn record_heartbeat(
        &self,
        client_id: &str,
        visible: bool,
    ) -> Result<(UsageGuardStatus, bool), AppError> {
        let now = Utc::now();
        let (status, transitioned, should_flush, expired_alert_id) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let prev_mode = self.build_status_locked(&inner, now).mode;
            let expired_id = self.reconcile_time_locked(&mut inner, now, true);

            let trimmed = client_id.trim();
            let cid = if trimmed.is_empty() {
                "default".to_string()
            } else {
                trimmed.chars().take(64).collect()
            };

            let mut opened_new_window = false;
            if visible {
                inner.active_clients.insert(cid, now);
                // Check if we can start the rolling window right now.
                let night_locked = self.is_night_curfew_at_enabled(inner.enabled, now);
                let daily_limit = self.effective_daily_limit_at(now);
                let daily_exhausted = inner.used_secs >= daily_limit;
                let has_urgent = inner.active_urgent.is_some();

                if inner.enabled && !night_locked && !daily_exhausted && !has_urgent {
                    if inner.window_started_at.is_none() {
                        inner.window_started_at = Some(now);
                        inner.dirty = true;
                        opened_new_window = true;
                    }
                    if inner.last_active_tick_at.is_none() {
                        inner.last_active_tick_at = Some(now);
                    }
                }
            } else {
                inner.active_clients.remove(&cid);
                if inner.active_clients.is_empty() {
                    inner.last_active_tick_at = None;
                }
            }

            let status = self.build_status_locked(&inner, now);
            let mode_changed = prev_mode != status.mode
                || inner.last_broadcast_enabled != Some(status.enabled)
                || inner.last_broadcast_mode != Some(status.mode)
                || inner.last_broadcast_reason != status.lock_reason
                || inner.last_broadcast_urgent_id
                    != status.urgent_session.as_ref().map(|u| u.alert_id.clone())
                || inner.last_broadcast_limit_secs != Some(status.daily_limit_secs);

            if mode_changed {
                inner.last_broadcast_enabled = Some(status.enabled);
                inner.last_broadcast_mode = Some(status.mode);
                inner.last_broadcast_reason = status.lock_reason;
                inner.last_broadcast_urgent_id =
                    status.urgent_session.as_ref().map(|u| u.alert_id.clone());
                inner.last_broadcast_limit_secs = Some(status.daily_limit_secs);
            }

            // Flush immediately when a new 24h window opens, when the last visible tab hides
            // (pagehide/visibilitychange), on mode transitions, or at least every 5 seconds.
            let should_flush = inner.dirty
                && (opened_new_window
                    || (!visible && inner.active_clients.is_empty())
                    || mode_changed
                    || (now - inner.last_flushed_at).num_seconds() >= DB_FLUSH_INTERVAL_SECS);
            (status, mode_changed, should_flush, expired_id)
        };

        if let Some(alert_id) = expired_alert_id {
            self.mark_alert_expired_in_db(&alert_id).await;
        }
        if should_flush {
            let _ = self.flush_to_db().await;
        }
        Ok((status, transitioned))
    }

    /// Periodic 1-second server tick. Accrues active time, enforces 23:00-06:00 curfew,
    /// resets 24h rolling window, expires urgent windows, and persists dirty state.
    /// Returns `Some(status)` whenever clients should be notified over SSE.
    pub async fn tick(&self) -> Option<UsageGuardStatus> {
        let now = Utc::now();
        let (broadcast_status, should_flush, expired_alert_id) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let expired_id = self.reconcile_time_locked(&mut inner, now, true);
            let status = self.build_status_locked(&inner, now);

            let urgent_id = status.urgent_session.as_ref().map(|u| u.alert_id.clone());
            let changed = inner.last_broadcast_enabled != Some(status.enabled)
                || inner.last_broadcast_mode != Some(status.mode)
                || inner.last_broadcast_reason != status.lock_reason
                || inner.last_broadcast_urgent_id != urgent_id
                || inner.last_broadcast_limit_secs != Some(status.daily_limit_secs);

            if changed {
                inner.last_broadcast_enabled = Some(status.enabled);
                inner.last_broadcast_mode = Some(status.mode);
                inner.last_broadcast_reason = status.lock_reason;
                inner.last_broadcast_urgent_id = urgent_id;
                inner.last_broadcast_limit_secs = Some(status.daily_limit_secs);
            }

            let should_flush = inner.dirty
                && (changed
                    || (now - inner.last_flushed_at).num_seconds() >= DB_FLUSH_INTERVAL_SECS);

            let out = if changed { Some(status) } else { None };
            (out, should_flush, expired_id)
        };

        if let Some(alert_id) = expired_alert_id {
            self.mark_alert_expired_in_db(&alert_id).await;
        }
        if should_flush {
            let _ = self.flush_to_db().await;
        }
        broadcast_status
    }

    /// Persists the current window start and accumulated seconds to SQLite.
    pub async fn flush_to_db(&self) -> Result<(), AppError> {
        let now = Utc::now();
        let (window_started_str, used_secs) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.dirty = false;
            inner.last_flushed_at = now;
            (
                inner.window_started_at.map(|d| d.to_rfc3339()),
                inner.used_secs,
            )
        };

        let _guard = acquire_write_guard().await;
        sqlx::query(
            "INSERT INTO usage_guard_state (id, window_started_at, used_secs, updated_at) \
             VALUES (1, ?, ?, ?) \
             ON CONFLICT(id) DO UPDATE SET \
               window_started_at = excluded.window_started_at, \
               used_secs = excluded.used_secs, \
               updated_at = excluded.updated_at",
        )
        .bind(window_started_str)
        .bind(used_secs)
        .bind(now.to_rfc3339())
        .execute(&self.db)
        .await?;

        Ok(())
    }

    /// Creates a new one-time urgent push alert requested by an agent tool.
    pub async fn create_urgent_alert(
        &self,
        chat_id: &str,
        root_chat_id: Option<&str>,
        is_side_chat: bool,
        chat_title: &str,
        reason: &str,
        requested_duration_secs: i64,
    ) -> Result<UrgentAlertRecord, AppError> {
        let now = Utc::now();
        let clean_reason = reason.trim();
        if clean_reason.is_empty() {
            return Err(AppError::BadRequest(
                "Urgent alert reason cannot be empty".to_string(),
            ));
        }

        let min_secs = if self.config.allow_short_urgent {
            1
        } else {
            MIN_URGENT_DURATION_SECS
        };
        let duration_secs = requested_duration_secs.clamp(min_secs, MAX_URGENT_DURATION_SECS);

        // Enforce per-chat anti-spam cooldown.
        if !self.config.disable_cooldown {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(last) = inner.last_urgent_by_chat.get(chat_id) {
                let elapsed = (now - *last).num_seconds();
                if elapsed < URGENT_COOLDOWN_SECS {
                    let wait = URGENT_COOLDOWN_SECS - elapsed;
                    return Err(AppError::BadRequest(format!(
                        "Urgent alert cooldown active for this chat; try again in {wait}s"
                    )));
                }
            }
            inner.last_urgent_by_chat.insert(chat_id.to_string(), now);
        }

        let id = Uuid::new_v4().to_string();
        let created_at = now.to_rfc3339();
        let alert_expires_at = (now + Duration::seconds(URGENT_ALERT_CLAIM_TTL_SECS)).to_rfc3339();
        let truncated_reason: String = clean_reason.chars().take(320).collect();
        let clean_title: String = if chat_title.trim().is_empty() {
            "Chat".to_string()
        } else {
            chat_title.trim().chars().take(120).collect()
        };

        {
            let _guard = acquire_write_guard().await;
            sqlx::query(
                "INSERT INTO urgent_alerts \
                 (id, chat_id, root_chat_id, is_side_chat, chat_title, reason, duration_secs, status, created_at, alert_expires_at) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?, ?)",
            )
            .bind(&id)
            .bind(chat_id)
            .bind(root_chat_id)
            .bind(if is_side_chat { 1_i64 } else { 0_i64 })
            .bind(&clean_title)
            .bind(&truncated_reason)
            .bind(duration_secs)
            .bind(&created_at)
            .bind(&alert_expires_at)
            .execute(&self.db)
            .await?;
        }

        Ok(UrgentAlertRecord {
            id,
            chat_id: chat_id.to_string(),
            root_chat_id: root_chat_id.map(ToString::to_string),
            is_side_chat,
            chat_title: clean_title,
            reason: truncated_reason,
            duration_secs,
            created_at,
            alert_expires_at,
        })
    }

    /// Claims an urgent alert when the owner clicks the push notification.
    /// - If Harness is currently unlocked (Normal mode), marks the alert dismissed and returns normal mode.
    /// - If locked (DailyLimit / NightCurfew) or already in urgent mode, unlocks strictly this one chat
    ///   for `duration_secs` starting from the first claim (idempotent while still active, rejected once expired).
    pub async fn claim_urgent_alert(
        &self,
        alert_id: &str,
    ) -> Result<(ClaimUrgentResponse, bool), AppError> {
        let trimmed_id = alert_id.trim();
        if trimmed_id.is_empty() {
            return Err(AppError::BadRequest("Missing urgent alert id".to_string()));
        }

        let row = sqlx::query(
            "SELECT id, chat_id, root_chat_id, is_side_chat, chat_title, reason, duration_secs, \
                    status, alert_expires_at, claimed_at, expires_at \
             FROM urgent_alerts WHERE id = ?",
        )
        .bind(trimmed_id)
        .fetch_optional(&self.db)
        .await?
        .ok_or_else(|| AppError::NotFound("Urgent alert not found".to_string()))?;

        let now = Utc::now();
        let id: String = row.try_get("id")?;
        let chat_id: String = row.try_get("chat_id")?;
        let root_chat_id: Option<String> = row.try_get("root_chat_id")?;
        let is_side_chat = row.try_get::<i64, _>("is_side_chat")? != 0;
        let chat_title: String = row.try_get("chat_title")?;
        let reason: String = row.try_get("reason")?;
        let duration_secs: i64 = row.try_get("duration_secs")?;
        let db_status: String = row.try_get("status")?;
        let alert_expires_raw: String = row.try_get("alert_expires_at")?;
        let existing_claimed_raw: Option<String> = row.try_get("claimed_at")?;
        let existing_expires_raw: Option<String> = row.try_get("expires_at")?;

        let alert_expires_at = DateTime::parse_from_rfc3339(&alert_expires_raw)
            .map(|d| d.with_timezone(&Utc))
            .unwrap_or(now);

        // Determine if Harness is currently in normal unlocked mode.
        let is_currently_normal = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            self.reconcile_time_locked(&mut inner, now, false);
            let daily_limit = self.effective_daily_limit_at(now);
            !inner.enabled
                || (!self.is_night_curfew_at_enabled(inner.enabled, now)
                    && inner.used_secs < daily_limit
                    && inner.active_urgent.is_none())
        };

        if is_currently_normal {
            if db_status == "pending" {
                let _guard = acquire_write_guard().await;
                let _ = sqlx::query(
                    "UPDATE urgent_alerts SET status = 'dismissed', claimed_at = ? WHERE id = ?",
                )
                .bind(now.to_rfc3339())
                .bind(&id)
                .execute(&self.db)
                .await;
            }
            let status = self.current_status_at(now);
            return Ok((
                ClaimUrgentResponse {
                    status,
                    opened_in_normal_mode: true,
                    chat_id,
                    root_chat_id,
                    is_side_chat,
                    chat_title,
                    reason,
                    duration_secs,
                },
                false,
            ));
        }

        // Harness is locked (or already in an urgent window). Validate one-time lifecycle.
        if db_status == "expired" || db_status == "dismissed" {
            return Err(AppError::Gone(
                "This urgent reply window has already expired".to_string(),
            ));
        }

        if db_status == "active" {
            let claimed_dt = existing_claimed_raw
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc));
            let expires_dt = existing_expires_raw
                .as_deref()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.with_timezone(&Utc));

            match (claimed_dt, expires_dt) {
                (Some(claimed_at), Some(expires_at)) if expires_at > now => {
                    // Already active and unexpired: keep exact original expires_at (no extension!).
                    let status = {
                        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        inner.active_urgent = Some(ActiveUrgentInternal {
                            alert_id: id.clone(),
                            chat_id: chat_id.clone(),
                            root_chat_id: root_chat_id.clone(),
                            is_side_chat,
                            chat_title: chat_title.clone(),
                            reason: reason.clone(),
                            duration_secs,
                            claimed_at,
                            expires_at,
                        });
                        let st = self.build_status_locked(&inner, now);
                        inner.last_broadcast_mode = Some(st.mode);
                        inner.last_broadcast_reason = st.lock_reason;
                        inner.last_broadcast_urgent_id = Some(id.clone());
                        st
                    };
                    return Ok((
                        ClaimUrgentResponse {
                            status,
                            opened_in_normal_mode: false,
                            chat_id,
                            root_chat_id,
                            is_side_chat,
                            chat_title,
                            reason,
                            duration_secs,
                        },
                        true,
                    ));
                }
                _ => {
                    self.mark_alert_expired_in_db(&id).await;
                    return Err(AppError::Gone(
                        "This urgent reply window has already expired".to_string(),
                    ));
                }
            }
        }

        // Status is 'pending': check unclaimed TTL before activating.
        if now > alert_expires_at {
            self.mark_alert_expired_in_db(&id).await;
            return Err(AppError::Gone(
                "This urgent notification has expired".to_string(),
            ));
        }

        let claimed_at = now;
        let expires_at = now + Duration::seconds(duration_secs);

        // Expire any previous active urgent alert and activate this one atomically.
        {
            let _guard = acquire_write_guard().await;
            let _ = sqlx::query(
                "UPDATE urgent_alerts SET status = 'expired' WHERE status = 'active' AND id != ?",
            )
            .bind(&id)
            .execute(&self.db)
            .await;

            sqlx::query(
                "UPDATE urgent_alerts SET status = 'active', claimed_at = ?, expires_at = ? WHERE id = ?",
            )
            .bind(claimed_at.to_rfc3339())
            .bind(expires_at.to_rfc3339())
            .bind(&id)
            .execute(&self.db)
            .await?;
        }

        let status = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_urgent = Some(ActiveUrgentInternal {
                alert_id: id.clone(),
                chat_id: chat_id.clone(),
                root_chat_id: root_chat_id.clone(),
                is_side_chat,
                chat_title: chat_title.clone(),
                reason: reason.clone(),
                duration_secs,
                claimed_at,
                expires_at,
            });
            let st = self.build_status_locked(&inner, now);
            inner.last_broadcast_mode = Some(st.mode);
            inner.last_broadcast_reason = st.lock_reason;
            inner.last_broadcast_urgent_id = Some(id.clone());
            st
        };

        Ok((
            ClaimUrgentResponse {
                status,
                opened_in_normal_mode: false,
                chat_id,
                root_chat_id,
                is_side_chat,
                chat_title,
                reason,
                duration_secs,
            },
            true,
        ))
    }

    /// Immediately locks the current urgent window early (user finished replying).
    pub async fn dismiss_active_urgent(&self) -> Result<(UsageGuardStatus, bool), AppError> {
        let now = Utc::now();
        let dismissed_id = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.active_urgent.take().map(|u| u.alert_id)
        };

        if let Some(alert_id) = &dismissed_id {
            self.mark_alert_expired_in_db(alert_id).await;
        }

        let status = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let st = self.build_status_locked(&inner, now);
            inner.last_broadcast_mode = Some(st.mode);
            inner.last_broadcast_reason = st.lock_reason;
            inner.last_broadcast_urgent_id = st.urgent_session.as_ref().map(|u| u.alert_id.clone());
            st
        };

        Ok((status, dismissed_id.is_some()))
    }

    /// Evaluates whether an HTTP API request is permitted under the current usage guard state.
    pub fn check_http_access(&self, method: &Method, path: &str) -> UsageAccessDecision {
        if !path.starts_with("/api/") {
            return UsageAccessDecision::Allowed;
        }

        let status = self.current_status();
        if !status.enabled {
            return UsageAccessDecision::Allowed;
        }
        match status.mode {
            UsageGuardMode::Normal => UsageAccessDecision::Allowed,
            UsageGuardMode::Locked => {
                if is_always_allowed_api_path(method, path) {
                    UsageAccessDecision::Allowed
                } else {
                    UsageAccessDecision::Locked(status)
                }
            }
            UsageGuardMode::Urgent => {
                if is_always_allowed_api_path(method, path) {
                    return UsageAccessDecision::Allowed;
                }
                let Some(urgent) = status.urgent_session.as_ref() else {
                    return UsageAccessDecision::Locked(status);
                };
                let allowed_chat_id = urgent.chat_id.clone();

                // Read-only providers list & STT endpoints are needed to render/use Composer in the urgent chat.
                if *method == Method::GET && path == "/api/providers" {
                    return UsageAccessDecision::Allowed;
                }
                if is_stt_api_path(path) {
                    return UsageAccessDecision::Allowed;
                }

                // Attachment fetches must belong to the urgent chat.
                if *method == Method::GET {
                    if let Some(att_id) = path.strip_prefix("/api/attachments/") {
                        if !att_id.is_empty() && !att_id.contains('/') {
                            return UsageAccessDecision::CheckAttachmentOwnership {
                                attachment_id: att_id.to_string(),
                                allowed_chat_id,
                                status,
                            };
                        }
                    }
                }

                // Chat-scoped endpoints strictly for the urgent chat ID.
                if is_urgent_chat_api_path(method, path, &allowed_chat_id) {
                    return UsageAccessDecision::Allowed;
                }

                UsageAccessDecision::UrgentRestricted {
                    allowed_chat_id,
                    status,
                }
            }
        }
    }

    /// Verifies that an attachment belongs to the specified chat (used in urgent mode).
    pub async fn attachment_belongs_to_chat(&self, attachment_id: &str, chat_id: &str) -> bool {
        sqlx::query_scalar::<_, i64>(
            "SELECT 1 FROM message_attachments WHERE id = ? AND chat_id = ? LIMIT 1",
        )
        .bind(attachment_id)
        .bind(chat_id)
        .fetch_optional(&self.db)
        .await
        .ok()
        .flatten()
        .is_some()
    }

    async fn mark_alert_expired_in_db(&self, alert_id: &str) {
        let _guard = acquire_write_guard().await;
        let _ = sqlx::query("UPDATE urgent_alerts SET status = 'expired' WHERE id = ?")
            .bind(alert_id)
            .execute(&self.db)
            .await;
    }

    fn is_night_curfew_at_enabled(&self, enabled: bool, now: DateTime<Utc>) -> bool {
        if !enabled {
            return false;
        }
        let hour = self.local_hour_at(now);
        is_hour_in_curfew(hour, self.config.night_start_hour, self.config.night_end_hour)
    }

    fn local_hour_at(&self, now: DateTime<Utc>) -> u32 {
        if let Some(mock_h) = self.config.mock_local_hour {
            return mock_h;
        }
        now.with_timezone(&Local).hour()
    }

    fn is_weekend_at(&self, now: DateTime<Utc>) -> bool {
        if let Some(mock_weekend) = self.config.mock_is_weekend {
            return mock_weekend;
        }
        matches!(
            now.with_timezone(&Local).weekday(),
            Weekday::Sat | Weekday::Sun
        )
    }

    fn effective_daily_limit_at(&self, now: DateTime<Utc>) -> i64 {
        if self.is_weekend_at(now) {
            self.config.weekend_daily_limit_secs
        } else {
            self.config.daily_limit_secs
        }
    }

    fn next_night_unlock_utc(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        if let Some(mock_h) = self.config.mock_local_hour {
            let hours_until = if mock_h >= self.config.night_start_hour {
                (24 - mock_h) + self.config.night_end_hour
            } else {
                self.config.night_end_hour.saturating_sub(mock_h)
            };
            return now + Duration::hours(hours_until as i64);
        }

        let local_now = now.with_timezone(&Local);
        let target_date: NaiveDate = if local_now.hour() >= self.config.night_start_hour {
            local_now.date_naive() + Duration::days(1)
        } else {
            local_now.date_naive()
        };
        let target_time = NaiveTime::from_hms_opt(self.config.night_end_hour, 0, 0)
            .unwrap_or_else(|| NaiveTime::from_hms_opt(6, 0, 0).unwrap());
        let naive_dt = target_date.and_time(target_time);
        match Local.from_local_datetime(&naive_dt) {
            LocalResult::Single(dt) => dt.with_timezone(&Utc),
            LocalResult::Ambiguous(dt, _) => dt.with_timezone(&Utc),
            LocalResult::None => (naive_dt + Duration::hours(1))
                .and_local_timezone(Local)
                .earliest()
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or_else(|| now + Duration::hours(7)),
        }
    }

    /// Reconciles 24h window reset, expired urgent sessions, stale clients, and optionally accrues active seconds.
    /// Returns `Some(expired_alert_id)` if an active urgent session expired during this step.
    fn reconcile_time_locked(
        &self,
        inner: &mut UsageStateInner,
        now: DateTime<Utc>,
        accrue: bool,
    ) -> Option<String> {
        // 1. Reset 24h rolling window once elapsed.
        if let Some(started) = inner.window_started_at {
            if now >= started + Duration::seconds(self.config.window_duration_secs) {
                inner.window_started_at = None;
                inner.used_secs = 0;
                inner.dirty = true;
            }
        }

        // 2. Expire finished urgent window.
        let mut expired_alert_id = None;
        if let Some(urgent) = inner.active_urgent.as_ref() {
            if now >= urgent.expires_at {
                expired_alert_id = Some(urgent.alert_id.clone());
                inner.active_urgent = None;
            }
        }

        // 3. Evict stale clients whose tabs closed/slept without sending hidden heartbeat.
        inner
            .active_clients
            .retain(|_, last_seen| (now - *last_seen).num_seconds() <= CLIENT_ACTIVE_TTL_SECS);

        if inner.active_clients.is_empty() {
            inner.last_active_tick_at = None;
            return expired_alert_id;
        }

        // 4. Accrue active time only in normal unlocked mode when guard is enabled.
        if !accrue || !inner.enabled {
            return expired_alert_id;
        }

        let night_locked = self.is_night_curfew_at_enabled(inner.enabled, now);
        let daily_limit = self.effective_daily_limit_at(now);
        let daily_exhausted = inner.used_secs >= daily_limit;
        let in_urgent = inner.active_urgent.is_some();

        if night_locked || daily_exhausted || in_urgent {
            inner.last_active_tick_at = None;
            return expired_alert_id;
        }

        // Active visible tab during normal hours: ensure rolling window is started.
        if inner.window_started_at.is_none() {
            inner.window_started_at = Some(now);
            inner.dirty = true;
        }

        if let Some(last_tick) = inner.last_active_tick_at {
            let delta = (now - last_tick).num_seconds();
            if delta > 0 {
                let credit = delta.min(MAX_TICK_DELTA_SECS);
                inner.used_secs = (inner.used_secs + credit).min(daily_limit);
                inner.last_active_tick_at = Some(now);
                inner.dirty = true;
            }
        } else {
            inner.last_active_tick_at = Some(now);
        }

        expired_alert_id
    }

    fn build_status_locked(&self, inner: &UsageStateInner, now: DateTime<Utc>) -> UsageGuardStatus {
        let daily_limit = self.effective_daily_limit_at(now);
        let window_dur = self.config.window_duration_secs;
        let used_secs = inner.used_secs.clamp(0, daily_limit);
        let remaining_secs = (daily_limit - used_secs).max(0);
        let window_resets_at_dt = inner
            .window_started_at
            .map(|s| s + Duration::seconds(window_dur));

        if !inner.enabled {
            return UsageGuardStatus {
                enabled: false,
                mode: UsageGuardMode::Normal,
                lock_reason: None,
                daily_limit_secs: daily_limit,
                window_duration_secs: window_dur,
                used_secs,
                remaining_secs,
                window_started_at: inner.window_started_at.map(|d| d.to_rfc3339()),
                window_resets_at: window_resets_at_dt.map(|d| d.to_rfc3339()),
                night_lock_active: false,
                night_start_hour: self.config.night_start_hour,
                night_end_hour: self.config.night_end_hour,
                unlocks_at: None,
                server_now: now.to_rfc3339(),
                urgent_session: None,
            };
        }

        let night_lock_active = self.is_night_curfew_at_enabled(inner.enabled, now);
        let daily_exhausted = used_secs >= daily_limit;

        let lock_reason = match (daily_exhausted, night_lock_active) {
            (true, true) => Some(UsageLockReason::DailyAndNight),
            (true, false) => Some(UsageLockReason::DailyLimit),
            (false, true) => Some(UsageLockReason::NightCurfew),
            (false, false) => None,
        };

        let urgent_dto = inner.active_urgent.as_ref().and_then(|u| {
            if u.expires_at <= now {
                return None;
            }
            let rem_ms = (u.expires_at - now).num_milliseconds();
            let rem = ((rem_ms + 999) / 1000).max(1);
            Some(UrgentSessionDto {
                alert_id: u.alert_id.clone(),
                chat_id: u.chat_id.clone(),
                root_chat_id: u.root_chat_id.clone(),
                is_side_chat: u.is_side_chat,
                chat_title: u.chat_title.clone(),
                reason: u.reason.clone(),
                duration_secs: u.duration_secs,
                claimed_at: u.claimed_at.to_rfc3339(),
                expires_at: u.expires_at.to_rfc3339(),
                remaining_secs: rem,
            })
        });

        let mode = if lock_reason.is_some() {
            if urgent_dto.is_some() {
                UsageGuardMode::Urgent
            } else {
                UsageGuardMode::Locked
            }
        } else {
            UsageGuardMode::Normal
        };

        let unlocks_at_dt = if lock_reason.is_some() {
            let mut candidate: Option<DateTime<Utc>> = None;
            if daily_exhausted {
                candidate = window_resets_at_dt.or_else(|| Some(now + Duration::seconds(window_dur)));
            }
            if night_lock_active {
                let night_end = self.next_night_unlock_utc(now);
                candidate = Some(match candidate {
                    Some(c) if c > night_end => c,
                    _ => night_end,
                });
            }
            // If the daily reset itself lands inside local night curfew hours, push unlock to 06:00.
            if let Some(c) = candidate {
                if self.config.mock_local_hour.is_none()
                    && is_hour_in_curfew(
                        c.with_timezone(&Local).hour(),
                        self.config.night_start_hour,
                        self.config.night_end_hour,
                    )
                {
                    candidate = Some(self.next_night_unlock_utc(c));
                }
            }
            candidate
        } else {
            None
        };

        UsageGuardStatus {
            enabled: true,
            mode,
            lock_reason,
            daily_limit_secs: daily_limit,
            window_duration_secs: window_dur,
            used_secs,
            remaining_secs,
            window_started_at: inner.window_started_at.map(|d| d.to_rfc3339()),
            window_resets_at: window_resets_at_dt.map(|d| d.to_rfc3339()),
            night_lock_active,
            night_start_hour: self.config.night_start_hour,
            night_end_hour: self.config.night_end_hour,
            unlocks_at: unlocks_at_dt.map(|d| d.to_rfc3339()),
            server_now: now.to_rfc3339(),
            urgent_session: if mode == UsageGuardMode::Urgent {
                urgent_dto
            } else {
                None
            },
        }
    }
}

fn is_hour_in_curfew(hour: u32, start_hour: u32, end_hour: u32) -> bool {
    if start_hour == end_hour {
        return false;
    }
    if start_hour > end_hour {
        // Overnight window (e.g. 23:00 .. 06:00).
        hour >= start_hour || hour < end_hour
    } else {
        hour >= start_hour && hour < end_hour
    }
}

fn is_always_allowed_api_path(method: &Method, path: &str) -> bool {
    if matches!(
        path,
        "/api/health"
            | "/api/remote/session"
            | "/api/remote/auth"
            | "/api/remote/logout"
            | "/api/usage/status"
            | "/api/usage/heartbeat"
            | "/api/usage/urgent/dismiss"
            | "/api/events"
            | "/api/events/watch"
    ) {
        return true;
    }
    if path.starts_with("/api/usage/urgent/") && path.ends_with("/claim") {
        return true;
    }
    if *method == Method::GET
        && matches!(
            path,
            "/api/system/settings"
                | "/api/system/notifications/sound"
                | "/api/system/update-status"
        )
    {
        return true;
    }
    false
}

fn is_stt_api_path(path: &str) -> bool {
    matches!(
        path,
        "/api/stt/status"
            | "/api/stt/start"
            | "/api/stt/stop"
            | "/api/stt/cancel"
            | "/api/stt/transcribe"
    )
}

fn is_urgent_chat_api_path(method: &Method, path: &str, allowed_chat_id: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/chats/") else {
        return false;
    };
    let Some(after_id) = rest.strip_prefix(allowed_chat_id) else {
        return false;
    };

    match (method, after_id) {
        (&Method::GET, "") => true,
        (&Method::POST, "/send") => true,
        (&Method::POST, "/stop") => true,
        (&Method::POST, "/choice") => true,
        (&Method::POST, "/tool-approval") => true,
        (&Method::GET, "/title/wait") => true,
        (&Method::GET, "/tasks") => true,
        (&Method::GET, "/tasks/state") => true,
        (&Method::GET, sub) if sub.starts_with("/messages/") && sub.contains("/tool-calls/") => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::init_pool;

    async fn test_pool() -> SqlitePool {
        let dir = std::env::temp_dir().join(format!("h2k_usage_test_{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        init_pool(&db_path).await.unwrap()
    }

    fn daytime_config(limit_secs: i64, window_secs: i64) -> UsageGuardConfig {
        UsageGuardConfig {
            enabled: true,
            env_override_enabled: None,
            daily_limit_secs: limit_secs,
            weekend_daily_limit_secs: limit_secs,
            window_duration_secs: window_secs,
            night_start_hour: 23,
            night_end_hour: 6,
            mock_local_hour: Some(14),
            mock_is_weekend: Some(false),
            allow_short_urgent: true,
            disable_cooldown: true,
        }
    }

    #[test]
    fn curfew_hour_bounds_are_exact() {
        assert!(!is_hour_in_curfew(22, 23, 6));
        assert!(is_hour_in_curfew(23, 23, 6));
        assert!(is_hour_in_curfew(0, 23, 6));
        assert!(is_hour_in_curfew(5, 23, 6));
        assert!(!is_hour_in_curfew(6, 23, 6));
        assert!(!is_hour_in_curfew(14, 23, 6));
    }

    #[tokio::test]
    async fn daily_limit_tracks_single_rate_across_multiple_tabs_and_locks() {
        let pool = test_pool().await;
        let mgr = UsageGuardManager::new(pool, daytime_config(10, 100));
        mgr.load_from_db().await.unwrap();

        let t0 = Utc::now();
        {
            let mut inner = mgr.inner.lock().unwrap();
            inner.active_clients.insert("pc-tab".into(), t0);
            inner.active_clients.insert("phone-tab".into(), t0);
            mgr.reconcile_time_locked(&mut inner, t0, true);
        }

        // Advance 6 seconds with 2 simultaneous tabs -> must accrue exactly 6s, NOT 12s.
        let t1 = t0 + Duration::seconds(6);
        {
            let mut inner = mgr.inner.lock().unwrap();
            inner.active_clients.insert("pc-tab".into(), t1);
            inner.active_clients.insert("phone-tab".into(), t1);
            mgr.reconcile_time_locked(&mut inner, t1, true);
            let st = mgr.build_status_locked(&inner, t1);
            assert_eq!(st.used_secs, 6);
            assert_eq!(st.remaining_secs, 4);
            assert_eq!(st.mode, UsageGuardMode::Normal);
        }

        // Advance another 5 seconds -> hits 10s limit and locks.
        let t2 = t1 + Duration::seconds(5);
        {
            let mut inner = mgr.inner.lock().unwrap();
            inner.active_clients.insert("pc-tab".into(), t2);
            mgr.reconcile_time_locked(&mut inner, t2, true);
            let st = mgr.build_status_locked(&inner, t2);
            assert_eq!(st.used_secs, 10);
            assert_eq!(st.remaining_secs, 0);
            assert_eq!(st.mode, UsageGuardMode::Locked);
            assert_eq!(st.lock_reason, Some(UsageLockReason::DailyLimit));
        }

        // After full rolling window passes (t0 + 101s), budget resets to 0.
        let t3 = t0 + Duration::seconds(101);
        {
            let mut inner = mgr.inner.lock().unwrap();
            mgr.reconcile_time_locked(&mut inner, t3, false);
            let st = mgr.build_status_locked(&inner, t3);
            assert_eq!(st.used_secs, 0);
            assert_eq!(st.remaining_secs, 10);
            assert_eq!(st.mode, UsageGuardMode::Normal);
            assert!(st.window_started_at.is_none());
        }
    }

    #[tokio::test]
    async fn night_curfew_locks_even_with_remaining_daily_budget() {
        let pool = test_pool().await;
        let mut cfg = daytime_config(3600, 86400);
        cfg.mock_local_hour = Some(23);
        let mgr = UsageGuardManager::new(pool, cfg);
        mgr.load_from_db().await.unwrap();

        let status = mgr.current_status();
        assert_eq!(status.mode, UsageGuardMode::Locked);
        assert_eq!(status.lock_reason, Some(UsageLockReason::NightCurfew));
        assert!(status.night_lock_active);
        assert_eq!(status.remaining_secs, 3600);
        assert!(status.unlocks_at.is_some());
    }

    #[tokio::test]
    async fn urgent_alert_claims_once_isolates_single_chat_and_rejects_reuse() {
        let pool = test_pool().await;
        let mut cfg = daytime_config(3600, 86400);
        cfg.mock_local_hour = Some(2); // Night curfew active -> locked
        let mgr = UsageGuardManager::new(pool.clone(), cfg);
        mgr.load_from_db().await.unwrap();

        assert_eq!(mgr.current_status().mode, UsageGuardMode::Locked);

        // Agent triggers urgent alert for chat-1 with 10s reply window.
        let alert = mgr
            .create_urgent_alert("chat-1", None, false, "Client Ops", "Need approval", 10)
            .await
            .unwrap();

        // Claiming unlocks strictly chat-1.
        let (claimed, changed) = mgr.claim_urgent_alert(&alert.id).await.unwrap();
        assert!(changed);
        assert!(!claimed.opened_in_normal_mode);
        assert_eq!(claimed.status.mode, UsageGuardMode::Urgent);
        assert_eq!(
            claimed.status.urgent_session.as_ref().unwrap().chat_id,
            "chat-1"
        );

        // Middleware allows chat-1 but blocks chat-2 and global chat list.
        assert!(matches!(
            mgr.check_http_access(&Method::GET, "/api/chats/chat-1"),
            UsageAccessDecision::Allowed
        ));
        assert!(matches!(
            mgr.check_http_access(&Method::POST, "/api/chats/chat-1/send"),
            UsageAccessDecision::Allowed
        ));
        assert!(matches!(
            mgr.check_http_access(&Method::GET, "/api/chats/chat-2"),
            UsageAccessDecision::UrgentRestricted { .. }
        ));
        assert!(matches!(
            mgr.check_http_access(&Method::GET, "/api/chats"),
            UsageAccessDecision::UrgentRestricted { .. }
        ));
        assert!(matches!(
            mgr.check_http_access(&Method::POST, "/api/chats"),
            UsageAccessDecision::UrgentRestricted { .. }
        ));

        // Second claim while still active returns the same expires_at without extending.
        let first_expires = claimed.status.urgent_session.unwrap().expires_at;
        let (claimed2, _) = mgr.claim_urgent_alert(&alert.id).await.unwrap();
        assert_eq!(
            claimed2.status.urgent_session.unwrap().expires_at,
            first_expires
        );

        // Dismissing locks immediately, and trying to reclaim the same alert returns Gone.
        let (dismissed_status, was_active) = mgr.dismiss_active_urgent().await.unwrap();
        assert!(was_active);
        assert_eq!(dismissed_status.mode, UsageGuardMode::Locked);

        let err = mgr.claim_urgent_alert(&alert.id).await.unwrap_err();
        assert!(matches!(err, AppError::Gone(_)));
    }

    #[tokio::test]
    async fn persistence_survives_restart() {
        let pool = test_pool().await;
        let mgr1 = UsageGuardManager::new(pool.clone(), daytime_config(3600, 86400));
        mgr1.load_from_db().await.unwrap();
        {
            let mut inner = mgr1.inner.lock().unwrap();
            inner.window_started_at = Some(Utc::now() - Duration::minutes(10));
            inner.used_secs = 1234;
            inner.dirty = true;
        }
        mgr1.flush_to_db().await.unwrap();

        let mgr2 = UsageGuardManager::new(pool, daytime_config(3600, 86400));
        mgr2.load_from_db().await.unwrap();
        let st = mgr2.current_status();
        assert_eq!(st.used_secs, 1234);
        assert_eq!(st.remaining_secs, 3600 - 1234);
        assert!(st.window_started_at.is_some());
    }

    #[tokio::test]
    async fn weekend_grants_two_hours_while_weekday_grants_one_hour() {
        let pool = test_pool().await;

        let weekday_cfg = UsageGuardConfig {
            enabled: true,
            mock_local_hour: Some(14),
            mock_is_weekend: Some(false),
            ..UsageGuardConfig::default()
        };
        let weekday_mgr = UsageGuardManager::new(pool.clone(), weekday_cfg);
        weekday_mgr.load_from_db().await.unwrap();
        {
            let mut inner = weekday_mgr.inner.lock().unwrap();
            inner.window_started_at = Some(Utc::now() - Duration::minutes(30));
            inner.used_secs = 3600;
            inner.dirty = true;
        }
        weekday_mgr.flush_to_db().await.unwrap();

        let wd_status = weekday_mgr.current_status();
        assert_eq!(wd_status.daily_limit_secs, 3600);
        assert_eq!(wd_status.window_duration_secs, 23 * 60 * 60);
        assert_eq!(wd_status.remaining_secs, 0);
        assert_eq!(wd_status.mode, UsageGuardMode::Locked);
        assert_eq!(wd_status.lock_reason, Some(UsageLockReason::DailyLimit));

        // On Saturday/Sunday, the same DB state gets a 2-hour (7200s) budget.
        let weekend_cfg = UsageGuardConfig {
            enabled: true,
            mock_local_hour: Some(14),
            mock_is_weekend: Some(true),
            ..UsageGuardConfig::default()
        };
        let weekend_mgr = UsageGuardManager::new(pool, weekend_cfg);
        weekend_mgr.load_from_db().await.unwrap();

        let we_status = weekend_mgr.current_status();
        assert_eq!(we_status.daily_limit_secs, 7200);
        assert_eq!(we_status.used_secs, 3600);
        assert_eq!(we_status.remaining_secs, 3600);
        assert_eq!(we_status.mode, UsageGuardMode::Normal);
    }

    #[tokio::test]
    async fn default_disabled_and_runtime_toggle_updates_lock_access() {
        let pool = test_pool().await;
        let cfg = UsageGuardConfig {
            mock_local_hour: Some(23),
            ..UsageGuardConfig::default()
        };
        assert!(!cfg.enabled, "Usage Guard must default to disabled");
        let mgr = UsageGuardManager::new(pool, cfg);
        mgr.load_from_db().await.unwrap();

        let init_status = mgr.current_status();
        assert!(!init_status.enabled);
        assert_eq!(init_status.mode, UsageGuardMode::Normal);
        assert!(matches!(
            mgr.check_http_access(&Method::GET, "/api/chats"),
            UsageAccessDecision::Allowed
        ));

        let enabled_status = mgr
            .set_enabled(true)
            .expect("enabling should emit status change");
        assert!(enabled_status.enabled);
        assert_eq!(enabled_status.mode, UsageGuardMode::Locked);
        assert_eq!(enabled_status.lock_reason, Some(UsageLockReason::NightCurfew));
        assert!(matches!(
            mgr.check_http_access(&Method::GET, "/api/chats"),
            UsageAccessDecision::Locked(_)
        ));
        assert!(mgr.set_enabled(true).is_none());

        let disabled_status = mgr
            .set_enabled(false)
            .expect("disabling should emit status change");
        assert!(!disabled_status.enabled);
        assert_eq!(disabled_status.mode, UsageGuardMode::Normal);
        assert!(matches!(
            mgr.check_http_access(&Method::GET, "/api/chats"),
            UsageAccessDecision::Allowed
        ));
    }
}
