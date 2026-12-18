ALTER TABLE room_media ADD COLUMN moved_at TIMESTAMPTZ NOT NULL DEFAULT '-infinity';
CREATE INDEX room_media_by_node ON room_media(address, moved_at);
