SELECT jsonb_build_object('id',id,'roomId',room,'state',state,'startedAt',started_at,
       'updatedAt',updated_at,'files',files,'droppedFrames',dropped,'recoveries',writer_epoch)
FROM recordings ORDER BY started_at DESC LIMIT $1 OFFSET $2;
