CREATE TABLE IF NOT EXISTS providers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    base_url TEXT NOT NULL,
    api_key TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS provider_models (
    provider_id TEXT NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (provider_id, model_id)
);

CREATE TABLE IF NOT EXISTS chats (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL DEFAULT '',
    provider_id TEXT REFERENCES providers(id) ON DELETE SET NULL,
    model TEXT NOT NULL DEFAULT '',
    reasoning TEXT NOT NULL DEFAULT 'off' CHECK (reasoning IN ('off', 'low', 'medium', 'high')),
    status TEXT NOT NULL DEFAULT 'idle' CHECK (status IN ('idle', 'generating')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS messages (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
    thinking TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL DEFAULT '',
    timings_json TEXT,
    stopped INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    UNIQUE (chat_id, seq)
);

CREATE INDEX IF NOT EXISTS idx_chats_updated_at ON chats(updated_at DESC, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_messages_chat_seq ON messages(chat_id, seq ASC);
