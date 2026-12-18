SELECT id, password_hash FROM users
WHERE lower(username) = lower($1) AND is_active;
