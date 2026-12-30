ALTER TABLE messages ADD COLUMN call_history JSONB;
ALTER TABLE call_participants ADD COLUMN connection_id UUID,
    ADD COLUMN last_ping TIMESTAMPTZ;

CREATE TABLE call_connections (
    id UUID PRIMARY KEY,
    call_id UUID NOT NULL REFERENCES calls(id) ON DELETE CASCADE,
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    connected_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    disconnected_at TIMESTAMPTZ
);
CREATE UNIQUE INDEX one_live_connection ON call_connections(call_id,user_id) WHERE disconnected_at IS NULL;
CREATE INDEX connection_timeline ON call_connections(call_id,connected_at);
CREATE TABLE call_rings (
    call_id UUID NOT NULL REFERENCES calls(id) ON DELETE CASCADE,
    recipient UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    last_ring TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (call_id,recipient)
);
