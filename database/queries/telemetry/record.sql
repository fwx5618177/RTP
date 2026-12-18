-- One atomic batch. Multiple state transitions on a call are common when
-- signaling completes faster than a database round trip.
WITH changes AS (
    SELECT j->>'sessionId' AS sid, j, n,
           to_timestamp((j->>'startedMs')::double precision / 1000) AS started,
           (j->>'durationMs')::bigint AS elapsed
      FROM jsonb_array_elements($1::jsonb) WITH ORDINALITY AS t(j, n)
), saved AS (
    INSERT INTO telemetry_calls
        (session_id, call_id, room_id, node_id, instance, protocol, direction,
         started_at, updated_at, duration_ms, state, reason, packets)
    SELECT DISTINCT ON (sid)
           sid, j->>'callId', (j->>'roomId')::integer, j->>'nodeId', $2,
           j->>'protocol', j->>'direction', started, started + elapsed * interval '1 ms',
           elapsed, j->>'state', j->>'reason', j->'packets'
      FROM changes ORDER BY sid, n DESC
    ON CONFLICT (session_id) DO UPDATE SET
        updated_at = excluded.updated_at, duration_ms = excluded.duration_ms,
        state = excluded.state, reason = excluded.reason, packets = excluded.packets
    RETURNING session_id
)
INSERT INTO telemetry_events
    (session_id, happened_at, duration_ms, event, reason, packets, quality, issues)
SELECT sid, started + elapsed * interval '1 ms', elapsed, j->>'event', j->>'reason',
       j->'packets', nullif(j->'quality', 'null'::jsonb), j->'issues'
  FROM changes JOIN saved ON saved.session_id = changes.sid ORDER BY n
