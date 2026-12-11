-- The uploaded image a member's avatar (`avatar_blob_hash`) was made from, so setting the same
-- image again changes nothing and needs no upload. NULL while they have no avatar.
ALTER TABLE users ADD COLUMN avatar_source_hash TEXT;
