use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use entmoot_proto::wire::{
    AttachmentInfo, AuthErrorCode, ChannelInfo, ChannelKind, ChatMessage, ReactionSummary,
    ReadStateInfo, Role, UserInfo,
};
use rand::Rng;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use sqlx::{Row, SqliteConnection};
use ulid::{Generator as UlidGenerator, Ulid};

/// Maximum permitted length of a single chat message in Unicode scalar values.
pub const MAX_MESSAGE_CHARS: usize = 8_000;
/// Maximum permitted length of a reaction emoji token in Unicode scalar values.
pub const MAX_EMOJI_CHARS: usize = 32;
/// Maximum messages returned in one `ListMessages` page.
pub const MAX_LIST_MESSAGES_LIMIT: u32 = 100;

/// What an uploaded image blob is (see `images::inspect_image`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobImageRow {
    /// The image's MIME type.
    pub mime_type: String,
    /// Displayed width.
    pub width: u32,
    /// Displayed height.
    pub height: u32,
    /// Hash of its WebP thumbnail blob, if one could be made.
    pub thumb_hash: Option<String>,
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

/// A member's avatar and the uploaded image it was made from (see [`Database::avatar`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvatarRow {
    /// The avatar's blob.
    pub avatar_hash: Option<String>,
    /// The uploaded image's blob, which may since have been deleted.
    pub source_hash: Option<String>,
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

/// Why a member could not leave, be removed or get another role.
#[derive(Debug)]
pub enum MemberError {
    /// They are not a member (any more).
    NotMember,
    /// They are the server's last owner, who must stay one.
    LastOwner,
    /// Underlying SQLite failure.
    Sqlx(sqlx::Error),
}

impl From<sqlx::Error> for MemberError {
    fn from(value: sqlx::Error) -> Self {
        Self::Sqlx(value)
    }
}

impl From<sqlx::Error> for ChatDbError {
    fn from(value: sqlx::Error) -> Self {
        Self::Sqlx(value)
    }
}

#[derive(Debug, Clone)]
pub struct UserRow {
    pub id: String,
    pub public_key: Vec<u8>,
    pub display_name: String,
    pub role: Role,
    pub created_at_ms: i64,
    /// Blob of their avatar, if they set one.
    pub avatar_hash: Option<String>,
}

impl UserRow {
    pub fn to_wire(&self, online: bool) -> UserInfo {
        UserInfo {
            id: self.id.clone(),
            public_key: self.public_key.clone(),
            display_name: self.display_name.clone(),
            role: self.role as i32,
            online,
            avatar_hash: self.avatar_hash.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChannelRow {
    pub id: String,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i32,
    pub bitrate_cap_kbps: u32,
    /// Non-zero on the AFK channel: seconds without speaking before members are moved there.
    pub afk_timeout_secs: u32,
}

impl ChannelRow {
    pub fn to_wire(&self) -> ChannelInfo {
        ChannelInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            kind: self.kind as i32,
            position: self.position,
            bitrate_cap_kbps: self.bitrate_cap_kbps,
            afk_timeout_secs: self.afk_timeout_secs,
        }
    }
}

/// Changes applied by [`Database::update_channel`]; `None` keeps the current value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelChanges {
    /// New, already validated name.
    pub name: Option<String>,
    /// New, already validated voice bitrate cap.
    pub bitrate_cap_kbps: Option<u32>,
    /// New index among the channels of the same kind (`0` = first); past the end moves it last.
    pub position: Option<u32>,
    /// New, already validated AFK timeout: non-zero makes the channel the AFK channel, taking
    /// that role from any other; `0` makes it an ordinary channel.
    pub afk_timeout_secs: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct InviteRow {
    pub code: String,
    pub role: Role,
    pub max_uses: u32,
    pub uses: u32,
    pub expires_at_ms: Option<i64>,
    /// Who created it; `None` for invites the server made itself.
    pub created_by: Option<String>,
    pub created_at_ms: i64,
}

/// Someone banned from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BanRow {
    pub user_id: String,
    /// Their name when they were banned.
    pub display_name: String,
    pub public_key: Vec<u8>,
    /// Who banned them, if known.
    pub banned_by: Option<String>,
    pub banned_at_ms: i64,
}

#[derive(Clone)]
pub struct Database {
    pool: SqlitePool,
    ulid_gen: Arc<Mutex<UlidGenerator>>,
}

impl Database {
    pub async fn open(db_path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let db_url = format!("sqlite://{}", db_path.display());
        let opts = SqliteConnectOptions::from_str(&db_url)?
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(opts)
            .await?;

        sqlx::migrate!("./migrations").run(&pool).await?;

        Ok(Self {
            pool,
            ulid_gen: Arc::new(Mutex::new(UlidGenerator::new())),
        })
    }

    fn next_monotonic_ulid(&self) -> String {
        let mut generator = self.ulid_gen.lock().unwrap_or_else(|e| e.into_inner());
        generator
            .generate()
            .unwrap_or_else(|ov| ov.commit_overflow_increment())
            .to_string()
    }

    /// Seeds default channels (`#general`, `Lounge`) on an empty DB and creates a single-use
    /// bootstrap Owner invite when no users exist yet.
    pub async fn ensure_defaults(&self) -> anyhow::Result<Option<InviteRow>> {
        let channel_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channels")
            .fetch_one(&self.pool)
            .await?;

        if channel_count == 0 {
            self.create_channel("general", ChannelKind::ChannelText, 0)
                .await?;
            self.create_channel("Lounge", ChannelKind::ChannelVoice, 256)
                .await?;
        }

        let user_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&self.pool)
            .await?;

        if user_count == 0 {
            let existing_owner_invite = sqlx::query(
                "SELECT code, role, created_by, max_uses, uses, expires_at_ms, created_at_ms \
                 FROM invites \
                 WHERE role = ?1 AND (max_uses = 0 OR uses < max_uses) \
                 ORDER BY created_at_ms DESC LIMIT 1",
            )
            .bind(Role::Owner as i32)
            .fetch_optional(&self.pool)
            .await?;

            if let Some(row) = existing_owner_invite {
                return Ok(Some(row_to_invite(&row)));
            }

            let invite = self.create_invite(Role::Owner, None, 1, 0).await?;
            return Ok(Some(invite));
        }

        Ok(None)
    }

    /// Finds the member with this Ed25519 public key. People who left the server are not
    /// members.
    pub async fn find_user_by_pubkey(&self, pubkey: &[u8]) -> anyhow::Result<Option<UserRow>> {
        let row = sqlx::query(
            "SELECT id, public_key, display_name, role, created_at_ms, avatar_blob_hash \
             FROM users WHERE public_key = ?1 AND left_at_ms IS NULL",
        )
        .bind(pubkey)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_user(&r)))
    }

    /// Finds the member with this ID. People who left the server are not members.
    pub async fn find_user_by_id(&self, user_id: &str) -> anyhow::Result<Option<UserRow>> {
        let row = sqlx::query(
            "SELECT id, public_key, display_name, role, created_at_ms, avatar_blob_hash \
             FROM users WHERE id = ?1 AND left_at_ms IS NULL",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row.map(|r| row_to_user(&r)))
    }

    pub async fn update_display_name(
        &self,
        user_id: &str,
        display_name: &str,
    ) -> anyhow::Result<()> {
        sqlx::query("UPDATE users SET display_name = ?1 WHERE id = ?2")
            .bind(display_name)
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// The avatar of `user_id`, and the image it was made from.
    pub async fn avatar(&self, user_id: &str) -> Result<AvatarRow, sqlx::Error> {
        let row =
            sqlx::query("SELECT avatar_blob_hash, avatar_source_hash FROM users WHERE id = ?1")
                .bind(user_id)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map_or_else(AvatarRow::default, |r| AvatarRow {
            avatar_hash: r.get("avatar_blob_hash"),
            source_hash: r.get("avatar_source_hash"),
        }))
    }

    /// Sets the avatar of `user_id`; both hashes `None` removes it.
    pub async fn set_avatar(&self, user_id: &str, avatar: &AvatarRow) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE users SET avatar_blob_hash = ?1, avatar_source_hash = ?2 WHERE id = ?3",
        )
        .bind(&avatar.avatar_hash)
        .bind(&avatar.source_hash)
        .bind(user_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The server's avatar, and the image it was made from.
    pub async fn server_avatar(&self) -> Result<AvatarRow, sqlx::Error> {
        let row = sqlx::query(
            "SELECT avatar_blob_hash, avatar_source_hash FROM server_metadata WHERE id = 1",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map_or_else(AvatarRow::default, |r| AvatarRow {
            avatar_hash: r.get("avatar_blob_hash"),
            source_hash: r.get("avatar_source_hash"),
        }))
    }

    /// Sets the server's avatar; both hashes `None` removes it.
    pub async fn set_server_avatar(&self, avatar: &AvatarRow) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO server_metadata (id, avatar_blob_hash, avatar_source_hash) \
             VALUES (1, ?1, ?2) \
             ON CONFLICT(id) DO UPDATE SET \
                 avatar_blob_hash = excluded.avatar_blob_hash, \
                 avatar_source_hash = excluded.avatar_source_hash",
        )
        .bind(&avatar.avatar_hash)
        .bind(&avatar.source_hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Lists the server's members, leaving out people who left.
    pub async fn list_users(&self) -> anyhow::Result<Vec<UserRow>> {
        let rows = sqlx::query(
            "SELECT id, public_key, display_name, role, created_at_ms, avatar_blob_hash \
             FROM users WHERE left_at_ms IS NULL ORDER BY role DESC, display_name ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_user).collect())
    }

    pub async fn list_channels(&self) -> anyhow::Result<Vec<ChannelRow>> {
        let rows = sqlx::query(
            "SELECT id, name, kind, position, bitrate_cap_kbps, afk_timeout_secs \
             FROM channels ORDER BY kind ASC, position ASC, name ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_channel).collect())
    }

    pub async fn find_channel_by_id(&self, channel_id: &str) -> anyhow::Result<Option<ChannelRow>> {
        let row = sqlx::query(
            "SELECT id, name, kind, position, bitrate_cap_kbps, afk_timeout_secs \
             FROM channels WHERE id = ?1",
        )
        .bind(channel_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| row_to_channel(&r)))
    }

    pub async fn create_channel(
        &self,
        name: &str,
        kind: ChannelKind,
        bitrate_cap_kbps: u32,
    ) -> anyhow::Result<ChannelRow> {
        let id = Ulid::generate().to_string();
        let now_ms = unix_now_ms();
        let next_pos: i32 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(position) + 1, 0) FROM channels WHERE kind = ?1",
        )
        .bind(kind as i32)
        .fetch_one(&self.pool)
        .await?;

        sqlx::query(
            "INSERT INTO channels (id, name, kind, position, bitrate_cap_kbps, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .bind(&id)
        .bind(name)
        .bind(kind as i32)
        .bind(next_pos)
        .bind(bitrate_cap_kbps as i64)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;

        Ok(ChannelRow {
            id,
            name: name.to_string(),
            kind,
            position: next_pos,
            bitrate_cap_kbps,
            afk_timeout_secs: 0,
        })
    }

    /// Applies `changes` to a channel and returns it as updated, or `None` if it does not exist.
    ///
    /// A move renumbers the channels of that kind `0..n` in their new order.
    pub async fn update_channel(
        &self,
        channel_id: &str,
        changes: &ChannelChanges,
    ) -> anyhow::Result<Option<ChannelRow>> {
        let mut tx = self.pool.begin().await?;

        let Some(row) = sqlx::query(
            "SELECT id, name, kind, position, bitrate_cap_kbps, afk_timeout_secs \
             FROM channels WHERE id = ?1",
        )
        .bind(channel_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let mut channel = row_to_channel(&row);

        if let Some(name) = &changes.name {
            sqlx::query("UPDATE channels SET name = ?1 WHERE id = ?2")
                .bind(name)
                .bind(channel_id)
                .execute(&mut *tx)
                .await?;
            channel.name = name.clone();
        }

        if let Some(kbps) = changes.bitrate_cap_kbps {
            sqlx::query("UPDATE channels SET bitrate_cap_kbps = ?1 WHERE id = ?2")
                .bind(i64::from(kbps))
                .bind(channel_id)
                .execute(&mut *tx)
                .await?;
            channel.bitrate_cap_kbps = kbps;
        }

        if let Some(secs) = changes.afk_timeout_secs {
            // A server has at most one AFK channel.
            if secs > 0 {
                sqlx::query("UPDATE channels SET afk_timeout_secs = 0 WHERE id != ?1")
                    .bind(channel_id)
                    .execute(&mut *tx)
                    .await?;
            }
            sqlx::query("UPDATE channels SET afk_timeout_secs = ?1 WHERE id = ?2")
                .bind(i64::from(secs))
                .bind(channel_id)
                .execute(&mut *tx)
                .await?;
            channel.afk_timeout_secs = secs;
        }

        if let Some(position) = changes.position {
            let mut order: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM channels WHERE kind = ?1 ORDER BY position ASC, name ASC, id ASC",
            )
            .bind(channel.kind as i32)
            .fetch_all(&mut *tx)
            .await?;
            order.retain(|id| id != channel_id);
            let index = (position as usize).min(order.len());
            order.insert(index, channel_id.to_string());
            for (pos, id) in order.iter().enumerate() {
                sqlx::query("UPDATE channels SET position = ?1 WHERE id = ?2")
                    .bind(pos as i64)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
            channel.position = index as i32;
        }

        tx.commit().await?;
        Ok(Some(channel))
    }

    /// Deletes a channel with its messages, attachments, reactions and read markers, and returns
    /// it, or `None` if it does not exist.
    pub async fn delete_channel(&self, channel_id: &str) -> anyhow::Result<Option<ChannelRow>> {
        let row = sqlx::query(
            "DELETE FROM channels WHERE id = ?1 \
             RETURNING id, name, kind, position, bitrate_cap_kbps, afk_timeout_secs",
        )
        .bind(channel_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| row_to_channel(&r)))
    }

    pub async fn create_invite(
        &self,
        role: Role,
        created_by: Option<&str>,
        max_uses: u32,
        expires_in_secs: u64,
    ) -> anyhow::Result<InviteRow> {
        let code = generate_invite_code();
        let now_ms = unix_now_ms();
        let expires_at_ms = if expires_in_secs > 0 {
            Some(now_ms.saturating_add((expires_in_secs as i64).saturating_mul(1000)))
        } else {
            None
        };

        sqlx::query(
            "INSERT INTO invites (code, role, created_by, max_uses, uses, expires_at_ms, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
        )
        .bind(&code)
        .bind(role as i32)
        .bind(created_by)
        .bind(max_uses as i64)
        .bind(expires_at_ms)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;

        Ok(InviteRow {
            code,
            role,
            max_uses,
            uses: 0,
            expires_at_ms,
            created_by: created_by.map(str::to_string),
            created_at_ms: now_ms,
        })
    }

    /// The invites that can still be used and grant at most `max_role`, newest first.
    pub async fn list_invites(&self, max_role: Role) -> Result<Vec<InviteRow>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT code, role, created_by, max_uses, uses, expires_at_ms, created_at_ms \
             FROM invites \
             WHERE role <= ?1 AND (max_uses = 0 OR uses < max_uses) \
                 AND (expires_at_ms IS NULL OR expires_at_ms > ?2) \
             ORDER BY created_at_ms DESC, code ASC",
        )
        .bind(max_role as i32)
        .bind(unix_now_ms())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_invite).collect())
    }

    /// The invite with this code, used up or not.
    pub async fn find_invite(&self, code: &str) -> Result<Option<InviteRow>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT code, role, created_by, max_uses, uses, expires_at_ms, created_at_ms \
             FROM invites WHERE code = ?1",
        )
        .bind(code)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(row_to_invite))
    }

    /// Deletes the invite with this code. Returns false if there was none.
    pub async fn delete_invite(&self, code: &str) -> Result<bool, sqlx::Error> {
        let deleted = sqlx::query("DELETE FROM invites WHERE code = ?1")
            .bind(code)
            .execute(&self.pool)
            .await?;
        Ok(deleted.rows_affected() > 0)
    }

    /// Stops `user_id` from being a member and drops their read markers. Their messages and
    /// reactions stay. Leaving again does nothing.
    pub async fn leave_server(&self, user_id: &str) -> Result<(), MemberError> {
        let mut tx = self.pool.begin().await?;
        match end_membership(&mut tx, user_id).await {
            Ok(()) => {}
            Err(MemberError::NotMember) => return Ok(()),
            Err(e) => return Err(e),
        }
        tx.commit().await?;
        Ok(())
    }

    /// Removes member `user_id` as if they had left (see [`Self::leave_server`]). With `ban`,
    /// their key also cannot join again until [`Self::unban`].
    pub async fn remove_member(
        &self,
        user_id: &str,
        removed_by: &str,
        ban: bool,
    ) -> Result<(), MemberError> {
        let mut tx = self.pool.begin().await?;
        end_membership(&mut tx, user_id).await?;
        if ban {
            sqlx::query(
                "INSERT INTO bans (user_id, banned_by, banned_at_ms) VALUES (?1, ?2, ?3) \
                 ON CONFLICT (user_id) DO UPDATE SET \
                     banned_by = excluded.banned_by, banned_at_ms = excluded.banned_at_ms",
            )
            .bind(user_id)
            .bind(removed_by)
            .bind(unix_now_ms())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Gives member `user_id` `role`, and returns them as they are now. The server's last owner
    /// keeps their role.
    pub async fn set_member_role(&self, user_id: &str, role: Role) -> Result<UserRow, MemberError> {
        // One statement, so two owners demoting each other at once cannot both see the other
        // one stay an owner.
        let row = sqlx::query(
            "UPDATE users SET role = ?2 \
             WHERE id = ?1 AND left_at_ms IS NULL AND (?2 = ?3 OR role != ?3 OR EXISTS ( \
                 SELECT 1 FROM users o \
                 WHERE o.role = ?3 AND o.left_at_ms IS NULL AND o.id != ?1)) \
             RETURNING id, public_key, display_name, role, created_at_ms, avatar_blob_hash",
        )
        .bind(user_id)
        .bind(role as i32)
        .bind(Role::Owner as i32)
        .fetch_optional(&self.pool)
        .await?;
        match row {
            Some(row) => Ok(row_to_user(&row)),
            None => {
                let mut conn = self.pool.acquire().await?;
                Err(unchanged_member_error(&mut conn, user_id).await?)
            }
        }
    }

    /// Everyone banned from the server, most recently banned first.
    pub async fn list_bans(&self) -> Result<Vec<BanRow>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT b.user_id, u.display_name, u.public_key, b.banned_by, b.banned_at_ms \
             FROM bans b JOIN users u ON u.id = b.user_id \
             ORDER BY b.banned_at_ms DESC, b.user_id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| BanRow {
                user_id: r.get("user_id"),
                display_name: r.get("display_name"),
                public_key: r.get("public_key"),
                banned_by: r.get("banned_by"),
                banned_at_ms: r.get("banned_at_ms"),
            })
            .collect())
    }

    /// Lifts the ban on `user_id`. Returns false if they were not banned.
    pub async fn unban(&self, user_id: &str) -> Result<bool, sqlx::Error> {
        let deleted = sqlx::query("DELETE FROM bans WHERE user_id = ?1")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(deleted.rows_affected() > 0)
    }

    /// Atomically validates and consumes an invite code and registers the new Ed25519 identity.
    ///
    /// Someone who left the server and comes back gets their old user ID, so their messages are
    /// theirs again, with the invite's role and the new display name.
    pub async fn register_user_with_invite(
        &self,
        pubkey: &[u8],
        display_name: &str,
        invite_code: &str,
    ) -> anyhow::Result<Result<UserRow, AuthErrorCode>> {
        let mut tx = self.pool.begin().await?;
        let now_ms = unix_now_ms();

        // No invite lets a banned key back in.
        let banned: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM bans b JOIN users u ON u.id = b.user_id WHERE u.public_key = ?1",
        )
        .bind(pubkey)
        .fetch_optional(&mut *tx)
        .await?;
        if banned.is_some() {
            return Ok(Err(AuthErrorCode::AuthErrorBanned));
        }

        let invite_row = sqlx::query(
            "SELECT code, role, created_by, max_uses, uses, expires_at_ms, created_at_ms \
             FROM invites WHERE code = ?1",
        )
        .bind(invite_code)
        .fetch_optional(&mut *tx)
        .await?;

        let Some(row) = invite_row else {
            return Ok(Err(AuthErrorCode::AuthErrorInvalidInvite));
        };
        let invite = row_to_invite(&row);

        if let Some(exp) = invite.expires_at_ms
            && now_ms >= exp
        {
            return Ok(Err(AuthErrorCode::AuthErrorInviteExpired));
        }

        if invite.max_uses > 0 && invite.uses >= invite.max_uses {
            return Ok(Err(AuthErrorCode::AuthErrorInviteExhausted));
        }

        // Atomic compare-and-increment guards against concurrent claims on the same invite.
        let updated = sqlx::query(
            "UPDATE invites SET uses = uses + 1 \
             WHERE code = ?1 AND (max_uses = 0 OR uses < max_uses)",
        )
        .bind(invite_code)
        .execute(&mut *tx)
        .await?;

        if updated.rows_affected() == 0 {
            return Ok(Err(AuthErrorCode::AuthErrorInviteExhausted));
        }

        // A member registering again (two connections redeeming invites at once) is left as is,
        // and returns no row.
        let registered = sqlx::query(
            "INSERT INTO users (id, public_key, display_name, role, created_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (public_key) DO UPDATE SET \
                 display_name = excluded.display_name, role = excluded.role, left_at_ms = NULL \
             WHERE users.left_at_ms IS NOT NULL \
             RETURNING id, created_at_ms, avatar_blob_hash",
        )
        .bind(Ulid::generate().to_string())
        .bind(pubkey)
        .bind(display_name)
        .bind(invite.role as i32)
        .bind(now_ms)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(registered) = registered else {
            // Dropping the transaction gives the invite its use back.
            return Ok(Err(AuthErrorCode::AuthErrorInternal));
        };

        tx.commit().await?;

        Ok(Ok(UserRow {
            id: registered.get("id"),
            public_key: pubkey.to_vec(),
            display_name: display_name.to_string(),
            role: invite.role,
            created_at_ms: registered.get("created_at_ms"),
            avatar_hash: registered.get("avatar_blob_hash"),
        }))
    }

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

    /// Cursor-paginated message history (`before_message_id`), returned oldest-to-newest.
    pub async fn list_messages(
        &self,
        channel_id: &str,
        before_message_id: Option<&str>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), ChatDbError> {
        let ch_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channels WHERE id = ?1")
            .bind(channel_id)
            .fetch_one(&self.pool)
            .await?;
        if ch_exists == 0 {
            return Err(ChatDbError::NotFound("channel does not exist"));
        }

        let page_limit = if limit == 0 {
            50
        } else {
            limit.min(MAX_LIST_MESSAGES_LIMIT)
        } as i64;
        let fetch_limit = page_limit + 1;

        let rows = if let Some(before_id) = before_message_id.filter(|s| !s.is_empty()) {
            sqlx::query(
                "SELECT m.id, m.channel_id, m.author_id, u.display_name AS author_name, \
                        m.content, m.reply_to_id, m.created_at_ms, m.edited_at_ms \
                 FROM messages m \
                 JOIN users u ON u.id = m.author_id \
                 WHERE m.channel_id = ?1 AND m.deleted_at_ms IS NULL AND m.id < ?2 \
                 ORDER BY m.id DESC LIMIT ?3",
            )
            .bind(channel_id)
            .bind(before_id)
            .bind(fetch_limit)
            .fetch_all(&self.pool)
            .await?
        } else {
            sqlx::query(
                "SELECT m.id, m.channel_id, m.author_id, u.display_name AS author_name, \
                        m.content, m.reply_to_id, m.created_at_ms, m.edited_at_ms \
                 FROM messages m \
                 JOIN users u ON u.id = m.author_id \
                 WHERE m.channel_id = ?1 AND m.deleted_at_ms IS NULL \
                 ORDER BY m.id DESC LIMIT ?2",
            )
            .bind(channel_id)
            .bind(fetch_limit)
            .fetch_all(&self.pool)
            .await?
        };

        let has_more = (rows.len() as i64) > page_limit;
        let mut messages = Vec::with_capacity(rows.len().min(page_limit as usize));
        for row in rows.into_iter().take(page_limit as usize) {
            let mut msg = row_to_chat_message(&row);
            msg.attachments = self.load_attachments(&msg.id).await?;
            msg.reactions = self.load_reactions(&msg.id).await?;
            messages.push(msg);
        }
        messages.reverse();
        Ok((messages, has_more))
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

    /// What the image blob `blob_hash` is, or `None` if it is not an image or was never
    /// inspected.
    pub async fn blob_image(&self, blob_hash: &str) -> Result<Option<BlobImageRow>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT mime_type, width, height, thumb_hash FROM blob_images WHERE blob_hash = ?1",
        )
        .bind(blob_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| {
            let width: i64 = r.get("width");
            let height: i64 = r.get("height");
            BlobImageRow {
                mime_type: r.get("mime_type"),
                width: width.clamp(0, i64::from(u32::MAX)) as u32,
                height: height.clamp(0, i64::from(u32::MAX)) as u32,
                thumb_hash: r.get("thumb_hash"),
            }
        }))
    }

    /// Hashes of every blob that a message attaches (files and their thumbnails), a user's
    /// avatar, or the server's avatar.
    pub async fn referenced_blob_hashes(&self) -> Result<HashSet<String>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT blob_hash AS hash FROM attachments \
             UNION SELECT thumb_hash FROM attachments WHERE thumb_hash IS NOT NULL \
             UNION SELECT avatar_blob_hash FROM users WHERE avatar_blob_hash IS NOT NULL \
             UNION SELECT avatar_blob_hash FROM server_metadata WHERE avatar_blob_hash IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(|r| r.get("hash")).collect())
    }

    /// `(image blob, thumbnail blob)` for every recorded image that has a thumbnail.
    pub async fn image_thumbnails(&self) -> Result<Vec<(String, String)>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT blob_hash, thumb_hash FROM blob_images WHERE thumb_hash IS NOT NULL",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| (r.get("blob_hash"), r.get("thumb_hash")))
            .collect())
    }

    /// Removes what is recorded about the image blobs `blob_hashes`, before they are deleted.
    pub async fn forget_blob_images(&self, blob_hashes: &[String]) -> Result<(), sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        for hash in blob_hashes {
            sqlx::query("DELETE FROM blob_images WHERE blob_hash = ?1")
                .bind(hash)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await
    }

    /// Records what the image blob `blob_hash` is; a record made meanwhile is kept.
    pub async fn insert_blob_image(
        &self,
        blob_hash: &str,
        image: &BlobImageRow,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT OR IGNORE INTO blob_images (blob_hash, mime_type, width, height, thumb_hash) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .bind(blob_hash)
        .bind(&image.mime_type)
        .bind(i64::from(image.width))
        .bind(i64::from(image.height))
        .bind(&image.thumb_hash)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    async fn load_message_by_id(
        &self,
        message_id: &str,
    ) -> Result<Option<ChatMessage>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT m.id, m.channel_id, m.author_id, u.display_name AS author_name, \
                    m.content, m.reply_to_id, m.created_at_ms, m.edited_at_ms \
             FROM messages m \
             JOIN users u ON u.id = m.author_id \
             WHERE m.id = ?1 AND m.deleted_at_ms IS NULL",
        )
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

fn row_to_chat_message(row: &sqlx::sqlite::SqliteRow) -> ChatMessage {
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

/// Ends `user_id`'s membership and drops their read markers.
async fn end_membership(conn: &mut SqliteConnection, user_id: &str) -> Result<(), MemberError> {
    // One statement, so two owners leaving at once cannot both see the other one stay.
    let left = sqlx::query(
        "UPDATE users SET left_at_ms = ?1 \
         WHERE id = ?2 AND left_at_ms IS NULL AND (role != ?3 OR EXISTS ( \
             SELECT 1 FROM users o \
             WHERE o.role = ?3 AND o.left_at_ms IS NULL AND o.id != ?2))",
    )
    .bind(unix_now_ms())
    .bind(user_id)
    .bind(Role::Owner as i32)
    .execute(&mut *conn)
    .await?;
    if left.rows_affected() == 0 {
        return Err(unchanged_member_error(conn, user_id).await?);
    }
    sqlx::query("DELETE FROM read_states WHERE user_id = ?1")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Why an update guarded against leaving the server without an owner changed nothing for
/// `user_id`: they are not a member, or they are its last owner.
async fn unchanged_member_error(
    conn: &mut SqliteConnection,
    user_id: &str,
) -> Result<MemberError, sqlx::Error> {
    let still_member: Option<String> =
        sqlx::query_scalar("SELECT id FROM users WHERE id = ?1 AND left_at_ms IS NULL")
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(match still_member {
        Some(_) => MemberError::LastOwner,
        None => MemberError::NotMember,
    })
}

fn generate_invite_code() -> String {
    let mut raw = [0u8; 16];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

pub fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn unix_now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

fn row_to_user(row: &sqlx::sqlite::SqliteRow) -> UserRow {
    let role_i32: i32 = row.get("role");
    UserRow {
        id: row.get("id"),
        public_key: row.get("public_key"),
        display_name: row.get("display_name"),
        role: Role::try_from(role_i32).unwrap_or(Role::Member),
        created_at_ms: row.get("created_at_ms"),
        avatar_hash: row.get("avatar_blob_hash"),
    }
}

fn row_to_channel(row: &sqlx::sqlite::SqliteRow) -> ChannelRow {
    let kind_i32: i32 = row.get("kind");
    let bitrate: i64 = row.get("bitrate_cap_kbps");
    let afk_timeout: i64 = row.get("afk_timeout_secs");
    ChannelRow {
        id: row.get("id"),
        name: row.get("name"),
        kind: ChannelKind::try_from(kind_i32).unwrap_or(ChannelKind::ChannelText),
        position: row.get("position"),
        bitrate_cap_kbps: bitrate.max(0) as u32,
        afk_timeout_secs: afk_timeout.clamp(0, i64::from(u32::MAX)) as u32,
    }
}

fn row_to_invite(row: &sqlx::sqlite::SqliteRow) -> InviteRow {
    let role_i32: i32 = row.get("role");
    let max_uses: i64 = row.get("max_uses");
    let uses: i64 = row.get("uses");
    InviteRow {
        code: row.get("code"),
        role: Role::try_from(role_i32).unwrap_or(Role::Member),
        max_uses: max_uses.max(0) as u32,
        uses: uses.max(0) as u32,
        expires_at_ms: row.get("expires_at_ms"),
        created_by: row.get("created_by"),
        created_at_ms: row.get("created_at_ms"),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn defaults_and_single_use_invite_redemption() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("entmoot.db"))
            .await
            .unwrap();

        let bootstrap = db.ensure_defaults().await.unwrap().expect("owner invite");
        assert_eq!(bootstrap.role, Role::Owner);
        assert_eq!(bootstrap.max_uses, 1);

        let channels = db.list_channels().await.unwrap();
        assert_eq!(channels.len(), 2);
        assert_eq!(channels[0].name, "general");
        assert_eq!(channels[1].name, "Lounge");

        // First user claims bootstrap owner invite.
        let owner = db
            .register_user_with_invite(&[1u8; 32], "Pontus", &bootstrap.code)
            .await
            .unwrap()
            .expect("owner registration");
        assert_eq!(owner.role, Role::Owner);
        assert_eq!(owner.display_name, "Pontus");

        // Second user attempting to reuse the single-use invite must fail as exhausted.
        let err = db
            .register_user_with_invite(&[2u8; 32], "Intruder", &bootstrap.code)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, AuthErrorCode::AuthErrorInviteExhausted);

        // Unknown invite code must fail as invalid.
        let err = db
            .register_user_with_invite(&[3u8; 32], "Bob", "does-not-exist")
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err, AuthErrorCode::AuthErrorInvalidInvite);

        // Once users exist, ensure_defaults does not mint another owner invite.
        assert!(db.ensure_defaults().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn members_leave_keeping_their_messages_and_rejoin_with_an_invite() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("entmoot.db"))
            .await
            .unwrap();
        let bootstrap = db.ensure_defaults().await.unwrap().unwrap();
        let owner = db
            .register_user_with_invite(&[1u8; 32], "Owner", &bootstrap.code)
            .await
            .unwrap()
            .unwrap();
        let invite = db.create_invite(Role::Admin, None, 0, 0).await.unwrap();
        let bob = db
            .register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
            .await
            .unwrap()
            .unwrap();
        let general = db.list_channels().await.unwrap().remove(0);
        let msg = db
            .create_message(&general.id, &bob.id, "bye", None, &[])
            .await
            .unwrap();
        db.mark_read(&bob.id, &general.id, &msg.id).await.unwrap();

        // The last owner cannot leave.
        assert!(matches!(
            db.leave_server(&owner.id).await,
            Err(MemberError::LastOwner)
        ));

        db.leave_server(&bob.id).await.unwrap();
        db.leave_server(&bob.id).await.unwrap();
        let members: Vec<String> = db
            .list_users()
            .await
            .unwrap()
            .into_iter()
            .map(|u| u.id)
            .collect();
        assert_eq!(members, std::slice::from_ref(&owner.id));
        assert!(db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().is_none());
        assert!(db.list_read_states(&bob.id).await.unwrap().is_empty());
        let (messages, _) = db.list_messages(&general.id, None, 10).await.unwrap();
        assert_eq!(messages[0].author_name, "Bob");

        // Coming back takes an invite and gives back the same user, in the invite's role.
        let invite = db.create_invite(Role::Member, None, 1, 0).await.unwrap();
        let back = db
            .register_user_with_invite(&[2u8; 32], "Robert", &invite.code)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(back.id, bob.id);
        assert_eq!(back.created_at_ms, bob.created_at_ms);
        let found = db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().unwrap();
        assert_eq!(
            (found.id, found.display_name.as_str(), found.role),
            (bob.id.clone(), "Robert", Role::Member)
        );

        // A member registering again changes nothing and leaves the invite unused.
        let invite = db.create_invite(Role::Owner, None, 1, 0).await.unwrap();
        assert_eq!(
            db.register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
                .await
                .unwrap()
                .unwrap_err(),
            AuthErrorCode::AuthErrorInternal
        );
        let found = db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().unwrap();
        assert_eq!(found.role, Role::Member);

        // With a second owner, the first may leave; then the second is the last one.
        let co_owner = db
            .register_user_with_invite(&[3u8; 32], "Co", &invite.code)
            .await
            .unwrap()
            .unwrap();
        db.leave_server(&owner.id).await.unwrap();
        assert!(matches!(
            db.leave_server(&co_owner.id).await,
            Err(MemberError::LastOwner)
        ));
    }

    /// A database with its first owner, who joined with the bootstrap invite and key `[1; 32]`.
    async fn db_with_owner(dir: &Path) -> (Database, UserRow) {
        let db = Database::open(&dir.join("entmoot.db")).await.unwrap();
        let bootstrap = db.ensure_defaults().await.unwrap().unwrap();
        let owner = db
            .register_user_with_invite(&[1u8; 32], "Owner", &bootstrap.code)
            .await
            .unwrap()
            .unwrap();
        (db, owner)
    }

    #[tokio::test]
    async fn removed_members_rejoin_with_an_invite_unless_banned() {
        let dir = tempdir().unwrap();
        let (db, owner) = db_with_owner(dir.path()).await;
        let invite = db.create_invite(Role::Member, None, 0, 0).await.unwrap();
        let bob = db
            .register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
            .await
            .unwrap()
            .unwrap();

        // Removed without a ban, Bob is no member until an invite brings him back.
        db.remove_member(&bob.id, &owner.id, false).await.unwrap();
        assert!(db.find_user_by_id(&bob.id).await.unwrap().is_none());
        assert!(matches!(
            db.remove_member(&bob.id, &owner.id, false).await,
            Err(MemberError::NotMember)
        ));
        assert!(db.list_bans().await.unwrap().is_empty());
        db.register_user_with_invite(&[2u8; 32], "Bob", &invite.code)
            .await
            .unwrap()
            .unwrap();

        // Banned, no invite brings him back, and trying does not use the invite up.
        db.remove_member(&bob.id, &owner.id, true).await.unwrap();
        let single_use = db.create_invite(Role::Member, None, 1, 0).await.unwrap();
        assert_eq!(
            db.register_user_with_invite(&[2u8; 32], "Bob", &single_use.code)
                .await
                .unwrap()
                .unwrap_err(),
            AuthErrorCode::AuthErrorBanned
        );
        assert_eq!(
            db.find_invite(&single_use.code)
                .await
                .unwrap()
                .unwrap()
                .uses,
            0
        );
        let bans = db.list_bans().await.unwrap();
        assert_eq!(bans.len(), 1);
        assert_eq!(
            (
                bans[0].user_id.as_str(),
                bans[0].display_name.as_str(),
                bans[0].public_key.as_slice(),
                bans[0].banned_by.as_deref(),
            ),
            (
                bob.id.as_str(),
                "Bob",
                &[2u8; 32][..],
                Some(owner.id.as_str())
            )
        );

        // Unbanned, he still needs an invite, and the same one now works.
        assert!(db.unban(&bob.id).await.unwrap());
        assert!(!db.unban(&bob.id).await.unwrap());
        assert!(db.find_user_by_pubkey(&[2u8; 32]).await.unwrap().is_none());
        let back = db
            .register_user_with_invite(&[2u8; 32], "Bob", &single_use.code)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(back.id, bob.id);

        // The last owner cannot be removed, even by another member's request.
        assert!(matches!(
            db.remove_member(&owner.id, &bob.id, true).await,
            Err(MemberError::LastOwner)
        ));
        assert!(db.list_bans().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn roles_change_but_the_server_keeps_an_owner() {
        let dir = tempdir().unwrap();
        let (db, owner) = db_with_owner(dir.path()).await;
        let invite = db.create_invite(Role::Owner, None, 0, 0).await.unwrap();
        let co = db
            .register_user_with_invite(&[2u8; 32], "Co", &invite.code)
            .await
            .unwrap()
            .unwrap();

        let demoted = db.set_member_role(&co.id, Role::Admin).await.unwrap();
        assert_eq!(
            (demoted.id.as_str(), demoted.role),
            (co.id.as_str(), Role::Admin)
        );
        assert_eq!(
            db.find_user_by_id(&co.id).await.unwrap().unwrap().role,
            Role::Admin
        );

        // The only owner keeps the role; once there is another, they may give it up.
        assert!(matches!(
            db.set_member_role(&owner.id, Role::Member).await,
            Err(MemberError::LastOwner)
        ));
        db.set_member_role(&co.id, Role::Owner).await.unwrap();
        db.set_member_role(&owner.id, Role::Member).await.unwrap();
        assert!(matches!(
            db.set_member_role(&co.id, Role::Admin).await,
            Err(MemberError::LastOwner)
        ));
        // Making the last owner an owner again changes nothing and is allowed.
        db.set_member_role(&co.id, Role::Owner).await.unwrap();

        db.leave_server(&owner.id).await.unwrap();
        assert!(matches!(
            db.set_member_role(&owner.id, Role::Admin).await,
            Err(MemberError::NotMember)
        ));
    }

    #[tokio::test]
    async fn usable_invites_are_listed_up_to_a_role_and_revoked_ones_stop_working() {
        let dir = tempdir().unwrap();
        let (db, owner) = db_with_owner(dir.path()).await;
        let member = db
            .create_invite(Role::Member, Some(&owner.id), 0, 3600)
            .await
            .unwrap();
        let admin = db.create_invite(Role::Admin, None, 2, 0).await.unwrap();
        let owners = db.create_invite(Role::Owner, None, 1, 0).await.unwrap();
        let used_up = db.create_invite(Role::Member, None, 1, 0).await.unwrap();
        db.register_user_with_invite(&[2u8; 32], "Bob", &used_up.code)
            .await
            .unwrap()
            .unwrap();
        let expired = db.create_invite(Role::Member, None, 0, 0).await.unwrap();
        sqlx::query("UPDATE invites SET expires_at_ms = 1 WHERE code = ?1")
            .bind(&expired.code)
            .execute(&db.pool)
            .await
            .unwrap();

        let codes = |invites: Vec<InviteRow>| -> HashSet<String> {
            invites.into_iter().map(|i| i.code).collect()
        };
        assert_eq!(
            codes(db.list_invites(Role::Admin).await.unwrap()),
            HashSet::from([member.code.clone(), admin.code.clone()])
        );
        assert_eq!(
            codes(db.list_invites(Role::Owner).await.unwrap()),
            HashSet::from([member.code.clone(), admin.code.clone(), owners.code.clone()])
        );
        let listed = db.find_invite(&member.code).await.unwrap().unwrap();
        assert_eq!(listed.created_by.as_deref(), Some(owner.id.as_str()));
        assert!(listed.expires_at_ms.is_some());

        assert!(db.delete_invite(&member.code).await.unwrap());
        assert!(!db.delete_invite(&member.code).await.unwrap());
        assert_eq!(
            db.register_user_with_invite(&[3u8; 32], "Carol", &member.code)
                .await
                .unwrap()
                .unwrap_err(),
            AuthErrorCode::AuthErrorInvalidInvite
        );
    }

    fn names(channels: &[ChannelRow], kind: ChannelKind) -> Vec<&str> {
        channels
            .iter()
            .filter(|c| c.kind == kind)
            .map(|c| c.name.as_str())
            .collect()
    }

    #[tokio::test]
    async fn channels_are_renamed_moved_and_deleted_with_their_messages() {
        let dir = tempdir().unwrap();
        let db = Database::open(&dir.path().join("entmoot.db"))
            .await
            .unwrap();
        let invite = db.ensure_defaults().await.unwrap().unwrap();
        let owner = db
            .register_user_with_invite(&[1u8; 32], "Owner", &invite.code)
            .await
            .unwrap()
            .unwrap();
        let general = db.list_channels().await.unwrap().remove(0);
        let a = db
            .create_channel("a", ChannelKind::ChannelText, 0)
            .await
            .unwrap();
        let b = db
            .create_channel("b", ChannelKind::ChannelText, 0)
            .await
            .unwrap();

        // Rename and move `b` to the top; the voice channel stays where it is.
        let moved = db
            .update_channel(
                &b.id,
                &ChannelChanges {
                    name: Some("bee".into()),
                    position: Some(0),
                    ..ChannelChanges::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!((moved.name.as_str(), moved.position), ("bee", 0));
        let channels = db.list_channels().await.unwrap();
        assert_eq!(
            names(&channels, ChannelKind::ChannelText),
            ["bee", "general", "a"]
        );
        assert_eq!(names(&channels, ChannelKind::ChannelVoice), ["Lounge"]);

        // A position past the end moves the channel last.
        let moved = db
            .update_channel(
                &b.id,
                &ChannelChanges {
                    position: Some(99),
                    ..ChannelChanges::default()
                },
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(moved.position, 2);
        let channels = db.list_channels().await.unwrap();
        assert_eq!(
            names(&channels, ChannelKind::ChannelText),
            ["general", "a", "bee"]
        );

        // A server has one AFK channel: picking another takes the role from the first.
        let lounge = channels
            .iter()
            .find(|c| c.kind == ChannelKind::ChannelVoice)
            .unwrap()
            .clone();
        let afk = db
            .create_channel("AFK", ChannelKind::ChannelVoice, 64)
            .await
            .unwrap();
        let set_afk = |secs| ChannelChanges {
            afk_timeout_secs: Some(secs),
            ..ChannelChanges::default()
        };
        db.update_channel(&lounge.id, &set_afk(300)).await.unwrap();
        let moved = db.update_channel(&afk.id, &set_afk(900)).await.unwrap();
        assert_eq!(moved.unwrap().afk_timeout_secs, 900);
        let afk_channels = |channels: &[ChannelRow]| -> Vec<(String, u32)> {
            channels
                .iter()
                .filter(|c| c.afk_timeout_secs > 0)
                .map(|c| (c.name.clone(), c.afk_timeout_secs))
                .collect()
        };
        assert_eq!(
            afk_channels(&db.list_channels().await.unwrap()),
            [("AFK".to_string(), 900)]
        );
        db.update_channel(&afk.id, &set_afk(0)).await.unwrap();
        assert!(afk_channels(&db.list_channels().await.unwrap()).is_empty());

        assert!(
            db.update_channel("missing", &ChannelChanges::default())
                .await
                .unwrap()
                .is_none()
        );

        // Deleting a channel takes its messages and read markers with it.
        let msg = db
            .create_message(&general.id, &owner.id, "hello", None, &[])
            .await
            .unwrap();
        db.mark_read(&owner.id, &general.id, &msg.id).await.unwrap();
        let deleted = db.delete_channel(&general.id).await.unwrap().unwrap();
        assert_eq!(deleted.name, "general");
        assert!(db.delete_channel(&general.id).await.unwrap().is_none());
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(remaining, 0);
        assert!(db.list_read_states(&owner.id).await.unwrap().is_empty());
        assert!(matches!(
            db.list_messages(&general.id, None, 10).await,
            Err(ChatDbError::NotFound(_))
        ));
        assert!(db.find_channel_by_id(&a.id).await.unwrap().is_some());
    }
}
