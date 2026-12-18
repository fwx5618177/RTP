-- Imported accounts must have their password reset before their first login.
INSERT INTO users (
    id, uuid, username, email, password_hash, first_name, last_name, phone,
    is_active, roles, created_at, updated_at, last_login_at
) VALUES (
    $1, $2, $3, $4, '!', $5, $6, $7, $8, $9,
    coalesce($10, to_char(statement_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    coalesce($11, to_char(statement_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')),
    $12
);
