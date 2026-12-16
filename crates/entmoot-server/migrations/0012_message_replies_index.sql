-- Deleting a message clears `reply_to_id` in the replies to it (ON DELETE SET NULL). Without an
-- index that scanned every message for each one deleted, so a channel with many of them took
-- minutes to delete.
CREATE INDEX idx_messages_reply_to_id ON messages (reply_to_id) WHERE reply_to_id IS NOT NULL;
