CREATE TABLE IF NOT EXISTS chat_rewound_branches (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    rewind_from_seq INTEGER NOT NULL,
    message_count INTEGER NOT NULL,
    messages_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_chat_rewound_branches_chat_created
    ON chat_rewound_branches (chat_id, created_at DESC);
