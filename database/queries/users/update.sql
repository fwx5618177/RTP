UPDATE users
SET username      = coalesce($2, username),
    email         = coalesce($3, email),
    password_hash = coalesce($4, password_hash),
    first_name    = coalesce($5, first_name),
    last_name     = coalesce($6, last_name),
    phone         = coalesce($7, phone),
    is_active     = coalesce($8, is_active),
    updated_at    = DEFAULT
WHERE id = $1
RETURNING id, uuid, username, email, first_name, last_name, phone, is_active,
          roles, created_at, updated_at, last_login_at;
