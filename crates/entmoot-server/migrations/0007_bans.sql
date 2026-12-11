-- People removed from the server with a ban. They keep their `users` row, as anyone who left
-- does, so the ban follows their public key: no invite lets that key join until it is lifted.
CREATE TABLE IF NOT EXISTS bans (
    user_id TEXT PRIMARY KEY NOT NULL REFERENCES users(id),
    banned_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    banned_at_ms INTEGER NOT NULL
);
