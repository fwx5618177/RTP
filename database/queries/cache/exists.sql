SELECT EXISTS (
    SELECT FROM cache
    WHERE key = $1 AND (expires_at IS NULL OR expires_at > statement_timestamp())
);
