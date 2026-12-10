-- Members who left the server keep their row, so their messages keep an author. NULL while they
-- are a member; rejoining with an invite clears it.
ALTER TABLE users ADD COLUMN left_at_ms INTEGER;
