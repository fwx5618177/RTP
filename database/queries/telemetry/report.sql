WITH calls AS (
    SELECT count(*) AS total,
           count(*) FILTER (WHERE state = 'failed') AS failed,
           count(*) FILTER (WHERE state = 'completed') AS completed,
           coalesce(sum(duration_ms), 0) AS duration
      FROM telemetry_calls
), alerts AS (
    SELECT count(*) FILTER (WHERE issues @> '[{"type":"packet_loss"}]') AS loss,
           count(*) FILTER (WHERE issues @> '[{"type":"jitter"}]') AS jitter,
           count(*) FILTER (WHERE issues @> '[{"type":"rtt"}]') AS rtt,
           count(*) FILTER (WHERE issues @> '[{"type":"mos"}]') AS mos
      FROM telemetry_events WHERE issues <> '[]'::jsonb
)
SELECT jsonb_build_object(
    'timestamp', now(), 'totalCalls', total, 'activeCalls', total - failed - completed,
    'failedCalls', failed, 'completedCalls', completed,
    'successRate', coalesce(round(100.0 * completed / nullif(failed + completed, 0), 2), 0),
    'totalDuration', round(duration / 1000.0, 2),
    'avgDuration', coalesce(round(duration / (1000.0 * nullif(total, 0)), 2), 0),
    'qualityIssues', jsonb_build_object('packetLoss', loss, 'jitter', jitter, 'rtt', rtt, 'mos', mos)
) FROM calls, alerts
