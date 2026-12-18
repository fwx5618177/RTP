-- The room lock serializes competing claims. The old member and its proof
-- disappear only if the new media connection and row both commit.
DELETE FROM participants
WHERE room=$1 AND kind='webrtc' AND resume_hash=$2
  AND owner IS NOT DISTINCT FROM $3::bigint
  AND expires_at>clock_timestamp()
RETURNING user_id, display, muted;
