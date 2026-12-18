UPDATE recordings SET state=$2,files=$3,dropped=$4,updated_at=now(),witnesses='{}'
WHERE id=$1 AND writer_epoch=$5 AND state IN ('stopping','running');
