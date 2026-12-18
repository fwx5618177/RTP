SELECT member FROM participants
WHERE room=$1 AND kind<>'reserved' AND expires_at>clock_timestamp();
