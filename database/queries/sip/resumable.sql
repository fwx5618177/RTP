-- Only the gateway currently serving this registered extension may offer
-- recovery. The transaction that moves the seat checks the old owner again.
SELECT d.call_id, d.member, p.room, d.checkpoint
FROM sip_dialogs d
JOIN participants p ON p.member=d.member
JOIN active_routes r ON r.kind='extension' AND r.id=d.checkpoint->'target'->>'extension'
WHERE r.node=$1 AND p.kind='sip' AND p.node<>$1 AND p.expires_at>clock_timestamp()
AND NOT EXISTS (
    SELECT 1 FROM sip_nodes s WHERE s.node=p.node AND s.expires_at>clock_timestamp()
)
ORDER BY p.expires_at LIMIT 256;
