-- Tasks Autopilot: reopen metadata on checklist items, persisted autopilot state, and rewind snapshots.

ALTER TABLE chat_tasks ADD COLUMN reopened INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chat_tasks ADD COLUMN reopen_note TEXT;

CREATE TABLE IF NOT EXISTS chat_task_states (
    chat_id TEXT PRIMARY KEY NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    phase TEXT NOT NULL DEFAULT 'ready',
    detail TEXT,
    verify_status TEXT NOT NULL DEFAULT 'pending',
    verify_pass_count INTEGER NOT NULL DEFAULT 0,
    verify_note TEXT,
    waiting_reason TEXT,
    retry_attempt INTEGER NOT NULL DEFAULT 0,
    retry_at TEXT,
    retry_error TEXT,
    no_progress_wakeups INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS chat_task_snapshots (
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    message_seq INTEGER NOT NULL,
    tasks_json TEXT NOT NULL,
    state_json TEXT,
    created_at TEXT NOT NULL,
    PRIMARY KEY (chat_id, message_seq)
);

CREATE INDEX IF NOT EXISTS idx_chat_task_snapshots_chat_seq
    ON chat_task_snapshots (chat_id, message_seq);
