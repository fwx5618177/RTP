ALTER TABLE recordings
    ADD COLUMN writer_epoch bigint NOT NULL DEFAULT 0 CHECK (writer_epoch >= 0),
    ADD COLUMN witnesses bigint[] NOT NULL DEFAULT '{}';

CREATE INDEX recordings_watchdog ON recordings(updated_at)
    WHERE state IN ('running','stopping');
