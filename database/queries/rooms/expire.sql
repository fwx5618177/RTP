DELETE FROM participants WHERE expires_at<=now() AND ($1::integer IS NULL OR room=$1);
