-- Only count intervals when at least two people were connected.
WITH timing AS (
    SELECT *, coalesce(ended_at, statement_timestamp()) AS measured FROM calls WHERE id=$1
), events AS (
    SELECT connected_at AS t, 1 AS delta FROM call_connections WHERE call_id=$1
    UNION ALL
    SELECT disconnected_at, -1 FROM call_connections WHERE call_id=$1 AND disconnected_at IS NOT NULL
), spans AS (
    SELECT t, lead(t,1,(SELECT measured FROM timing)) OVER (ORDER BY t) AS until,
           sum(sum(delta)) OVER (ORDER BY t) AS participants
    FROM events GROUP BY t
), talking AS (
    SELECT min(t) AS answered, sum(until-t) AS duration FROM spans
    WHERE participants>=2 AND until>t
)
INSERT INTO messages(id, chat_id, created_at, updated_at, call_history)
SELECT c.id, c.chat_id, c.started_at, statement_timestamp(), jsonb_build_object(
    'active',c.active, 'measured_at',c.measured,
    'talking',c.active AND (SELECT count(*) FROM call_connections WHERE call_id=$1 AND disconnected_at IS NULL)>=2,
    'call_id',c.id, 'started_at',c.started_at, 'initiator',c.started_by,
    'name',coalesce(u.display_name,''), 'answered', talking.answered IS NOT NULL,
    'wait_seconds',greatest(0,floor(extract(epoch FROM (coalesce(talking.answered,c.measured)-c.started_at))))::bigint,
    'talk_seconds',coalesce(floor(extract(epoch FROM talking.duration)),0)::bigint,
    'total_seconds',greatest(0,floor(extract(epoch FROM (c.measured-c.started_at))))::bigint)
FROM timing c CROSS JOIN talking LEFT JOIN users u ON u.id=c.started_by
WHERE c.id=$1
ON CONFLICT (id) DO UPDATE SET call_history=excluded.call_history, updated_at=excluded.updated_at
WHERE messages.chat_id=excluded.chat_id AND messages.call_history->>'call_id'=excluded.id::text
RETURNING to_jsonb(messages.*)
