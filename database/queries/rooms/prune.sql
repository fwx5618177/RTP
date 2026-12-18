DELETE FROM rooms WHERE id=$1 AND NOT persistent AND NOT EXISTS (SELECT 1 FROM participants WHERE room=$1);
