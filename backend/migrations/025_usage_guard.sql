-- Usage Guard: strict 2h active time per 24h rolling window, 23:00-06:00 local night curfew,
-- and one-time urgent agent push alerts that unlock a single chat for an agent-defined timer.

CREATE TABLE IF NOT EXISTS usage_guard_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    window_started_at TEXT,
    used_secs INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS urgent_alerts (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL,
    root_chat_id TEXT,
    is_side_chat INTEGER NOT NULL DEFAULT 0,
    chat_title TEXT NOT NULL,
    reason TEXT NOT NULL,
    duration_secs INTEGER NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    created_at TEXT NOT NULL,
    alert_expires_at TEXT NOT NULL,
    claimed_at TEXT,
    expires_at TEXT
);

CREATE INDEX IF NOT EXISTS idx_urgent_alerts_status_expires
    ON urgent_alerts (status, expires_at);

CREATE INDEX IF NOT EXISTS idx_urgent_alerts_chat_created
    ON urgent_alerts (chat_id, created_at DESC);
