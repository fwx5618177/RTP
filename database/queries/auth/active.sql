SELECT token_hash FROM sessions WHERE token_hash=ANY($1) AND expires_at>now();
