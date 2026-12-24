ALTER TABLE messages RENAME COLUMN content TO body;
ALTER TABLE messages RENAME COLUMN reply_to TO reply;

ALTER TABLE messages
    ADD COLUMN IF NOT EXISTS title TEXT,
    ADD COLUMN IF NOT EXISTS image_url TEXT,
    ADD COLUMN IF NOT EXISTS image_file UUID REFERENCES files(id) ON DELETE SET NULL;

UPDATE messages
SET
    title = COALESCE(title, NULLIF(BTRIM(card->>'title'), '')),
    body = CASE
        WHEN BTRIM(body) = '' AND card->>'body' IS NOT NULL THEN BTRIM(card->>'body')
        ELSE body
    END,
    image_url = COALESCE(image_url, NULLIF(BTRIM(card->>'image_url'), '')),
    image_file = COALESCE(
        image_file,
        CASE
            WHEN card->>'image_file_id' ~* '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                 AND EXISTS (SELECT 1 FROM files f WHERE f.id = (card->>'image_file_id')::uuid)
            THEN (card->>'image_file_id')::uuid
            ELSE NULL
        END
    )
WHERE card IS NOT NULL;

UPDATE messages
SET buttons = COALESCE(
    (
        SELECT jsonb_agg(jsonb_build_object('sign', COALESCE(NULLIF(BTRIM(b->>'label'), ''), b->>'sign'), 'url', b->>'url'))
        FROM jsonb_array_elements(buttons) AS b
        WHERE b->>'url' IS NOT NULL AND BTRIM(b->>'url') <> ''
          AND COALESCE(NULLIF(BTRIM(b->>'label'), ''), NULLIF(BTRIM(b->>'sign'), '')) IS NOT NULL
    ),
    '[]'::jsonb
)
WHERE jsonb_typeof(buttons) = 'array' AND jsonb_array_length(buttons) > 0;

DROP INDEX IF EXISTS idx_messages_bot_external_id;
DROP INDEX IF EXISTS idx_messages_expires_at;
DROP INDEX IF EXISTS idx_messages_metadata_gin;

ALTER TABLE messages
    DROP COLUMN IF EXISTS card,
    DROP COLUMN IF EXISTS external_id,
    DROP COLUMN IF EXISTS metadata,
    DROP COLUMN IF EXISTS expires_at;

ALTER TABLE chats
    DROP COLUMN IF EXISTS topic;

ALTER TABLE bots RENAME COLUMN allow_critical_push TO critical_push;

ALTER TABLE bots
    DROP COLUMN IF EXISTS recent_errors,
    DROP COLUMN IF EXISTS outbound_webhook_url,
    DROP COLUMN IF EXISTS trigger_mentions,
    DROP COLUMN IF EXISTS trigger_dm,
    DROP COLUMN IF EXISTS trigger_buttons;

DROP TABLE IF EXISTS bot_webhook_deliveries;
