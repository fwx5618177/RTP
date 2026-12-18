-- Share the allocator guard across explicit room numbers. A concurrent
-- automatic number allocation needs the exclusive side of the first lock.
SELECT pg_advisory_xact_lock_shared(1381257216, 2),
       pg_advisory_xact_lock(1381257217, $1::integer);
