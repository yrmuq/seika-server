ALTER TABLE files
    ADD COLUMN IF NOT EXISTS uploader_bot_id UUID REFERENCES bots(id) ON DELETE SET NULL;

ALTER TABLE messages
    ADD COLUMN IF NOT EXISTS card JSONB,
    ADD COLUMN IF NOT EXISTS external_id TEXT;

CREATE UNIQUE INDEX IF NOT EXISTS idx_messages_bot_external_id
    ON messages (sender_bot_id, chat_id, external_id)
    WHERE sender_bot_id IS NOT NULL AND external_id IS NOT NULL;

ALTER TABLE bots
    ADD COLUMN IF NOT EXISTS allow_critical_push BOOLEAN NOT NULL DEFAULT FALSE,
    ADD COLUMN IF NOT EXISTS recent_errors JSONB NOT NULL DEFAULT '[]'::jsonb;
