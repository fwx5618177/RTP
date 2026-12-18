SELECT jsonb_build_object(
    'id', e.id, 'acknowledgedAt', e.acknowledged_at, 'timestamp', e.happened_at, 'nodeId', c.node_id, 'sessionId', c.session_id,
    'callId', c.call_id, 'roomId', c.room_id::text, 'quality', e.quality, 'issues', e.issues
) FROM telemetry_events e JOIN telemetry_calls c USING (session_id)
 WHERE e.issues <> '[]'::jsonb AND ($1::text IS NULL OR c.call_id = $1)
 ORDER BY e.id DESC LIMIT $2 OFFSET $3
