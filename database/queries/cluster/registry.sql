SELECT ARRAY(SELECT address FROM media_drain),
       ARRAY(SELECT DISTINCT m.address FROM room_media m
             WHERE EXISTS (SELECT FROM participants p WHERE p.room=m.room
                           AND p.kind<>'reserved' AND expires_at>now()));
