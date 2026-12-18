-- An unclean exit has no final event. Close the call at its last observation
-- rather than counting the entire period of downtime as media.
WITH expired AS (
    UPDATE telemetry_calls SET state = 'failed',
           reason = CASE WHEN instance = $1 THEN 'shutdown' ELSE 'heartbeat_timeout' END
     WHERE state NOT IN ('failed', 'completed')
       AND (instance = $1 OR updated_at < now() - interval '3 minutes')
    RETURNING session_id, updated_at, duration_ms, reason, packets
)
INSERT INTO telemetry_events (session_id, happened_at, duration_ms, event, reason, packets, issues)
SELECT session_id, updated_at, duration_ms, 'failed', reason, packets, '[]' FROM expired
