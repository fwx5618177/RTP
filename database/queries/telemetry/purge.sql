DELETE FROM telemetry_calls
 WHERE state IN ('completed', 'failed') AND updated_at < now() - $1::int * interval '1 day'
