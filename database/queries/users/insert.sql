INSERT INTO users (
    uuid, username, email, password_hash, first_name, last_name, phone, is_active
) VALUES (
    $1, $2, $3, $4, $5, $6, $7, $8
)
RETURNING id, uuid, username, email, first_name, last_name, phone, is_active,
          roles, created_at, updated_at, last_login_at;
