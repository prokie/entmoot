-- Server-wide soundboard clips backed by the BLAKE3 blob store.
CREATE TABLE soundboard_sounds (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    blob_hash TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    created_by TEXT REFERENCES users(id) ON DELETE SET NULL,
    created_at_ms INTEGER NOT NULL
);

CREATE INDEX idx_soundboard_sounds_created_at ON soundboard_sounds (created_at_ms, id);
