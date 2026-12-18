-- Older gateways forward unknown room events to WebSocket clients.
-- Keep preparation addresses and readiness votes on a private channel.
SELECT pg_notify('rtp_handoffs', $1);
