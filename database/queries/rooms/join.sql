INSERT INTO participants(member,room,user_id,display,kind,owner,muted,node,resume_hash,expires_at)
VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,now()+CASE WHEN $5='reserved' THEN interval '30 minutes' ELSE interval '10 seconds' END);
