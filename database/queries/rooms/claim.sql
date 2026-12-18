DELETE FROM participants WHERE room=$1 AND member=$2 AND kind='reserved'
  AND expires_at>clock_timestamp() RETURNING muted;
