-- Only rooms whose standby confirmed the full reservation reach this step.
WITH moved AS (
    UPDATE room_media m SET address=q.target, generation=m.generation+1, moved_at=clock_timestamp()
    FROM jsonb_to_recordset($1) AS q(room integer,member bigint,generation bigint,target text)
    JOIN participants p ON p.member=q.member AND p.room=q.room
    WHERE m.room=q.room AND m.generation=q.generation AND m.address<>q.target
      AND p.node=$2 AND p.kind<>'reserved' AND p.expires_at>clock_timestamp()
    RETURNING m.room,m.generation,m.address
)
SELECT room,pg_notify('rtp_events',json_build_object(
    'type','media_route','room',room,'generation',generation,'address',address
)::text) FROM moved;
