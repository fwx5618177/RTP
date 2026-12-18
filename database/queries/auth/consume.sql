DELETE FROM ws_tickets WHERE hash=$1 AND expires_at>now() RETURNING session_hash;
