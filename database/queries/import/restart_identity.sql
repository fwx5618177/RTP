-- Explicit IDs bypass the identity sequence. RESTART is transactional.
DO $$
DECLARE
    next_id BIGINT;
BEGIN
    SELECT max(id) + 1 INTO next_id FROM users;
    IF next_id IS NOT NULL THEN
        EXECUTE format('ALTER TABLE users ALTER COLUMN id RESTART WITH %s', next_id);
    END IF;
END;
$$;
