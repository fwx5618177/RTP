-- Serialize route selection with joins and leaves. Never revive stale members.
SELECT p.muted FROM rooms r JOIN participants p ON p.room=r.id
WHERE r.id=$1 AND p.member=$2 AND p.node=$3 AND p.expires_at>now()
FOR UPDATE OF r;
