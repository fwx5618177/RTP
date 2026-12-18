INSERT INTO rooms (id, name, creator, capacity, persistent, uuid, config, created_at, updated_at)
VALUES ($1, $2, $3, $4, TRUE, $5, $6,
    coalesce($7, to_char(now() AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS')),
    coalesce($8, to_char(now() AT TIME ZONE 'UTC','YYYY-MM-DD HH24:MI:SS')));
