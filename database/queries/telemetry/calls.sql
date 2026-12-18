SELECT to_jsonb(c) FROM telemetry_summary c
 WHERE ($1::boolean IS NULL OR active = $1)
   AND ($2::text IS NULL OR "callId" = $2)
 ORDER BY "startedAt" DESC, "sessionId" LIMIT $3 OFFSET $4
