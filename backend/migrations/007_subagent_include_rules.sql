-- Opt-in rules inheritance for subagents (root chats default to 1, subagents default to 0).
ALTER TABLE chats ADD COLUMN include_rules INTEGER NOT NULL DEFAULT 1;
UPDATE chats SET include_rules = 0 WHERE parent_chat_id IS NOT NULL;
