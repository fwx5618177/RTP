CREATE TABLE recordings (
    id text PRIMARY KEY CHECK (id ~ '^[0-9a-f]{32}$'),
    room integer NOT NULL,
    room_uuid text NOT NULL,
    generation bigint NOT NULL,
    state text NOT NULL CHECK (state IN ('running','stopping','ready','failed')),
    started_at timestamptz NOT NULL DEFAULT now(),
    updated_at timestamptz NOT NULL DEFAULT now(),
    files jsonb NOT NULL DEFAULT '[]',
    dropped bigint NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX recording_room ON recordings(room) WHERE state IN ('running','stopping');
CREATE INDEX recording_time ON recordings(started_at DESC);
