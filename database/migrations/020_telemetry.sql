-- SIP Call-IDs may be reused, including by another bridge. A session identifies
-- a single attempt. History survives room deletion, restarts and node changes.
CREATE TABLE IF NOT EXISTS telemetry_calls (
    session_id text PRIMARY KEY,
    call_id text NOT NULL,
    room_id integer NOT NULL,
    node_id text NOT NULL,
    instance text NOT NULL,
    protocol text NOT NULL,
    direction text NOT NULL,
    started_at timestamptz NOT NULL,
    updated_at timestamptz NOT NULL,
    duration_ms bigint NOT NULL,
    state text NOT NULL,
    reason text,
    packets jsonb NOT NULL
);
CREATE INDEX IF NOT EXISTS telemetry_by_call ON telemetry_calls (call_id, started_at DESC);
CREATE INDEX IF NOT EXISTS telemetry_by_start ON telemetry_calls (started_at DESC);
CREATE INDEX IF NOT EXISTS telemetry_by_update ON telemetry_calls (updated_at);

CREATE TABLE IF NOT EXISTS telemetry_events (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    session_id text NOT NULL REFERENCES telemetry_calls ON DELETE CASCADE,
    happened_at timestamptz NOT NULL,
    duration_ms bigint NOT NULL,
    event text NOT NULL,
    reason text,
    packets jsonb NOT NULL,
    quality jsonb,
    issues jsonb NOT NULL
);
CREATE INDEX IF NOT EXISTS telemetry_history ON telemetry_events (session_id, id DESC);
CREATE INDEX IF NOT EXISTS telemetry_latest_quality ON telemetry_events (session_id, id DESC)
    WHERE quality IS NOT NULL;
CREATE INDEX IF NOT EXISTS telemetry_alerts ON telemetry_events (id DESC)
    WHERE issues <> '[]'::jsonb;

CREATE OR REPLACE VIEW telemetry_summary AS
    SELECT c.session_id AS "sessionId", c.call_id AS "callId", c.room_id::text AS "roomId",
           c.node_id AS "nodeId", c.protocol, c.direction, c.state, c.reason,
           c.state NOT IN ('completed', 'failed') AS active,
           c.started_at AS "startedAt", c.updated_at AS "lastUpdate",
           c.duration_ms AS "durationMs", c.packets, q.quality,
           coalesce(q.issues, '[]'::jsonb) AS issues, q.happened_at AS "sampledAt"
      FROM telemetry_calls c
      LEFT JOIN LATERAL (
        SELECT quality, issues, happened_at FROM telemetry_events
         WHERE session_id = c.session_id AND quality IS NOT NULL ORDER BY id DESC LIMIT 1
      ) q ON true;
