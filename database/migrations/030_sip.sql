-- Registrations and dialogs are owned by the gateway holding their UDP socket.
CREATE TABLE IF NOT EXISTS sip_nodes (
    node TEXT PRIMARY KEY,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE IF NOT EXISTS sip_routes (
    kind TEXT NOT NULL CHECK (kind IN ('extension','call')),
    id TEXT NOT NULL,
    node TEXT NOT NULL REFERENCES sip_nodes(node) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ,
    details JSONB,
    PRIMARY KEY(kind,id)
);
CREATE INDEX IF NOT EXISTS sip_routes_node ON sip_routes(node);
CREATE OR REPLACE VIEW active_routes AS
SELECT r.* FROM sip_routes r JOIN sip_nodes n ON n.node=r.node
WHERE n.expires_at>now() AND (r.expires_at IS NULL OR r.expires_at>now());
