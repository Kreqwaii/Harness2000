ALTER TABLE chats ADD COLUMN can_create_chat INTEGER NOT NULL DEFAULT 1;
UPDATE chats SET can_create_chat = 0 WHERE parent_chat_id IS NOT NULL AND is_side_chat = 0;
