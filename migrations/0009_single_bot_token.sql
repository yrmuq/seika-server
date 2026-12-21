-- Revoke both legacy credentials without removing bots, memberships or messages.
ALTER TABLE bots DROP COLUMN signing_secret, DROP COLUMN api_token_hash;
ALTER TABLE bots ADD COLUMN api_token_hash BYTEA UNIQUE;
UPDATE bots SET token_prefix = '';
ALTER TABLE bots ADD CONSTRAINT bot_token_state CHECK (
    (api_token_hash IS NULL AND token_prefix = '') OR
    (api_token_hash IS NOT NULL AND octet_length(api_token_hash) = 32
        AND token_prefix ~ '^token_[0-9a-f]{5}$')
);
