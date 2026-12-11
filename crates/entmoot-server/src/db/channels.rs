//! Text and voice channel persistence queries.

use entmoot_proto::wire::{ChannelInfo, ChannelKind};
use sqlx::Row;
use ulid::Ulid;

use super::{Database, unix_now_ms};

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

impl Database {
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
