CREATE INDEX IF NOT EXISTS idx_agent_messages_sender_chat_id
    ON agent_messages(sender_chat_id);

CREATE INDEX IF NOT EXISTS idx_agent_messages_recipient_chat_id
    ON agent_messages(recipient_chat_id);
