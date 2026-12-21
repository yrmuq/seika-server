SELECT m.id, m.chat_id, m.sender_user_id, m.sender_bot_id,
       COALESCE(u.display_name, b.name, 'System') AS sender_name,
       m.content, m.attachments, m.buttons, m.call_history, m.created_at,
       m.updated_at, m.edited_at,
       CASE WHEN q.created_at <= viewer.cleared_at THEN NULL ELSE m.reply_to END AS reply_to,
       CASE WHEN q.id IS NOT NULL AND (viewer.cleared_at IS NULL OR q.created_at > viewer.cleared_at) THEN jsonb_build_object(
           'name', COALESCE(qu.display_name, qb.name, 'System'),
           'text', LEFT(COALESCE(NULLIF(q.content, ''), q.attachments->0->>'filename', ''), 240)
       ) END AS quote
FROM messages m
LEFT JOIN chat_members viewer ON viewer.chat_id = m.chat_id AND viewer.user_id = $5
LEFT JOIN users u ON u.id = m.sender_user_id
LEFT JOIN bots b ON b.id = m.sender_bot_id
LEFT JOIN messages q ON q.chat_id = m.chat_id AND q.id = m.reply_to
LEFT JOIN users qu ON qu.id = q.sender_user_id
LEFT JOIN bots qb ON qb.id = q.sender_bot_id
WHERE (viewer.cleared_at IS NULL OR m.created_at > viewer.cleared_at) AND m.chat_id = $1 AND ($2::uuid IS NULL OR m.id < $2)
  AND ($3::uuid IS NULL OR m.id = $3)
ORDER BY m.id DESC
LIMIT $4
