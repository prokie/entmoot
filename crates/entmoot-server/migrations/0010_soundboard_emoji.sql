-- An emoji shown with each soundboard clip; empty when it has none.
ALTER TABLE soundboard_sounds ADD COLUMN emoji TEXT NOT NULL DEFAULT '';
