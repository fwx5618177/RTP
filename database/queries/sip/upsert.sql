-- A surviving checkpoint still owns the call id during the recovery window.
INSERT INTO sip_routes(kind,id,node,expires_at,details)
SELECT $1,$2,$3,now()+$4::integer*interval '1 second',$5
WHERE EXISTS (SELECT 1 FROM sip_nodes WHERE node=$3 AND expires_at>clock_timestamp())
  AND ($1='extension' OR NOT EXISTS (
    SELECT 1 FROM sip_dialogs d JOIN participants p ON p.member=d.member
    WHERE d.call_id=$2 AND p.node<>$3 AND p.expires_at>clock_timestamp()
  ))
ON CONFLICT (kind,id) DO UPDATE SET node=excluded.node,
    expires_at=excluded.expires_at,details=excluded.details
WHERE sip_routes.kind='extension' OR sip_routes.node=excluded.node
   OR NOT EXISTS (SELECT 1 FROM sip_nodes WHERE node=sip_routes.node AND expires_at>clock_timestamp());
