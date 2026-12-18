UPDATE participants SET muted=$4, audio_level=0
WHERE room=$1 AND expires_at>now()
  AND (user_id=$2 OR (member=$3 AND kind='webrtc'))
  AND ($5::bigint IS NULL OR owner=$5)
RETURNING member, room, user_id, display, kind, muted, frames, drops, audio_level;
