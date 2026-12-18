-- Old gateways use only the time lease. Never infer that a pre-upgrade
-- process died merely because it did not acquire a session lock.
ALTER TABLE sip_nodes ADD COLUMN guarded boolean NOT NULL DEFAULT false;
