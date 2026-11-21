CREATE TABLE IF NOT EXISTS turn_file_changes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    turn_seq INTEGER NOT NULL,
    path_key TEXT NOT NULL,
    file_path TEXT NOT NULL,
    change_kind TEXT NOT NULL DEFAULT 'modified',
    added_lines INTEGER NOT NULL DEFAULT 0,
    removed_lines INTEGER NOT NULL DEFAULT 0,
    is_binary INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL,
    UNIQUE(chat_id, turn_seq, path_key)
);

CREATE INDEX IF NOT EXISTS idx_turn_file_changes_chat_turn
    ON turn_file_changes(chat_id, turn_seq);
