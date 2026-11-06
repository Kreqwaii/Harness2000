-- Agent tool access mode: 'standard' (workspace-only paths) or 'omni' (full disk).
ALTER TABLE agents ADD COLUMN tools_mode TEXT NOT NULL DEFAULT 'standard';
