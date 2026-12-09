-- Deleting a message now removes its attachments, so the files they point to can be deleted
-- once nothing else uses them. Messages deleted before that keep theirs; remove those too.
DELETE FROM attachments
WHERE message_id IN (SELECT id FROM messages WHERE deleted_at_ms IS NOT NULL);
