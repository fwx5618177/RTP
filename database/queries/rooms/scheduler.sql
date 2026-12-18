-- One transaction across all gateways may plan a live move at a time.
SELECT pg_try_advisory_xact_lock(8291902, 1);
