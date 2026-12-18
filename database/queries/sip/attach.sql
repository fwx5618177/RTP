-- Run on the dedicated heartbeat session, never a pooled transaction.
INSERT INTO sip_nodes(node,expires_at,guarded)
SELECT $1,clock_timestamp()+interval '5 seconds',true
WHERE pg_try_advisory_lock(hashtextextended($1, 8291901));
