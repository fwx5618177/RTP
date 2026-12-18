-- A hint only. A fresh directory scan still verifies the registration,
-- takes the exclusive lock and rechecks ownership before moving a seat.
SELECT EXISTS (
    SELECT FROM unnest($1::text[]) AS owner(node)
    WHERE pg_try_advisory_xact_lock_shared(hashtextextended(owner.node, 8291901))
);
