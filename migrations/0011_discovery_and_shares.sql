ALTER TABLE bots ADD COLUMN is_private BOOLEAN NOT NULL DEFAULT TRUE;
ALTER TABLE chats ADD COLUMN is_private BOOLEAN NOT NULL DEFAULT TRUE;
ALTER TABLE messages ADD COLUMN shares JSONB NOT NULL DEFAULT '[]'::jsonb;
ALTER TABLE group_votes ADD COLUMN target_private BOOLEAN;
ALTER TABLE group_votes DROP CONSTRAINT IF EXISTS group_votes_kind_check;
ALTER TABLE group_votes ADD CONSTRAINT group_votes_kind_check
    CHECK (kind IN ('add_member', 'remove_member', 'add_bot', 'remove_bot', 'change_name', 'change_avatar', 'change_privacy'));
