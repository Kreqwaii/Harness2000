ALTER TABLE chats ADD COLUMN root_chat_id TEXT REFERENCES chats(id) ON DELETE CASCADE;
ALTER TABLE chats ADD COLUMN parent_chat_id TEXT REFERENCES chats(id) ON DELETE CASCADE;
ALTER TABLE chats ADD COLUMN agent_name TEXT;
ALTER TABLE chats ADD COLUMN agent_role TEXT NOT NULL DEFAULT '';
ALTER TABLE chats ADD COLUMN read_only INTEGER NOT NULL DEFAULT 0 CHECK (read_only IN (0, 1));
ALTER TABLE chats ADD COLUMN can_spawn INTEGER NOT NULL DEFAULT 1 CHECK (can_spawn IN (0, 1));
ALTER TABLE chats ADD COLUMN allowed_tools_json TEXT;
ALTER TABLE chats ADD COLUMN spawned_on_root_seq INTEGER;

CREATE INDEX IF NOT EXISTS idx_chats_root_chat_id ON chats(root_chat_id, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_chats_parent_chat_id ON chats(parent_chat_id);

ALTER TABLE messages ADD COLUMN origin_root_seq INTEGER;

CREATE INDEX IF NOT EXISTS idx_messages_chat_origin_root_seq
    ON messages(chat_id, origin_root_seq);

CREATE TABLE IF NOT EXISTS agent_messages (
    id TEXT PRIMARY KEY,
    root_chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    sender_chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    sender_name TEXT NOT NULL,
    recipient_chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    recipient_name TEXT NOT NULL,
    content TEXT NOT NULL,
    origin_root_seq INTEGER,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_agent_messages_root_created
    ON agent_messages(root_chat_id, created_at ASC);
