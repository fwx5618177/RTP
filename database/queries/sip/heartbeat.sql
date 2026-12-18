WITH expired AS (DELETE FROM sip_nodes WHERE node<>$1 AND expires_at<=now()),
     stale AS (DELETE FROM sip_routes WHERE node=$1 AND expires_at<=now())
UPDATE sip_nodes SET expires_at=clock_timestamp()+interval '5 seconds'
WHERE node=$1 AND expires_at>clock_timestamp();
