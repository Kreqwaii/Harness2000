CREATE TABLE IF NOT EXISTS turn_snapshots (
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
    project_path TEXT,
    before_tree TEXT,
    after_tree TEXT,
    touched_paths_json TEXT NOT NULL DEFAULT '[]',
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (chat_id, seq)
);

CREATE TABLE IF NOT EXISTS turn_file_backups (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    path_key TEXT NOT NULL,
    file_path TEXT NOT NULL,
    existed INTEGER NOT NULL CHECK (existed IN (0, 1)),
    backup_file TEXT,
    created_at TEXT NOT NULL,
    UNIQUE (chat_id, seq, path_key)
);

CREATE INDEX IF NOT EXISTS idx_turn_snapshots_project_updated
    ON turn_snapshots(project_id, updated_at);
CREATE INDEX IF NOT EXISTS idx_turn_file_backups_chat_seq
    ON turn_file_backups(chat_id, seq);
