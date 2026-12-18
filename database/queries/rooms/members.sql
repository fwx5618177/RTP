SELECT member, room, user_id, display, kind, muted, frames, drops,
       EXISTS(SELECT FROM recordings WHERE room=$1 AND state IN ('running','stopping')
              AND updated_at>now()-interval '5 seconds') AS recording,
       CASE WHEN NOT muted AND level_at > now()-interval '2 seconds'
            THEN audio_level ELSE 0 END AS audio_level
FROM participants WHERE room=$1 AND expires_at>now() ORDER BY member;
