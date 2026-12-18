-- Only the automatic free-number search needs an exclusive allocator lock.
SELECT pg_advisory_xact_lock(1381257216, 2);
