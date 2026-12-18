SELECT details FROM active_routes WHERE kind='call'
  AND ($1::text IS NULL OR id=$1)
  AND ($2::text IS NULL OR details->>'extension'=$2)
ORDER BY id;
