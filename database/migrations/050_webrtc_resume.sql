-- Only a digest of the one-use browser credential is persisted. Older rows
-- remain usable and expire normally during a rolling gateway upgrade.
ALTER TABLE participants ADD COLUMN resume_hash TEXT
    CHECK (resume_hash IS NULL OR (kind='webrtc' AND resume_hash ~ '^[0-9a-f]{64}$'));
