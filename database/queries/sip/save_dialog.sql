INSERT INTO sip_dialogs(call_id,member,checkpoint)
SELECT $1,p.member,$3 FROM participants p
WHERE p.member=$2 AND p.node=$4 AND p.kind='sip' AND p.expires_at>clock_timestamp()
  AND EXISTS (SELECT 1 FROM sip_nodes WHERE node=$4 AND expires_at>clock_timestamp())
ON CONFLICT(call_id) DO UPDATE SET checkpoint=excluded.checkpoint
WHERE sip_dialogs.member=excluded.member;
