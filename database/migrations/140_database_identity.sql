-- A physical standby inherits the identity in WAL. Independently migrated
-- databases have different identities even when their schemas match.
CREATE TABLE rtp_cluster_identity (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    id uuid NOT NULL DEFAULT gen_random_uuid()
);
INSERT INTO rtp_cluster_identity DEFAULT VALUES;
