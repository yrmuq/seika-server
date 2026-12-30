SELECT m.id, m.chat_id, m.sender_user_id, m.sender_bot_id,
       COALESCE(u.display_name, b.name, 'System') AS sender_name,
       COALESCE(b.critical_push, false) AS critical_push,
       m.title, m.body, m.attachments, m.image_url, m.image_file, m.buttons,
       COALESCE((
           SELECT jsonb_agg(
               CASE WHEN s->>'kind' = 'group' THEN jsonb_build_object(
                   'kind', 'group',
                   'id', s->>'id',
                   'name', sc.name,
                   'username', NULL,
                   'avatar_url', CASE WHEN sc.avatar_key IS NOT NULL THEN '/api/v1/chats/' || sc.id::text || '/avatar' END,
                   'member_count', COALESCE((SELECT COUNT(*)::BIGINT FROM chat_members sm WHERE sm.chat_id = sc.id), 0),
                   'is_member', EXISTS(SELECT 1 FROM chat_members sm WHERE sm.chat_id = sc.id AND sm.user_id = $5),
                   'is_private', COALESCE(sc.is_private, TRUE),
                   'exists', sc.id IS NOT NULL
               ) ELSE jsonb_build_object(
                   'kind', 'bot',
                   'id', s->>'id',
                   'name', sb.name,
                   'username', sb.username,
                   'avatar_url', CASE WHEN sb.avatar_key IS NOT NULL THEN '/api/v1/bots/' || sb.id::text || '/avatar' END,
                   'member_count', 0,
                   'is_member', FALSE,
                   'is_private', COALESCE(sb.is_private, TRUE),
                   'exists', sb.id IS NOT NULL
               ) END
               ORDER BY ord
           )
           FROM jsonb_array_elements(m.shares) WITH ORDINALITY AS arr(s, ord)
           LEFT JOIN chats sc ON s->>'kind' = 'group' AND sc.id = (s->>'id')::uuid AND sc.kind = 'group'
           LEFT JOIN bots sb ON s->>'kind' = 'bot' AND sb.id = (s->>'id')::uuid
       ), '[]'::jsonb) AS shares,
       m.call_history, m.created_at,
       m.updated_at, m.edited_at,
       CASE WHEN q.created_at <= viewer.cleared_at THEN NULL ELSE m.reply END AS reply,
       CASE WHEN q.id IS NOT NULL AND (viewer.cleared_at IS NULL OR q.created_at > viewer.cleared_at) THEN jsonb_build_object(
           'name', COALESCE(qu.display_name, qb.name, 'System'),
           'text', COALESCE(NULLIF(q.title, ''), NULLIF(q.body, ''), q.attachments->0->>'filename', CASE WHEN jsonb_array_length(q.shares) > 0 THEN '[Card]' ELSE '' END)
       ) END AS quote
FROM messages m
LEFT JOIN chat_members viewer ON viewer.chat_id = m.chat_id AND viewer.user_id = $5
LEFT JOIN users u ON u.id = m.sender_user_id
LEFT JOIN bots b ON b.id = m.sender_bot_id
LEFT JOIN messages q ON q.chat_id = m.chat_id AND q.id = m.reply
LEFT JOIN users qu ON qu.id = q.sender_user_id
LEFT JOIN bots qb ON qb.id = q.sender_bot_id
WHERE (viewer.cleared_at IS NULL OR m.created_at > viewer.cleared_at) AND m.chat_id = $1 AND ($2::uuid IS NULL OR
      COALESCE((m.created_at,m.id) < (SELECT created_at,id FROM messages WHERE chat_id=$1 AND id=$2), m.id<$2))
  AND ($3::uuid IS NULL OR m.id = $3)
ORDER BY m.created_at DESC, m.id DESC
LIMIT $4
