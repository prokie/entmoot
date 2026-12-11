-- Voice channels only: non-zero on the server's AFK channel (at most one), the seconds a member
-- in another voice channel goes without speaking before their client moves them there.
ALTER TABLE channels ADD COLUMN afk_timeout_secs INTEGER NOT NULL DEFAULT 0;
