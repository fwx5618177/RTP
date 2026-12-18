-- Recheck the verified credentials under the same row lock used by updates.
WITH verified AS (
    UPDATE users
    SET last_login_at = to_char(statement_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')
    WHERE id = $1 AND lower(username) = lower($2) AND password_hash = $3 AND is_active
    RETURNING id
)
INSERT INTO sessions (user_id, token_hash, expires_at)
SELECT id, $4, clock_timestamp() + INTERVAL '1 hour' FROM verified
ON CONFLICT (user_id) DO UPDATE
SET token_hash = EXCLUDED.token_hash, expires_at = EXCLUDED.expires_at;
