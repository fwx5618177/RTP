UPDATE telemetry_events SET acknowledged_at=COALESCE(acknowledged_at,now())
WHERE id=$1 AND issues<>'[]'::jsonb;
