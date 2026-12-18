INSERT INTO ws_tickets(hash,session_hash,expires_at) VALUES($1,$2,now()+interval '30 seconds');
