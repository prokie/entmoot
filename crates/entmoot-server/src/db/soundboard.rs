//! Soundboard clip persistence.

use entmoot_proto::wire::SoundboardSoundInfo;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

use super::{Database, unix_now_ms};

/// One soundboard clip stored on the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoundboardSoundRow {
    pub id: String,
    pub name: String,
    pub blob_hash: String,
    pub duration_ms: u32,
    pub created_by: Option<String>,
    pub created_at_ms: i64,
    /// Emoji shown with the clip; empty when it has none.
    pub emoji: String,
}

impl SoundboardSoundRow {
    pub fn to_wire(&self) -> SoundboardSoundInfo {
        SoundboardSoundInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            blob_hash: self.blob_hash.clone(),
            duration_ms: self.duration_ms,
            created_by_user_id: self.created_by.clone(),
            created_at_ms: self.created_at_ms,
            emoji: self.emoji.clone(),
        }
    }
}

impl Database {
    /// Lists all soundboard clips ordered by name (case-insensitive) then creation time.
    pub async fn list_soundboard_sounds(&self) -> Result<Vec<SoundboardSoundRow>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT id, name, blob_hash, duration_ms, created_by, created_at_ms, emoji \
             FROM soundboard_sounds \
             ORDER BY LOWER(name) ASC, created_at_ms ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.iter().map(row_to_soundboard_sound).collect())
    }

    /// Returns the number of soundboard clips currently stored.
    pub async fn count_soundboard_sounds(&self) -> Result<usize, sqlx::Error> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_sounds")
            .fetch_one(&self.pool)
            .await?;
        Ok(count.max(0) as usize)
    }

    /// Finds a single soundboard clip by its ID.
    pub async fn find_soundboard_sound(
        &self,
        sound_id: &str,
    ) -> Result<Option<SoundboardSoundRow>, sqlx::Error> {
        let row = sqlx::query(
            "SELECT id, name, blob_hash, duration_ms, created_by, created_at_ms, emoji \
             FROM soundboard_sounds WHERE id = ?1",
        )
        .bind(sound_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.as_ref().map(row_to_soundboard_sound))
    }

    /// Inserts a new soundboard clip and returns the stored row.
    pub async fn create_soundboard_sound(
        &self,
        name: &str,
        emoji: &str,
        blob_hash: &str,
        duration_ms: u32,
        created_by: &str,
    ) -> Result<SoundboardSoundRow, sqlx::Error> {
        let id = self.next_monotonic_ulid();
        let created_at_ms = unix_now_ms();
        sqlx::query(
            "INSERT INTO soundboard_sounds \
             (id, name, blob_hash, duration_ms, created_by, created_at_ms, emoji) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(&id)
        .bind(name)
        .bind(blob_hash)
        .bind(i64::from(duration_ms))
        .bind(created_by)
        .bind(created_at_ms)
        .bind(emoji)
        .execute(&self.pool)
        .await?;

        Ok(SoundboardSoundRow {
            id,
            name: name.to_string(),
            blob_hash: blob_hash.to_string(),
            duration_ms,
            created_by: Some(created_by.to_string()),
            created_at_ms,
            emoji: emoji.to_string(),
        })
    }

    /// Renames a soundboard clip and returns the updated row, or `None` if it does not exist.
    pub async fn rename_soundboard_sound(
        &self,
        sound_id: &str,
        name: &str,
    ) -> Result<Option<SoundboardSoundRow>, sqlx::Error> {
        let res = sqlx::query("UPDATE soundboard_sounds SET name = ?2 WHERE id = ?1")
            .bind(sound_id)
            .bind(name)
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Ok(None);
        }
        self.find_soundboard_sound(sound_id).await
    }

    /// Sets a soundboard clip's emoji (empty for none) and returns the updated row, or `None` if
    /// it does not exist.
    pub async fn set_soundboard_sound_emoji(
        &self,
        sound_id: &str,
        emoji: &str,
    ) -> Result<Option<SoundboardSoundRow>, sqlx::Error> {
        let res = sqlx::query("UPDATE soundboard_sounds SET emoji = ?2 WHERE id = ?1")
            .bind(sound_id)
            .bind(emoji)
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Ok(None);
        }
        self.find_soundboard_sound(sound_id).await
    }

    /// Deletes a soundboard clip by ID and returns it if it existed.
    pub async fn delete_soundboard_sound(
        &self,
        sound_id: &str,
    ) -> Result<Option<SoundboardSoundRow>, sqlx::Error> {
        let Some(existing) = self.find_soundboard_sound(sound_id).await? else {
            return Ok(None);
        };
        let res = sqlx::query("DELETE FROM soundboard_sounds WHERE id = ?1")
            .bind(sound_id)
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Ok(None);
        }
        Ok(Some(existing))
    }
}

fn row_to_soundboard_sound(row: &SqliteRow) -> SoundboardSoundRow {
    let duration: i64 = row.get("duration_ms");
    SoundboardSoundRow {
        id: row.get("id"),
        name: row.get("name"),
        blob_hash: row.get("blob_hash"),
        duration_ms: duration.clamp(0, i64::from(u32::MAX)) as u32,
        created_by: row.get("created_by"),
        created_at_ms: row.get("created_at_ms"),
        emoji: row.get("emoji"),
    }
}
