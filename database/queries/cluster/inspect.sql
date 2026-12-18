SELECT jsonb_build_object(
    'gateways',coalesce((SELECT jsonb_agg(jsonb_build_object(
        'node',n.node,'expiresAt',n.expires_at,
        'members',(SELECT count(*) FROM participants p WHERE p.node=n.node AND p.expires_at>now()),
        'calls',(SELECT count(*) FROM active_routes s WHERE s.node=n.node AND s.kind='call')
    ) ORDER BY n.node) FROM sip_nodes n WHERE n.expires_at>now()),'[]'::jsonb),
    'extensions',coalesce((SELECT jsonb_agg(jsonb_build_object(
        'extension',s.id,'node',s.node,'expiresAt',s.expires_at
    ) ORDER BY s.id) FROM active_routes s WHERE s.kind='extension'),'[]'::jsonb)
);
