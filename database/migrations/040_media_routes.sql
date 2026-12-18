-- One authoritative media node per room. A new generation signals live
-- members on other gateways to reconnect while keeping their SIP/ICE state.
CREATE TABLE IF NOT EXISTS room_media (
    room INTEGER PRIMARY KEY REFERENCES rooms(id) ON DELETE CASCADE,
    address TEXT NOT NULL,
    generation BIGINT NOT NULL DEFAULT 1
);
