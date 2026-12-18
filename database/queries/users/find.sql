SELECT id, uuid, username, email, first_name, last_name, phone, is_active,
       roles, created_at, updated_at, last_login_at
FROM users
WHERE id = $1;
