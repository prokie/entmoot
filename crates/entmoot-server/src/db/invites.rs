//! Invite management and atomic invite-based user registration.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use entmoot_proto::wire::{AuthErrorCode, Role};
use rand::Rng;
use sqlx::Row;
use ulid::Ulid;

use super::{Database, UserRow, unix_now_ms};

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

impl Database {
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
}

fn generate_invite_code() -> String {
    let mut raw = [0u8; 16];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

pub(super) fn row_to_invite(row: &sqlx::sqlite::SqliteRow) -> InviteRow {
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
