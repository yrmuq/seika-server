-- Only references and scheduling state. Resolve the current registration and preview at delivery.
CREATE TABLE push_queue (
    batch_id UUID NOT NULL,
    device_id UUID NOT NULL,
    installation_id UUID,
    chat_id UUID NOT NULL,
    user_id UUID NOT NULL,
    event TEXT NOT NULL,
    message_id UUID REFERENCES messages(id) ON DELETE CASCADE,
    call_id UUID REFERENCES calls(id) ON DELETE CASCADE,
    caller_id UUID,
    priority TEXT NOT NULL DEFAULT 'normal',
    collapse_key TEXT,
    bypass_mute BOOLEAN NOT NULL DEFAULT FALSE,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (batch_id, device_id),
    FOREIGN KEY (chat_id, user_id) REFERENCES chat_members(chat_id, user_id) ON DELETE CASCADE,
    CHECK ((event = 'message.created' AND message_id IS NOT NULL AND call_id IS NULL)
        OR (event IN ('call.ringing', 'call.answered', 'call.ended') AND call_id IS NOT NULL AND message_id IS NULL))
);
CREATE INDEX push_due ON push_queue(next_attempt);
CREATE INDEX push_message ON push_queue(message_id) WHERE message_id IS NOT NULL;
CREATE INDEX push_call ON push_queue(call_id) WHERE call_id IS NOT NULL;
CREATE INDEX push_member ON push_queue(chat_id, user_id);
