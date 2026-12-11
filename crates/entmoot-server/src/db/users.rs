//! User, avatar, membership, role, and ban queries.

use entmoot_proto::wire::{Role, UserInfo};
use sqlx::{Row, SqliteConnection};

use super::{Database, unix_now_ms};

/// A member's avatar and the uploaded image it was made from (see [`Database::avatar`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AvatarRow {
    /// The avatar's blob.
    pub avatar_hash: Option<String>,
    /// The uploaded image's blob, which may since have been deleted.
    pub source_hash: Option<String>,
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

impl Database {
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
