-- Authorization can change while a recovering writer opens the tap.
-- A disjoint roster ends this recording before its first new frame.
WITH live AS (
    SELECT a.id,ARRAY(SELECT p.member FROM participants p
        WHERE p.room=a.room AND p.kind<>'reserved' AND p.expires_at>now()) AS ids
    FROM recordings a JOIN rooms r ON r.id=a.room AND r.uuid=a.room_uuid
    JOIN room_media m ON m.room=r.id AND m.generation=a.generation
    WHERE a.id=$1
)
UPDATE recordings rec SET updated_at=now(),
    witnesses=CASE WHEN rec.witnesses && live.ids THEN live.ids ELSE '{}'::bigint[] END
FROM live
WHERE rec.id=live.id AND rec.writer_epoch=$2 AND state='running'
  AND updated_at > now()-interval '5 seconds'
RETURNING witnesses;
