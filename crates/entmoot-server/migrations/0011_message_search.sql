-- Full-text index of the messages, for searching them. The index stores no text of its own
-- (`content = ''`): the words found lead back to `messages`.
--
-- Its rows need integer keys that never change. `messages` has none to offer (VACUUM may renumber
-- its hidden row IDs), so this table assigns them, in the order the messages were sent.
CREATE TABLE message_search_keys (
    key INTEGER PRIMARY KEY NOT NULL,
    message_id TEXT NOT NULL UNIQUE REFERENCES messages(id) ON DELETE CASCADE
);

-- Ignores case and accents: "malmo" finds "Malmö".
CREATE VIRTUAL TABLE message_search USING fts5(
    content,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);

INSERT INTO message_search_keys (message_id) SELECT id FROM messages ORDER BY id;
INSERT INTO message_search (rowid, content)
SELECT k.key, m.content
FROM message_search_keys k JOIN messages m ON m.id = k.message_id
WHERE m.deleted_at_ms IS NULL;

-- The triggers keep the index in step with `messages`, however a message changes.
CREATE TRIGGER message_search_on_insert AFTER INSERT ON messages BEGIN
    INSERT INTO message_search_keys (message_id) VALUES (new.id);
    INSERT INTO message_search (rowid, content)
    SELECT key, new.content FROM message_search_keys
    WHERE message_id = new.id AND new.deleted_at_ms IS NULL;
END;

-- An edited message keeps its key, and with it its place among the others. A deleted one keeps it
-- too, so that a search can still continue from it.
CREATE TRIGGER message_search_on_update AFTER UPDATE OF content, deleted_at_ms ON messages BEGIN
    DELETE FROM message_search
    WHERE rowid = (SELECT key FROM message_search_keys WHERE message_id = new.id);
    INSERT INTO message_search (rowid, content)
    SELECT key, new.content FROM message_search_keys
    WHERE message_id = new.id AND new.deleted_at_ms IS NULL;
END;

-- A deleted channel takes its messages with it, and they their keys.
CREATE TRIGGER message_search_on_key_delete AFTER DELETE ON message_search_keys BEGIN
    DELETE FROM message_search WHERE rowid = old.key;
END;
