-- A second device may ask to join without displacing the connected one.
ALTER TABLE call_participants
    ADD COLUMN pending_connection_id UUID,
    ADD COLUMN pending_until TIMESTAMPTZ;

-- Keep anonymous time spans for the call card when an account is deleted.
ALTER TABLE call_connections
    DROP CONSTRAINT call_connections_user_id_fkey,
    ALTER COLUMN user_id DROP NOT NULL,
    ADD CONSTRAINT call_connections_user_id_fkey FOREIGN KEY (user_id)
        REFERENCES users(id) ON DELETE SET NULL,
    ADD CONSTRAINT anonymous_interval_closed CHECK (user_id IS NOT NULL OR disconnected_at IS NOT NULL);
