UPDATE recordings SET state='stopping',updated_at=now() WHERE id=$1 AND state='running';
