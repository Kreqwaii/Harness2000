-- Remove provider default model: agents carry their own model explicitly.
ALTER TABLE providers DROP COLUMN default_model;
