SELECT id,room,writer_epoch
FROM recordings
WHERE state IN ('running','stopping')
  AND updated_at < now() - interval '1200 milliseconds'
  AND updated_at > now() - interval '10 seconds'
ORDER BY updated_at;
