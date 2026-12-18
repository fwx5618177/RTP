DELETE FROM participants WHERE room=$1 AND member=$2 AND ($3::bigint IS NULL OR owner=$3) RETURNING member;
