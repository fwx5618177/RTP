SELECT * FROM room_directory WHERE ($1::integer IS NULL OR id=$1) ORDER BY id;
