INSERT INTO cache (key, value, expires_at)
VALUES ($1, $2::json, statement_timestamp() + $3::bigint * INTERVAL '1 second')
ON CONFLICT (key) DO UPDATE
SET value = EXCLUDED.value, expires_at = EXCLUDED.expires_at;
