-- A competing gateway may already be promoting some of these rooms.
-- Let its post-commit notification win without blocking the other rooms.
SELECT id FROM rooms WHERE id=ANY($1::integer[])
ORDER BY id FOR UPDATE SKIP LOCKED;
