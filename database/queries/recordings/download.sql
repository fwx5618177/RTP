SELECT EXISTS(SELECT FROM recordings WHERE id=$1 AND state='ready'
  AND files @> jsonb_build_array(jsonb_build_object('name',$2::text)));
