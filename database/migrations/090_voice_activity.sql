-- PCM RMS (0 denotes inactive). Expire levels separately from the seat lease.
ALTER TABLE participants ADD COLUMN audio_level integer NOT NULL DEFAULT 0
    CHECK (audio_level BETWEEN 0 AND 32768);
ALTER TABLE participants ADD COLUMN level_at timestamptz;
