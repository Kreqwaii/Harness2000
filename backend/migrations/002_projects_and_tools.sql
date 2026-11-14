CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL
);

ALTER TABLE chats ADD COLUMN project_id TEXT REFERENCES projects(id) ON DELETE SET NULL;
ALTER TABLE messages ADD COLUMN blocks_json TEXT;
ALTER TABLE messages ADD COLUMN wakeup_source TEXT;

CREATE INDEX IF NOT EXISTS idx_chats_project_id ON chats(project_id);
