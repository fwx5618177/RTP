-- Executed with the shared writer lock held. Stop can only lead to
-- finalizing existing data. Never reopen a tap on a reused room number.
WITH eligible AS (
    SELECT rec.id,rec.state,m.address,m.generation
    FROM recordings rec
    LEFT JOIN rooms r ON r.id=rec.room AND r.uuid=rec.room_uuid
    LEFT JOIN room_media m ON m.room=r.id AND m.generation>=rec.generation
    WHERE rec.id=$1 AND rec.writer_epoch=$2
      AND (rec.state='stopping' OR
           (rec.state='running' AND m.address IS NOT NULL
            AND rec.started_at>now()-interval '4 hours'
            AND EXISTS (SELECT FROM participants p WHERE p.room=r.id
                        AND p.member=ANY(rec.witnesses)
                        AND p.kind<>'reserved' AND p.expires_at>now())))
)
UPDATE recordings rec SET writer_epoch=rec.writer_epoch+1,updated_at=clock_timestamp(),
    generation=COALESCE(e.generation,rec.generation)
FROM eligible e
WHERE rec.id=e.id AND rec.state=e.state AND rec.writer_epoch=$2
  AND rec.updated_at < now()-interval '1200 milliseconds'
  AND rec.updated_at > now()-interval '10 seconds'
RETURNING CASE WHEN rec.state='running' THEN e.address END,
          GREATEST(0,round(extract(epoch FROM clock_timestamp()-rec.started_at)*50))::bigint;
