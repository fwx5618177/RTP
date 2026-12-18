SELECT d.member, p.room, d.checkpoint, EXISTS (
    SELECT 1 FROM sip_nodes n WHERE n.node=p.node AND n.expires_at>clock_timestamp()
) AS owner_alive
FROM sip_dialogs d JOIN participants p ON p.member=d.member
WHERE d.call_id=$1 AND p.kind='sip' AND p.expires_at>clock_timestamp();
