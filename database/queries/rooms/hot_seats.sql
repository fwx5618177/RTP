-- Read a new snapshot after locking to include the last admitted seats.
SELECT q.room, (SELECT count(*) FROM participants live
                WHERE live.room=q.room AND live.kind<>'reserved' AND live.expires_at>now())
FROM jsonb_to_recordset($1) AS q(room integer,member bigint,generation bigint,target text)
JOIN room_media m ON m.room=q.room AND m.generation=q.generation AND m.address<>q.target
JOIN participants p ON p.member=q.member AND p.room=q.room
WHERE p.node=$2 AND p.kind<>'reserved' AND p.expires_at>now();
