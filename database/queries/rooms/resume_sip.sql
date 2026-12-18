-- Run under the room lock. Recheck the owner and snapshot in case a renewal
-- or another recovery committed between the initial read and this transaction.
DELETE FROM participants p USING sip_dialogs d
WHERE p.room=$1 AND p.member=$2 AND p.member=d.member AND p.kind='sip'
  AND d.call_id=$3 AND d.checkpoint=$4 AND p.expires_at>clock_timestamp()
  AND NOT EXISTS (
      SELECT 1 FROM sip_nodes n WHERE n.node=p.node AND n.expires_at>clock_timestamp()
  )
RETURNING p.user_id, p.display, p.muted;
