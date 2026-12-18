-- Deliver only after commit. Heartbeats repair missed notifications.
WITH assigned AS (
    INSERT INTO room_media(room,address) VALUES ($1,$2)
    ON CONFLICT (room) DO UPDATE SET address=excluded.address,
        generation=room_media.generation+1, moved_at=clock_timestamp()
    RETURNING room,generation,address
)
SELECT generation, CASE WHEN generation>1 THEN pg_notify('rtp_events',
    json_build_object('type','media_route','room',room,'generation',generation,'address',address,'token',$3::text)::text)
END FROM assigned;
