ALTER TABLE chats ADD COLUMN context_tokens INTEGER NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS chat_compactions (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    after_seq INTEGER NOT NULL,
    after_block_idx INTEGER,
    focus TEXT NOT NULL DEFAULT '',
    summary TEXT NOT NULL,
    tokens_before INTEGER NOT NULL DEFAULT 0,
    tokens_after INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_compactions_chat_seq
    ON chat_compactions(chat_id, after_seq ASC, created_at ASC);
