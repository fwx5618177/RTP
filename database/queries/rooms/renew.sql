UPDATE participants AS p SET expires_at=now()+interval '10 seconds',
    frames=v.frames, drops=v.drops, level_at=now(),
    audio_level=CASE WHEN p.muted THEN 0 ELSE COALESCE(v.level, 0) END
FROM jsonb_to_recordset($1::jsonb) AS v(member bigint, frames bigint, drops bigint, level integer)
WHERE p.member=v.member AND p.node=$2 AND p.expires_at>now()
RETURNING p.member,p.muted,(SELECT generation FROM room_media WHERE room=p.room);
