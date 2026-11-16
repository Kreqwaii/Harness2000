ALTER TABLE chats ADD COLUMN is_side_chat INTEGER NOT NULL DEFAULT 0 CHECK (is_side_chat IN (0, 1));
ALTER TABLE chats ADD COLUMN auto_delete_on_finish INTEGER NOT NULL DEFAULT 0 CHECK (auto_delete_on_finish IN (0, 1));
ALTER TABLE chats ADD COLUMN snapshot_messages_json TEXT;

CREATE INDEX IF NOT EXISTS idx_chats_updated_at ON chats(updated_at DESC);
CREATE INDEX IF NOT EXISTS idx_chats_root_side ON chats(root_chat_id, is_side_chat, created_at ASC);
