WITH selected AS (
    SELECT * FROM telemetry_summary WHERE "sessionId" = $1 OR "callId" = $1
    ORDER BY ("sessionId" = $1) DESC, "startedAt" DESC LIMIT 1
)
SELECT to_jsonb(c) || jsonb_build_object(
    'averages', (
        SELECT jsonb_build_object(
            'packetLoss', avg((quality->>'packetLoss')::double precision),
            'jitter', avg((quality->>'jitter')::double precision),
            'rtt', avg((quality->>'rtt')::double precision),
            'mos', avg((quality->>'mos')::double precision), 'samples', count(*)
        )
          FROM telemetry_events WHERE session_id = c."sessionId" AND quality IS NOT NULL
    ),
    'history', (
        SELECT coalesce(jsonb_agg(to_jsonb(h) ORDER BY id DESC), '[]') FROM (
            SELECT id, happened_at AS "timestamp", event, reason, duration_ms AS "durationMs",
                   packets, quality, issues FROM telemetry_events
             WHERE session_id = c."sessionId" ORDER BY id DESC LIMIT $2 OFFSET $3
        ) h
    )
) FROM selected c
