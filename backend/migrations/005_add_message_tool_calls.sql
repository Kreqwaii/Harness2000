-- Add tool_calls column to messages table for persisting executed tools
ALTER TABLE messages ADD COLUMN tool_calls TEXT;
