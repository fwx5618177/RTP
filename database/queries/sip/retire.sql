-- A session lock survives a slow heartbeat. A dead process releases it on
-- disconnect. Only probe owners relevant to this registration or re-INVITE.
WITH candidates AS MATERIALIZED (
    SELECT DISTINCT p.node
    FROM sip_dialogs d JOIN participants p ON p.member=d.member
    WHERE p.node<>$1 AND p.expires_at>clock_timestamp()
      AND CASE WHEN $2::text IS NOT NULL THEN d.call_id=$2
          ELSE EXISTS (
              SELECT 1 FROM active_routes r
              WHERE r.kind='extension' AND r.node=$1
                AND r.id=d.checkpoint->'target'->>'extension'
          ) END
), retired AS (
    DELETE FROM sip_nodes s USING candidates c
    WHERE s.node=c.node AND s.guarded
      AND pg_try_advisory_xact_lock(hashtextextended(c.node, 8291901))
    RETURNING s.node
)
-- The outer query sees the snapshot from before the DELETE. Exclude
-- retired nodes explicitly and never watch lease-only owners.
SELECT c.node FROM candidates c JOIN sip_nodes s ON s.node=c.node
WHERE $2::text IS NULL AND s.guarded AND s.expires_at>clock_timestamp()
  AND NOT EXISTS (SELECT 1 FROM retired r WHERE r.node=c.node);
