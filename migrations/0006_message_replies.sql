-- Retire after rollout and consolidation into the baseline for new installations.
-- Keep the original ID even after deletion so a reply can show a deleted quote.
ALTER TABLE messages ADD COLUMN IF NOT EXISTS reply_to UUID;
ALTER TABLE messages ADD COLUMN IF NOT EXISTS edited_at TIMESTAMPTZ;
