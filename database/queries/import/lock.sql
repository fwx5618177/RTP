-- Serialize competing imports and block writes until the occupancy check,
-- the inserts and the identity sequence adjustment commit together.
LOCK TABLE users, rooms IN ACCESS EXCLUSIVE MODE;
