//! SQLite persistence layer for users, channels, invites, chat, and blob metadata.

mod blobs;
mod channels;
mod chat;
mod invites;
mod search;
mod soundboard;
mod users;

#[cfg(test)]
mod tests;

use std::fs;
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use entmoot_proto::wire::{ChannelKind, Role};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use ulid::Generator as UlidGenerator;

pub use self::blobs::BlobImageRow;
pub use self::channels::{ChannelChanges, ChannelRow};
pub use self::chat::{
    AttachmentDraft, ChatDbError, HistoryPage, MAX_EMOJI_CHARS, MAX_LIST_MESSAGES_LIMIT,
    MAX_MESSAGE_CHARS,
};
pub use self::invites::InviteRow;
pub use self::search::MAX_SEARCH_QUERY_CHARS;
pub use self::soundboard::SoundboardSoundRow;
pub use self::users::{AvatarRow, BanRow, MemberError, UserRow};

use self::invites::row_to_invite;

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
