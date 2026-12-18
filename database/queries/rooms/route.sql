-- A drained room can adopt a new route. On failover use the full count,
-- including members that have not detected the transport error yet.
SELECT m.address,m.generation,count(*),m.moved_at>now()-interval '5 seconds'
FROM room_media m JOIN participants p ON p.room=m.room
WHERE m.room=$1 AND p.kind<>'reserved' AND p.expires_at>now()
GROUP BY m.address,m.generation,m.moved_at;
