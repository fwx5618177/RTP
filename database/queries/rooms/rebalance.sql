-- The first destination may be too small for the smallest eligible room.
-- Consider all ranked choices under one scheduler lock and skip busy rooms.
WITH plans AS (
    SELECT value->>'origin' AS origin, value->>'destination' AS destination,
           (value->>'seats')::bigint AS seats, (value->>'draining')::boolean AS draining,
           ordinality AS priority
    FROM jsonb_array_elements($1) WITH ORDINALITY
)
SELECT r.id, plan.origin, plan.destination, plan.seats
FROM plans plan JOIN room_media m ON m.address=plan.origin
JOIN rooms r ON r.id=m.room
CROSS JOIN LATERAL (
    SELECT count(*) AS seats FROM participants p
    WHERE p.room=r.id AND p.kind<>'reserved' AND p.expires_at>now()
) members
WHERE (plan.draining OR m.moved_at<now()-interval '60 seconds')
  AND NOT EXISTS (SELECT FROM recordings WHERE room=r.id AND state IN ('running','stopping'))
  AND NOT EXISTS (SELECT FROM media_drain WHERE address=plan.destination)
  AND plan.draining=EXISTS (SELECT FROM media_drain WHERE address=plan.origin)
  AND (plan.draining OR NOT EXISTS (
      SELECT 1 FROM room_media recent WHERE recent.address=plan.destination
        AND recent.moved_at>now()-make_interval(secs => $2)
  ))
  AND members.seats BETWEEN 1 AND plan.seats
ORDER BY plan.priority, members.seats DESC, r.id
LIMIT 1 FOR UPDATE OF r SKIP LOCKED;
