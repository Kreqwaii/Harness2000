CREATE TABLE IF NOT EXISTS message_attachments (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    message_id TEXT NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    message_seq INTEGER NOT NULL,
    filename TEXT NOT NULL,
    mime_type TEXT NOT NULL,
    storage_rel_path TEXT NOT NULL,
    byte_size INTEGER NOT NULL,
    sort_order INTEGER NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_message_attachments_message
    ON message_attachments(message_id, sort_order ASC);
CREATE INDEX IF NOT EXISTS idx_message_attachments_chat_seq
    ON message_attachments(chat_id, message_seq);
