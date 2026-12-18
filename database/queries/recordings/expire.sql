UPDATE recordings SET state='failed',updated_at=now(),witnesses='{}'
WHERE state IN ('running','stopping') AND updated_at<now()-interval '15 seconds';
