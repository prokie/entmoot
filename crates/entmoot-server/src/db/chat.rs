//! Persistent chat messages, attachments, reactions, and per-channel read cursors.

use std::collections::BTreeMap;

use entmoot_proto::wire::{
    AttachmentInfo, ChannelKind, ChatMessage, ListMessagesResponse, ReactionSummary, ReadStateInfo,
    Role,
};
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use super::{BlobImageRow, Database, unix_now_ms};

/// Maximum permitted length of a single chat message in Unicode scalar values.
pub const MAX_MESSAGE_CHARS: usize = 8_000;
/// Maximum permitted length of a reaction emoji token in Unicode scalar values.
pub const MAX_EMOJI_CHARS: usize = 32;
/// Maximum messages returned in one `ListMessages` page.
pub const MAX_LIST_MESSAGES_LIMIT: u32 = 100;

/// A query for the columns [`row_to_chat_message`] reads, from the messages `m` and their authors
/// `u` that the `FROM` clause and everything after it, `$from`, name.
macro_rules! message_query {
    ($($from:literal),+) => {
        concat!(
            "SELECT m.id, m.channel_id, m.author_id, u.display_name AS author_name, \
                    m.content, m.reply_to_id, m.created_at_ms, m.edited_at_ms ",
            $($from),+
        )
    };
}
pub(super) use message_query;

/// A query for `?3` of the messages in channel `?1` next to message `?2`, as `$bound` compares
/// and orders them.
macro_rules! history_query {
    ($bound:literal) => {
        message_query!(
            "FROM messages m JOIN users u ON u.id = m.author_id \
             WHERE m.channel_id = ?1 AND m.deleted_at_ms IS NULL AND ",
            $bound,
            " LIMIT ?3"
        )
    };
}

/// Which page of a channel's history to list. Message IDs sort by when they were sent, so the
/// message named need not exist any more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryPage<'a> {
    /// The newest messages.
    Newest,
    /// The newest messages older than this one.
    Before(&'a str),
    /// The oldest messages newer than this one.
    After(&'a str),
    /// This message and those on either side of it.
    Around(&'a str),
}

/// An uploaded file to attach to a new message, already checked against the blob store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentDraft {
    /// The file's blob.
    pub blob_hash: String,
    /// Display name, without any directories.
    pub filename: String,
    /// MIME type.
    pub mime_type: String,
    /// Size in bytes.
    pub size_bytes: u64,
    /// Image size and thumbnail, for images.
    pub image: Option<BlobImageRow>,
}

/// Domain errors returned by chat database operations, mapped directly to wire error codes.
#[derive(Debug)]
pub enum ChatDbError {
    /// Referenced channel or message does not exist (or was deleted).
    NotFound(&'static str),
    /// Caller lacks permission to modify or delete the target message.
    Forbidden(&'static str),
    /// Request argument failed validation (empty content, voice channel, wrong reply channel).
    InvalidArgument(String),
    /// Underlying SQLite failure.
    Sqlx(sqlx::Error),
    /// Storage outside SQLite (the blob store) failed.
    Internal(String),
}

impl From<sqlx::Error> for ChatDbError {
    fn from(value: sqlx::Error) -> Self {
        Self::Sqlx(value)
    }
}

impl Database {
    /// Inserts a persistent text message using a monotonic ULID, validating text channel & reply.
    ///
    /// `content` may be empty when the message has attachments.
    pub async fn create_message(
        &self,
        channel_id: &str,
        author_id: &str,
        content: &str,
        reply_to_id: Option<&str>,
        attachments: &[AttachmentDraft],
    ) -> Result<ChatMessage, ChatDbError> {
        let content = validate_message_content(content, !attachments.is_empty())?;

        let channel_row = sqlx::query("SELECT kind FROM channels WHERE id = ?1")
            .bind(channel_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(ChatDbError::NotFound("channel does not exist"))?;
        let kind_i32: i32 = channel_row.get("kind");
        if ChannelKind::try_from(kind_i32) != Ok(ChannelKind::ChannelText) {
            return Err(ChatDbError::InvalidArgument(
                "messages can only be sent in text channels".into(),
            ));
        }

        let clean_reply = reply_to_id.map(str::trim).filter(|s| !s.is_empty());
        if let Some(reply_id) = clean_reply {
            let reply_row = sqlx::query(
                "SELECT channel_id FROM messages WHERE id = ?1 AND deleted_at_ms IS NULL",
            )
            .bind(reply_id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(ChatDbError::NotFound("replied-to message does not exist"))?;
            let reply_ch: String = reply_row.get("channel_id");
            if reply_ch != channel_id {
                return Err(ChatDbError::InvalidArgument(
                    "reply_to_id must belong to the same channel".into(),
                ));
            }
        }

        let id = self.next_monotonic_ulid();
        let now_ms = unix_now_ms();
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO messages (id, channel_id, author_id, content, reply_to_id, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(&id)
        .bind(channel_id)
        .bind(author_id)
        .bind(content)
        .bind(clean_reply)
        .bind(now_ms)
        .execute(&mut *tx)
        .await?;
        for attachment in attachments {
            let image = attachment.image.as_ref();
            sqlx::query(
                "INSERT INTO attachments \
                 (id, message_id, blob_hash, filename, mime_type, size_bytes, width, height, thumb_hash) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            )
            .bind(self.next_monotonic_ulid())
            .bind(&id)
            .bind(&attachment.blob_hash)
            .bind(&attachment.filename)
            .bind(&attachment.mime_type)
            .bind(attachment.size_bytes as i64)
            .bind(image.map(|i| i64::from(i.width)))
            .bind(image.map(|i| i64::from(i.height)))
            .bind(image.and_then(|i| i.thumb_hash.as_deref()))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;

        self.load_message_by_id(&id)
            .await?
            .ok_or(ChatDbError::NotFound("inserted message missing"))
    }

    /// A page of a channel's history, oldest first, with whether there is more on the sides the
    /// page was read towards.
    pub async fn list_messages(
        &self,
        channel_id: &str,
        page: HistoryPage<'_>,
        limit: u32,
    ) -> Result<ListMessagesResponse, ChatDbError> {
        let ch_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channels WHERE id = ?1")
            .bind(channel_id)
            .fetch_one(&self.pool)
            .await?;
        if ch_exists == 0 {
            return Err(ChatDbError::NotFound("channel does not exist"));
        }

        const NEWEST: &str = history_query!("?2 IS NULL ORDER BY m.id DESC");
        const OLDER: &str = history_query!("m.id < ?2 ORDER BY m.id DESC");
        const UP_TO: &str = history_query!("m.id <= ?2 ORDER BY m.id DESC");
        const NEWER: &str = history_query!("m.id > ?2 ORDER BY m.id");

        let limit = page_limit(limit, 50);
        // The query reading the older part of the page (newest first) and how much of it, then
        // the same for the newer part.
        let (id, older, newer) = match page {
            HistoryPage::Newest => (None, Some((NEWEST, limit)), None),
            HistoryPage::Before(id) => (Some(id), Some((OLDER, limit)), None),
            HistoryPage::After(id) => (Some(id), None, Some((NEWER, limit))),
            HistoryPage::Around(id) => (
                Some(id),
                Some((UP_TO, limit - limit / 2)),
                Some((NEWER, limit / 2)),
            ),
        };
        let mut history = ListMessagesResponse::default();
        if let Some((query, limit)) = older {
            let (messages, more) = self.history_part(query, channel_id, id, limit).await?;
            history.messages = messages;
            history.messages.reverse();
            history.has_more = more;
        }
        if let Some((query, limit)) = newer {
            let (messages, more) = self.history_part(query, channel_id, id, limit).await?;
            history.messages.extend(messages);
            history.has_newer = more;
        }
        Ok(history)
    }

    /// Up to `limit` messages that `query` (a [`history_query!`]) finds next to message `id`, and
    /// whether it finds more.
    async fn history_part(
        &self,
        query: &'static str,
        channel_id: &str,
        id: Option<&str>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), sqlx::Error> {
        let rows = sqlx::query(query)
            .bind(channel_id)
            .bind(id)
            .bind(i64::from(limit) + 1)
            .fetch_all(&self.pool)
            .await?;
        self.page_of_messages(rows, limit).await
    }

    /// The messages of the first `limit` of `rows` (from a [`message_query!`]), and whether there
    /// were more rows.
    pub(super) async fn page_of_messages(
        &self,
        mut rows: Vec<SqliteRow>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), sqlx::Error> {
        let limit = limit as usize;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let mut messages = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut msg = row_to_chat_message(row);
            msg.attachments = self.load_attachments(&msg.id).await?;
            msg.reactions = self.load_reactions(&msg.id).await?;
            messages.push(msg);
        }
        Ok((messages, more))
    }

    /// Edits a message's text content (author only) and stamps `edited_at_ms`.
    pub async fn edit_message(
        &self,
        message_id: &str,
        actor_user_id: &str,
        new_content: &str,
    ) -> Result<ChatMessage, ChatDbError> {
        let has_attachments: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM attachments WHERE message_id = ?1)")
                .bind(message_id)
                .fetch_one(&self.pool)
                .await?;
        let content = validate_message_content(new_content, has_attachments)?;
        let row =
            sqlx::query("SELECT author_id FROM messages WHERE id = ?1 AND deleted_at_ms IS NULL")
                .bind(message_id)
                .fetch_optional(&self.pool)
                .await?
                .ok_or(ChatDbError::NotFound("message does not exist"))?;

        let author_id: String = row.get("author_id");
        if author_id != actor_user_id {
            return Err(ChatDbError::Forbidden(
                "only the message author can edit this message",
            ));
        }

        let now_ms = unix_now_ms();
        sqlx::query("UPDATE messages SET content = ?1, edited_at_ms = ?2 WHERE id = ?3")
            .bind(content)
            .bind(now_ms)
            .bind(message_id)
            .execute(&self.pool)
            .await?;

        self.load_message_by_id(message_id)
            .await?
            .ok_or(ChatDbError::NotFound("message does not exist"))
    }

    /// Soft-deletes a message and removes its attachments (permitted for the author, Admins, and
    /// Owner), returning its channel ID.
    pub async fn delete_message(
        &self,
        message_id: &str,
        actor_user_id: &str,
        actor_role: Role,
    ) -> Result<String, ChatDbError> {
        let row = sqlx::query(
            "SELECT author_id, channel_id FROM messages WHERE id = ?1 AND deleted_at_ms IS NULL",
        )
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(ChatDbError::NotFound("message does not exist"))?;

        let author_id: String = row.get("author_id");
        let channel_id: String = row.get("channel_id");
        let can_delete =
            author_id == actor_user_id || matches!(actor_role, Role::Admin | Role::Owner);
        if !can_delete {
            return Err(ChatDbError::Forbidden(
                "only the author or an admin/owner can delete this message",
            ));
        }

        // The message's files go with it; the blob sweeper deletes those nothing else attaches.
        let now_ms = unix_now_ms();
        let mut tx = self.pool.begin().await?;
        sqlx::query("UPDATE messages SET deleted_at_ms = ?1 WHERE id = ?2")
            .bind(now_ms)
            .bind(message_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM attachments WHERE message_id = ?1")
            .bind(message_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;

        Ok(channel_id)
    }

    /// Atomically adds or removes `(message_id, user_id, emoji)` and returns updated summaries.
    pub async fn toggle_reaction(
        &self,
        message_id: &str,
        user_id: &str,
        emoji: &str,
    ) -> Result<(String, Vec<ReactionSummary>), ChatDbError> {
        let emoji = emoji.trim();
        let emoji_len = emoji.chars().count();
        if emoji_len == 0 || emoji_len > MAX_EMOJI_CHARS {
            return Err(ChatDbError::InvalidArgument(format!(
                "emoji must be 1..={MAX_EMOJI_CHARS} characters"
            )));
        }

        let mut tx = self.pool.begin().await?;
        let msg_row =
            sqlx::query("SELECT channel_id FROM messages WHERE id = ?1 AND deleted_at_ms IS NULL")
                .bind(message_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or(ChatDbError::NotFound("message does not exist"))?;
        let channel_id: String = msg_row.get("channel_id");

        let deleted = sqlx::query(
            "DELETE FROM reactions WHERE message_id = ?1 AND user_id = ?2 AND emoji = ?3",
        )
        .bind(message_id)
        .bind(user_id)
        .bind(emoji)
        .execute(&mut *tx)
        .await?;

        if deleted.rows_affected() == 0 {
            sqlx::query("INSERT INTO reactions (message_id, user_id, emoji) VALUES (?1, ?2, ?3)")
                .bind(message_id)
                .bind(user_id)
                .bind(emoji)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;

        let reactions = self.load_reactions(message_id).await?;
        Ok((channel_id, reactions))
    }

    /// Persists the caller's last-read message cursor for a channel.
    pub async fn mark_read(
        &self,
        user_id: &str,
        channel_id: &str,
        last_read_message_id: &str,
    ) -> Result<(), ChatDbError> {
        let msg_id = last_read_message_id.trim();
        if msg_id.is_empty() {
            return Err(ChatDbError::InvalidArgument(
                "last_read_message_id cannot be empty".into(),
            ));
        }

        let ch_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channels WHERE id = ?1")
            .bind(channel_id)
            .fetch_one(&self.pool)
            .await?;
        if ch_exists == 0 {
            return Err(ChatDbError::NotFound("channel does not exist"));
        }

        sqlx::query(
            "INSERT INTO read_states (user_id, channel_id, last_read_message_id) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(user_id, channel_id) \
             DO UPDATE SET last_read_message_id = excluded.last_read_message_id",
        )
        .bind(user_id)
        .bind(channel_id)
        .bind(msg_id)
        .execute(&self.pool)
        .await?;

        Ok(())
    }

    /// Lists all persisted per-channel read cursors for `user_id`.
    pub async fn list_read_states(&self, user_id: &str) -> anyhow::Result<Vec<ReadStateInfo>> {
        let rows = sqlx::query(
            "SELECT channel_id, last_read_message_id FROM read_states WHERE user_id = ?1",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| ReadStateInfo {
                channel_id: r.get("channel_id"),
                last_read_message_id: r.get("last_read_message_id"),
            })
            .collect())
    }

    async fn load_message_by_id(
        &self,
        message_id: &str,
    ) -> Result<Option<ChatMessage>, sqlx::Error> {
        let row = sqlx::query(message_query!(
            "FROM messages m JOIN users u ON u.id = m.author_id \
             WHERE m.id = ?1 AND m.deleted_at_ms IS NULL"
        ))
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?;

        let Some(row) = row else {
            return Ok(None);
        };
        let mut msg = row_to_chat_message(&row);
        msg.attachments = self.load_attachments(&msg.id).await?;
        msg.reactions = self.load_reactions(&msg.id).await?;
        Ok(Some(msg))
    }

    async fn load_attachments(&self, message_id: &str) -> Result<Vec<AttachmentInfo>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, blob_hash, filename, mime_type, size_bytes, width, height, thumb_hash \
             FROM attachments WHERE message_id = ?1 ORDER BY id ASC",
        )
        .bind(message_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|r| {
                let size_bytes: i64 = r.get("size_bytes");
                let width: Option<i64> = r.get("width");
                let height: Option<i64> = r.get("height");
                AttachmentInfo {
                    id: r.get("id"),
                    blob_hash: r.get("blob_hash"),
                    filename: r.get("filename"),
                    mime_type: r.get("mime_type"),
                    size_bytes: size_bytes.max(0) as u64,
                    width: width.map(|w| w.max(0) as u32),
                    height: height.map(|h| h.max(0) as u32),
                    thumb_hash: r.get("thumb_hash"),
                }
            })
            .collect())
    }

    async fn load_reactions(&self, message_id: &str) -> Result<Vec<ReactionSummary>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT emoji, user_id FROM reactions WHERE message_id = ?1 ORDER BY emoji ASC, user_id ASC",
        )
        .bind(message_id)
        .fetch_all(&self.pool)
        .await?;

        let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in rows {
            let emoji: String = r.get("emoji");
            let user_id: String = r.get("user_id");
            grouped.entry(emoji).or_default().push(user_id);
        }

        Ok(grouped
            .into_iter()
            .map(|(emoji, user_ids)| ReactionSummary { emoji, user_ids })
            .collect())
    }
}

/// How many messages to list for a requested `limit`: `default` if it is 0.
pub(super) fn page_limit(limit: u32, default: u32) -> u32 {
    match limit {
        0 => default,
        limit => limit.min(MAX_LIST_MESSAGES_LIMIT),
    }
}

/// Trims a message's text and checks its length. It may be empty if the message has attachments.
fn validate_message_content(raw: &str, has_attachments: bool) -> Result<&str, ChatDbError> {
    let trimmed = raw.trim();
    let len = trimmed.chars().count();
    if len == 0 && !has_attachments {
        return Err(ChatDbError::InvalidArgument(
            "message content cannot be empty".into(),
        ));
    }
    if len > MAX_MESSAGE_CHARS {
        return Err(ChatDbError::InvalidArgument(format!(
            "message content exceeds {MAX_MESSAGE_CHARS} characters"
        )));
    }
    Ok(trimmed)
}

fn row_to_chat_message(row: &SqliteRow) -> ChatMessage {
    ChatMessage {
        id: row.get("id"),
        channel_id: row.get("channel_id"),
        author_id: row.get("author_id"),
        author_name: row.get("author_name"),
        content: row.get("content"),
        reply_to_id: row.get("reply_to_id"),
        created_at_ms: row.get("created_at_ms"),
        edited_at_ms: row.get("edited_at_ms"),
        attachments: Vec::new(),
        reactions: Vec::new(),
    }
}
