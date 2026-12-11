-- Server-wide settings row (currently the server's avatar and the uploaded image it was made from).
CREATE TABLE IF NOT EXISTS server_metadata (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    avatar_blob_hash TEXT,
    avatar_source_hash TEXT
);

INSERT OR IGNORE INTO server_metadata (id) VALUES (1);
