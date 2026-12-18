SELECT id FROM rooms r WHERE NOT persistent AND NOT EXISTS
  (SELECT 1 FROM participants WHERE room=r.id) FOR UPDATE SKIP LOCKED;
