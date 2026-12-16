ALTER TABLE bots
    ADD COLUMN IF NOT EXISTS username TEXT;

UPDATE bots
    SET username = 'bot_' || REPLACE(LEFT(id::TEXT, 8), '-', '')
    WHERE username IS NULL;

ALTER TABLE bots
    ALTER COLUMN username SET NOT NULL;

CREATE UNIQUE INDEX IF NOT EXISTS idx_bots_username_lower ON bots (LOWER(username));
