-- Bound maintenance work per write, even after a long period of inactivity.
DELETE FROM cache WHERE key IN (
    SELECT key FROM cache WHERE expires_at <= statement_timestamp()
    ORDER BY expires_at LIMIT 256 FOR UPDATE SKIP LOCKED
);
