SELECT candidate FROM generate_series(100,65535) AS candidate
WHERE NOT EXISTS (SELECT 1 FROM rooms WHERE id=candidate) ORDER BY candidate LIMIT 1;
