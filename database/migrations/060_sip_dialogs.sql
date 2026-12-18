-- A checkpoint lives exactly as long as its media seat. It contains only
-- identity/key digests and dialog counters, never SDP or usable SRTP keys.
CREATE TABLE sip_dialogs (
    call_id TEXT PRIMARY KEY,
    member BIGINT NOT NULL UNIQUE REFERENCES participants(member) ON DELETE CASCADE,
    checkpoint JSONB NOT NULL
);
