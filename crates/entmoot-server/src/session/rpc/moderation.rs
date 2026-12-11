//! Admin requests: removing and banning members, giving them roles, and managing invites.
//!
//! Permissions are checked against the caller's role now, not the one they authenticated with,
//! so a demoted Admin loses these requests at once.

use entmoot_proto::wire::server_envelope::Payload as Reply;
use entmoot_proto::wire::{
    BanInfo, InviteInfo, ListBansResponse, ListInvitesResponse, RemoveMemberRequest,
    RemoveMemberResponse, RevokeInviteRequest, RevokeInviteResponse, Role, SetMemberRoleRequest,
    SetMemberRoleResponse, UnbanRequest, UnbanResponse,
};
use tracing::{debug, info, warn};

use super::members::can_invite_as;
use super::{RpcCtx, db_err_payload, error_payload, is_admin_or_owner};
use crate::db::{BanRow, InviteRow, MemberError, UserRow};
use crate::presence::Removal;

impl RpcCtx<'_> {
    /// Removes another member from the server, and bans them with `ban`.
    pub(super) async fn remove_member(&self, req: RemoveMemberRequest) -> Reply {
        let actor = self.user;
        let target = match self.managed_member(&req.user_id, "remove").await {
            Ok((_, target)) => target,
            Err(reply) => return *reply,
        };
        match self
            .state
            .db
            .remove_member(&target.id, &actor.id, req.ban)
            .await
        {
            Ok(()) => {
                info!(
                    user_id = %actor.id,
                    target_user_id = %target.id,
                    banned = req.ban,
                    "removed member from the server"
                );
                let removal = Removal {
                    by_user_id: actor.id.clone(),
                    banned: req.ban,
                };
                self.state
                    .roster
                    .member_left(&target.id, Some(removal))
                    .await;
                Reply::RemoveMember(RemoveMemberResponse {})
            }
            Err(e) => member_err_payload(&actor.id, "remove member", e),
        }
    }

    /// Gives another member a role.
    pub(super) async fn set_member_role(&self, req: SetMemberRoleRequest) -> Reply {
        let actor = self.user;
        let Ok(role) = Role::try_from(req.role) else {
            debug!(user_id = %actor.id, role = req.role, "rejected an unknown role");
            return error_payload("INVALID_ARGUMENT", "unknown role");
        };
        let (actor_role, target) = match self.managed_member(&req.user_id, "change roles").await {
            Ok(found) => found,
            Err(reply) => return *reply,
        };
        if !can_invite_as(actor_role, role) {
            warn!(
                user_id = %actor.id,
                target_user_id = %target.id,
                ?role,
                "refused to give a role above the caller's"
            );
            return error_payload("FORBIDDEN", "only owners can make people owners");
        }
        if target.role == role {
            let online = self.state.roster.is_online(&target.id).await;
            return Reply::SetMemberRole(SetMemberRoleResponse {
                user: Some(target.to_wire(online)),
            });
        }
        match self.state.db.set_member_role(&target.id, role).await {
            Ok(changed) => {
                info!(
                    user_id = %actor.id,
                    target_user_id = %target.id,
                    from = ?target.role,
                    to = ?role,
                    "changed member role"
                );
                let user = self.state.roster.set_role(changed.to_wire(false)).await;
                Reply::SetMemberRole(SetMemberRoleResponse { user: Some(user) })
            }
            Err(e) => member_err_payload(&actor.id, "set member role", e),
        }
    }

    /// The invites that can still be used, up to the caller's role.
    pub(super) async fn list_invites(&self) -> Reply {
        let role = match self.admin_role("list invites").await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        match self.state.db.list_invites(role).await {
            Ok(invites) => Reply::ListInvites(ListInvitesResponse {
                invites: invites.into_iter().map(invite_to_wire).collect(),
                public_host: self.state.public_host.clone(),
                public_port: u32::from(self.state.public_port),
            }),
            Err(e) => db_err_payload(&self.user.id, "list invites", e),
        }
    }

    /// Deletes an invite the caller could have created.
    pub(super) async fn revoke_invite(&self, req: RevokeInviteRequest) -> Reply {
        let actor = self.user;
        let role = match self.admin_role("revoke invites").await {
            Ok(role) => role,
            Err(reply) => return *reply,
        };
        let invite = match self.state.db.find_invite(&req.code).await {
            Ok(Some(invite)) => invite,
            Ok(None) => return error_payload("NOT_FOUND", "no such invite"),
            Err(e) => return db_err_payload(&actor.id, "revoke invite", e),
        };
        if !can_invite_as(role, invite.role) {
            warn!(user_id = %actor.id, invite_role = ?invite.role, "refused to revoke an owner invite");
            return error_payload("FORBIDDEN", "only owners can revoke invites for owners");
        }
        match self.state.db.delete_invite(&req.code).await {
            Ok(true) => {
                info!(user_id = %actor.id, invite_role = ?invite.role, "revoked invite");
                Reply::RevokeInvite(RevokeInviteResponse {})
            }
            Ok(false) => error_payload("NOT_FOUND", "no such invite"),
            Err(e) => db_err_payload(&actor.id, "revoke invite", e),
        }
    }

    /// Everyone banned from the server.
    pub(super) async fn list_bans(&self) -> Reply {
        if let Err(reply) = self.admin_role("list bans").await {
            return *reply;
        }
        match self.state.db.list_bans().await {
            Ok(bans) => Reply::ListBans(ListBansResponse {
                bans: bans.into_iter().map(ban_to_wire).collect(),
            }),
            Err(e) => db_err_payload(&self.user.id, "list bans", e),
        }
    }

    /// Lifts a ban.
    pub(super) async fn unban(&self, req: UnbanRequest) -> Reply {
        let actor = self.user;
        if let Err(reply) = self.admin_role("unban").await {
            return *reply;
        }
        match self.state.db.unban(&req.user_id).await {
            Ok(true) => {
                info!(user_id = %actor.id, target_user_id = %req.user_id, "lifted ban");
                Reply::Unban(UnbanResponse {})
            }
            Ok(false) => error_payload("NOT_FOUND", "that person is not banned"),
            Err(e) => db_err_payload(&actor.id, "unban", e),
        }
    }

    /// The caller's role, if they are an Admin or Owner; else the reply refusing to `action`.
    async fn admin_role(&self, action: &'static str) -> Result<Role, Box<Reply>> {
        let role = self.current_role().await?;
        if !is_admin_or_owner(role) {
            warn!(user_id = %self.user.id, action, "non-admin attempted a moderation request");
            return Err(Box::new(error_payload(
                "FORBIDDEN",
                format!("only admins and owners can {action}"),
            )));
        }
        Ok(role)
    }

    /// The caller's role and the member `user_id`, if the caller may `action` them (see
    /// [`can_manage`]); else the reply refusing it.
    async fn managed_member(
        &self,
        user_id: &str,
        action: &'static str,
    ) -> Result<(Role, UserRow), Box<Reply>> {
        let actor = self.user;
        let role = self.admin_role(action).await?;
        if user_id == actor.id {
            return Err(Box::new(error_payload(
                "INVALID_ARGUMENT",
                "you cannot do that to yourself",
            )));
        }
        let target = match self.state.db.find_user_by_id(user_id).await {
            Ok(Some(target)) => target,
            Ok(None) => return Err(Box::new(error_payload("NOT_FOUND", "no such member"))),
            Err(e) => return Err(Box::new(db_err_payload(&actor.id, action, e))),
        };
        if !can_manage(role, target.role) {
            warn!(
                user_id = %actor.id,
                target_user_id = %target.id,
                target_role = ?target.role,
                action,
                "admin attempted to manage an admin or owner"
            );
            return Err(Box::new(error_payload(
                "FORBIDDEN",
                "admins can only manage members, not other admins or owners",
            )));
        }
        Ok((role, target))
    }
}

/// Whether someone with `actor`'s role may remove someone with `target`'s role or change it:
/// Owners anyone, Admins only Members.
fn can_manage(actor: Role, target: Role) -> bool {
    match actor {
        Role::Owner => true,
        Role::Admin => target == Role::Member,
        Role::Member => false,
    }
}

fn member_err_payload(user_id: &str, request: &'static str, err: MemberError) -> Reply {
    match err {
        MemberError::NotMember => error_payload("NOT_FOUND", "no such member"),
        MemberError::LastOwner => {
            warn!(%user_id, request, "refused to leave the server without an owner");
            error_payload("FORBIDDEN", "the server's last owner must stay an owner")
        }
        MemberError::Sqlx(e) => db_err_payload(user_id, request, e),
    }
}

fn invite_to_wire(invite: InviteRow) -> InviteInfo {
    InviteInfo {
        code: invite.code,
        role: invite.role as i32,
        max_uses: invite.max_uses,
        uses: invite.uses,
        expires_at_ms: invite.expires_at_ms,
        created_by_user_id: invite.created_by,
        created_at_ms: invite.created_at_ms,
    }
}

fn ban_to_wire(ban: BanRow) -> BanInfo {
    BanInfo {
        user_id: ban.user_id,
        display_name: ban.display_name,
        public_key: ban.public_key,
        banned_by_user_id: ban.banned_by,
        banned_at_ms: ban.banned_at_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owners_manage_anyone_and_admins_only_members() {
        use Role::{Admin, Member, Owner};
        assert!(can_manage(Owner, Owner));
        assert!(can_manage(Owner, Admin));
        assert!(can_manage(Admin, Member));
        assert!(!can_manage(Admin, Admin));
        assert!(!can_manage(Admin, Owner));
        assert!(!can_manage(Member, Member));
    }
}
