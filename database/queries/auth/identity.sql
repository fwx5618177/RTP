SELECT user_id FROM sessions WHERE token_hash=$1 AND expires_at>now();
