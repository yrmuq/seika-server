-- Keep acknowledgement IDs without storing another copy of a deleted post.
CREATE TABLE bot_receipts (
    bot_id UUID NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    client_id UUID NOT NULL,
    message_id UUID NOT NULL,
    push_queued BOOLEAN NOT NULL,
    PRIMARY KEY (bot_id, chat_id, client_id)
);
CREATE INDEX bot_receipts_chat ON bot_receipts(chat_id);
CREATE INDEX messages_timeline ON messages(chat_id, created_at DESC, id DESC);
CREATE INDEX chats_admin_page ON chats(created_at, id);
CREATE INDEX bots_admin_page ON bots(created_at, id);
CREATE INDEX invites_admin_page ON invites(created_at, id);

-- Only detached private files, never a live user's standalone upload or a shared file.
UPDATE files f SET expires_at=clock_timestamp()
WHERE f.chat_id IS NULL AND f.uploader_id IS NULL AND f.uploader_bot_id IS NULL
  AND (f.expires_at IS NULL OR f.expires_at>now())
  AND NOT EXISTS (SELECT FROM messages m WHERE m.image_file=f.id OR
      m.attachments @> jsonb_build_array(jsonb_build_object('id', f.id)));
