-- Bind the recording to this room incarnation and active mixer generation.
INSERT INTO recordings (id,room,room_uuid,generation,state,witnesses)
SELECT $1,r.id,r.uuid,m.generation,'running',live.members
FROM rooms r JOIN room_media m ON m.room=r.id
CROSS JOIN LATERAL (
    SELECT array_agg(member) AS members FROM participants
    WHERE room=r.id AND kind<>'reserved' AND expires_at>now()
) live
WHERE r.id=$2 AND live.members IS NOT NULL
ON CONFLICT DO NOTHING
RETURNING (SELECT address FROM room_media WHERE room=$2);
