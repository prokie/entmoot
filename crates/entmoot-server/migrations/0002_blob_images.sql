-- What each uploaded image blob is, worked out once when it is uploaded so attaching it to a
-- message needs no decoding. Blobs that are not images have no row.
CREATE TABLE IF NOT EXISTS blob_images (
    blob_hash TEXT PRIMARY KEY NOT NULL,  -- BLAKE3, 64 lowercase hex characters
    mime_type TEXT NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    thumb_hash TEXT                       -- WebP thumbnail blob; NULL if it could not be made
);
