ALTER TABLE chats ADD COLUMN pinned_at TEXT DEFAULT NULL;

CREATE INDEX IF NOT EXISTS idx_chats_pinned_updated
    ON chats(pinned_at DESC, updated_at DESC);
