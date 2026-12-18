SELECT capacity, (config->'audioEnabled') IS DISTINCT FROM 'false'::jsonb FROM rooms WHERE id=$1 FOR UPDATE;
