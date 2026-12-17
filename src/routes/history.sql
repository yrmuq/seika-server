-- Only count intervals when at least two people were connected.
WITH events AS (
    SELECT connected_at AS t, 1 AS delta FROM call_connections WHERE call_id=$1
    UNION ALL
    SELECT disconnected_at, -1 FROM call_connections WHERE call_id=$1 AND disconnected_at IS NOT NULL
), spans AS (
    SELECT t, lead(t) OVER (ORDER BY t) AS until,
           sum(sum(delta)) OVER (ORDER BY t) AS participants
    FROM events GROUP BY t
), talking AS (
    SELECT min(t) AS answered, sum(until-t) AS duration FROM spans
    WHERE participants>=2 AND until>t
)
INSERT INTO messages(id, chat_id, call_history)
SELECT $2, c.chat_id, jsonb_build_object(
    'call_id',c.id, 'started_at',c.started_at, 'initiator',c.started_by,
    'name',coalesce(u.display_name,''), 'answered', talking.answered IS NOT NULL,
    'wait_seconds',greatest(0,floor(extract(epoch FROM (coalesce(talking.answered,c.ended_at)-c.started_at))))::bigint,
    'talk_seconds',coalesce(floor(extract(epoch FROM talking.duration)),0)::bigint,
    'total_seconds',greatest(0,floor(extract(epoch FROM (c.ended_at-c.started_at))))::bigint)
FROM calls c CROSS JOIN talking LEFT JOIN users u ON u.id=c.started_by
WHERE c.id=$1 RETURNING to_jsonb(messages.*)
