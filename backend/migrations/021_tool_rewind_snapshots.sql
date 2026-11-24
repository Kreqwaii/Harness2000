CREATE TABLE IF NOT EXISTS tool_file_backups (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    turn_seq INTEGER NOT NULL,
    tool_call_id TEXT NOT NULL,
    path_key TEXT NOT NULL,
    file_path TEXT NOT NULL,
    existed INTEGER NOT NULL,
    backup_file TEXT,
    created_at TEXT NOT NULL,
    UNIQUE(chat_id, tool_call_id, path_key)
);

CREATE INDEX IF NOT EXISTS idx_tool_file_backups_chat_seq_created
    ON tool_file_backups(chat_id, turn_seq, created_at);

CREATE INDEX IF NOT EXISTS idx_tool_file_backups_chat_tool
    ON tool_file_backups(chat_id, tool_call_id);

CREATE TABLE IF NOT EXISTS tool_snapshots (
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    turn_seq INTEGER NOT NULL,
    tool_call_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    project_path TEXT NOT NULL,
    before_tree TEXT NOT NULL,
    after_tree TEXT,
    touched_paths_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (chat_id, tool_call_id)
);

CREATE INDEX IF NOT EXISTS idx_tool_snapshots_chat_seq
    ON tool_snapshots(chat_id, turn_seq);

ALTER TABLE chats ADD COLUMN spawned_on_tool_call_id TEXT;
