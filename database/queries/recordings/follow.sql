-- A room number alone can be reused. Require the same incarnation and a
-- continuously leased participant from the preceding authorized snapshot.
WITH active AS (
    SELECT rec.id,rec.generation,m.generation AS current_generation,m.address
    FROM recordings rec JOIN rooms r ON r.id=rec.room AND r.uuid=rec.room_uuid
    JOIN room_media m ON m.room=r.id
    WHERE rec.id=$1 AND rec.writer_epoch=$3 AND rec.state='running' AND rec.updated_at>now()-interval '5 seconds'
      AND EXISTS (SELECT FROM participants p WHERE p.room=r.id AND p.member=ANY($2::bigint[])
                  AND p.kind<>'reserved' AND p.expires_at>now())
), moved AS (
    UPDATE recordings rec SET generation=a.current_generation,updated_at=now()
    FROM active a WHERE rec.id=a.id AND rec.writer_epoch=$3 AND rec.state='running' AND rec.generation=a.generation
      AND a.current_generation>a.generation
    RETURNING a.address
)
SELECT (SELECT address FROM moved) FROM active;
