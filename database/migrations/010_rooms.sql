CREATE TABLE IF NOT EXISTS rooms (
    id INTEGER PRIMARY KEY CHECK (id BETWEEN 1 AND 65535),
    name TEXT NOT NULL,
    creator TEXT NOT NULL,
    capacity INTEGER NOT NULL CHECK (capacity BETWEEN 1 AND 100),
    persistent BOOLEAN NOT NULL DEFAULT TRUE,
    uuid TEXT UNIQUE NOT NULL DEFAULT gen_random_uuid()::text,
    config JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at TEXT NOT NULL DEFAULT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS'),
    updated_at TEXT NOT NULL DEFAULT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS')
);
CREATE UNIQUE INDEX IF NOT EXISTS rooms_name_ci ON rooms(lower(name)) WHERE persistent;

CREATE TABLE IF NOT EXISTS participants (
    member BIGINT PRIMARY KEY,
    room INTEGER NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL,
    display TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('reserved','webrtc','sip')),
    owner BIGINT REFERENCES users(id) ON DELETE CASCADE,
    muted BOOLEAN NOT NULL DEFAULT FALSE,
    node TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    frames BIGINT NOT NULL DEFAULT 0,
    drops BIGINT NOT NULL DEFAULT 0,
    UNIQUE (room, user_id)
);
CREATE INDEX IF NOT EXISTS participant_expiry ON participants(expires_at);
CREATE OR REPLACE VIEW room_directory AS
SELECT r.*, count(p.member) AS participants
FROM rooms r LEFT JOIN participants p ON p.room = r.id AND p.expires_at > now()
GROUP BY r.id HAVING r.persistent OR count(p.member) > 0;

-- Only committed changes reach clients. Lease renewals do not produce events.
CREATE OR REPLACE FUNCTION notify_participant() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_notify('rtp_events', json_build_object(
        'type', CASE TG_OP WHEN 'INSERT' THEN 'joined' WHEN 'DELETE' THEN 'left' ELSE 'configured' END,
        'roomId', coalesce(NEW.room, OLD.room)::text,
        'id', coalesce(NEW.member, OLD.member)::text,
        'muted', coalesce(NEW.muted, OLD.muted))::text);
    RETURN NULL;
END;
$$;
CREATE OR REPLACE TRIGGER participant_changed AFTER INSERT OR DELETE OR UPDATE OF muted
ON participants FOR EACH ROW EXECUTE FUNCTION notify_participant();

CREATE TABLE IF NOT EXISTS ws_tickets (
    hash TEXT PRIMARY KEY,
    session_hash TEXT,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX IF NOT EXISTS ticket_expiry ON ws_tickets(expires_at);
