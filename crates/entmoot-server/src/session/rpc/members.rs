//! Member requests: the member list, names and avatars, invites, and leaving the server.

use entmoot_proto::is_valid_display_name;
use entmoot_proto::wire::server_envelope::Payload as Reply;
use entmoot_proto::wire::{
    CreateInviteRequest, CreateInviteResponse, LeaveServerResponse, ListUsersResponse, Role,
    SetAvatarRequest, SetAvatarResponse, SetDisplayNameRequest, SetDisplayNameResponse,
    SetServerAvatarRequest, SetServerAvatarResponse,
};
use tracing::{debug, info, warn};

use super::{RpcCtx, db_err_payload, error_payload, is_admin_or_owner};
use crate::avatars::{self, AvatarError};
use crate::db::MemberError;
use crate::session::build_user_list;

impl RpcCtx<'_> {
    pub(super) async fn list_users(&self) -> Reply {
        match build_user_list(self.state, None).await {
            Ok(users) => Reply::ListUsers(ListUsersResponse { users }),
            Err(e) => db_err_payload(&self.user.id, "list users", e),
        }
    }

    /// Renames the caller, then tells every client and the caller's voice room.
    pub(super) async fn set_display_name(&self, req: SetDisplayNameRequest) -> Reply {
        let (state, user) = (self.state, self.user);
        let name = req.display_name.trim();
        if !is_valid_display_name(name) {
            debug!(user_id = %user.id, "rejected invalid display name");
            return error_payload("INVALID_ARGUMENT", "display name must be 1..=32 characters");
        }
        if let Err(e) = state.db.update_display_name(&user.id, name).await {
            return db_err_payload(&user.id, "set display name", e);
        }
        info!(user_id = %user.id, display_name = %name, "display name changed");
        state.roster.set_display_name(&user.id, name).await;
        state.sfu.rename_peer(&user.id, name).await;
        Reply::SetDisplayName(SetDisplayNameResponse {
            display_name: name.to_string(),
        })
    }

    pub(super) async fn set_avatar(&self, req: SetAvatarRequest) -> Reply {
        let (state, user) = (self.state, self.user);
        match avatars::set_avatar(&state.blobs, &state.db, &user.id, req.image_hash.as_deref())
            .await
        {
            Ok(change) => {
                if change.changed {
                    info!(user_id = %user.id, avatar = ?change.avatar_hash, "avatar changed");
                    state
                        .roster
                        .set_avatar(&user.id, change.avatar_hash.clone())
                        .await;
                }
                Reply::SetAvatar(SetAvatarResponse {
                    avatar_hash: change.avatar_hash,
                })
            }
            Err(e) => avatar_err_payload(&user.id, e),
        }
    }

    pub(super) async fn set_server_avatar(&self, req: SetServerAvatarRequest) -> Reply {
        let (state, user) = (self.state, self.user);
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        if !is_admin_or_owner(role) {
            warn!(
                user_id = %user.id,
                ?role,
                "refused non-admin attempt to change server avatar"
            );
            return error_payload(
                "FORBIDDEN",
                "only admins and owners can change the server avatar",
            );
        }
        match avatars::set_server_avatar(&state.blobs, &state.db, req.image_hash.as_deref()).await {
            Ok(change) => {
                if change.changed {
                    info!(
                        user_id = %user.id,
                        avatar = ?change.avatar_hash,
                        "server avatar changed"
                    );
                    let _ = state.server_avatar_tx.send(change.avatar_hash.clone());
                }
                Reply::SetServerAvatar(SetServerAvatarResponse {
                    avatar_hash: change.avatar_hash,
                })
            }
            Err(e) => avatar_err_payload(&user.id, e),
        }
    }

    pub(super) async fn create_invite(&self, req: CreateInviteRequest) -> Reply {
        let (state, user) = (self.state, self.user);
        let role = match self.current_role().await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        // Everyone can invite people, but not into a higher role than their own.
        let requested_role = Role::try_from(req.role).unwrap_or(Role::Member);
        if !can_invite_as(role, requested_role) {
            warn!(
                user_id = %user.id,
                ?role,
                ?requested_role,
                "refused an invite for a higher role than the inviter's"
            );
            return error_payload(
                "FORBIDDEN",
                "you can only invite people as members or your own role",
            );
        }
        if !may_invite_for(role, req.expires_in_secs) {
            warn!(
                user_id = %user.id,
                ?role,
                expires_in_secs = req.expires_in_secs,
                "refused an invite lasting longer than members may make"
            );
            return error_payload(
                "FORBIDDEN",
                "only admins and owners can make invites that last longer than 24 hours",
            );
        }
        match state
            .db
            .create_invite(
                requested_role,
                Some(&user.id),
                req.max_uses,
                req.expires_in_secs,
            )
            .await
        {
            Ok(inv) => Reply::CreateInvite(CreateInviteResponse {
                code: inv.code,
                role: inv.role as i32,
                max_uses: inv.max_uses,
                expires_at_ms: inv.expires_at_ms,
                public_host: state.public_host.clone(),
                public_port: u32::from(state.public_port),
            }),
            Err(e) => db_err_payload(&user.id, "create invite", e),
        }
    }

    /// Removes the member. The control loop ends the session once the reply is queued.
    pub(super) async fn leave_server(&self) -> Reply {
        let user = self.user;
        match self.state.db.leave_server(&user.id).await {
            Ok(()) => {
                info!(user_id = %user.id, connection_id = self.connection_id, "member left the server");
                self.state.roster.member_left(&user.id, None).await;
                Reply::LeaveServer(LeaveServerResponse {})
            }
            // `leave_server` counts leaving again as done, so it never says this.
            Err(MemberError::NotMember) => Reply::LeaveServer(LeaveServerResponse {}),
            Err(MemberError::LastOwner) => {
                warn!(user_id = %user.id, "refused to let the server's last owner leave");
                error_payload(
                    "FORBIDDEN",
                    "the server's last owner cannot leave; invite another owner first",
                )
            }
            Err(MemberError::Sqlx(e)) => db_err_payload(&user.id, "leave server", e),
        }
    }
}

/// Whether someone with `inviter`'s role may create an invite that grants `invited`: anyone can
/// invite members, admins can also invite admins, and only owners can invite owners.
pub(super) fn can_invite_as(inviter: Role, invited: Role) -> bool {
    match invited {
        Role::Member => true,
        Role::Admin => is_admin_or_owner(inviter),
        Role::Owner => inviter == Role::Owner,
    }
}

/// The longest a Member's invite may last, in seconds.
const MEMBER_INVITE_MAX_SECS: u64 = 24 * 3600;

/// Whether someone with `inviter`'s role may create an invite lasting `expires_in_secs` (`0` =
/// forever): admins and owners for any time, members for at most [`MEMBER_INVITE_MAX_SECS`].
pub(super) fn may_invite_for(inviter: Role, expires_in_secs: u64) -> bool {
    is_admin_or_owner(inviter) || (1..=MEMBER_INVITE_MAX_SECS).contains(&expires_in_secs)
}

fn avatar_err_payload(user_id: &str, err: AvatarError) -> Reply {
    match err {
        AvatarError::InvalidHash(msg) => {
            debug!(%user_id, reason = %msg, "rejected avatar image hash");
            error_payload("INVALID_ARGUMENT", format!("image: {msg}"))
        }
        AvatarError::NotUploaded => error_payload("NOT_FOUND", "the image was not uploaded"),
        AvatarError::NotAnImage => {
            debug!(%user_id, "rejected avatar that is not an image");
            error_payload(
                "INVALID_ARGUMENT",
                "the avatar must be a PNG, JPEG, GIF or WebP image",
            )
        }
        AvatarError::QuotaExceeded => {
            warn!(%user_id, "no room under the blob quota for an avatar");
            error_payload("QUOTA_EXCEEDED", "the server has no room for more files")
        }
        AvatarError::Internal(e) => {
            warn!(%user_id, error = %e, "failed to set an avatar");
            error_payload("INTERNAL", "internal storage error")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invites_never_grant_a_higher_role_than_the_inviters() {
        use Role::{Admin, Member, Owner};
        assert!(can_invite_as(Member, Member));
        assert!(!can_invite_as(Member, Admin));
        assert!(!can_invite_as(Member, Owner));
        assert!(can_invite_as(Admin, Member));
        assert!(can_invite_as(Admin, Admin));
        assert!(!can_invite_as(Admin, Owner));
        assert!(can_invite_as(Owner, Owner));
    }

    #[test]
    fn only_admins_and_owners_make_invites_lasting_over_a_day() {
        use Role::{Admin, Member, Owner};
        assert!(may_invite_for(Member, 3600));
        assert!(may_invite_for(Member, MEMBER_INVITE_MAX_SECS));
        assert!(!may_invite_for(Member, MEMBER_INVITE_MAX_SECS + 1));
        assert!(!may_invite_for(Member, 0));
        for role in [Admin, Owner] {
            assert!(may_invite_for(role, 30 * MEMBER_INVITE_MAX_SECS));
            assert!(may_invite_for(role, 0));
        }
    }
}
