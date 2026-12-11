//! Admin actions on the viewed server: removing and banning members, changing roles, and
//! managing invites and bans.

use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::Role;

use super::chat::invite_address;
use super::{ActorState, ClientUpdate, ListedInvite};

impl ActorState {
    pub(super) async fn remove_member(&mut self, user_id: String, ban: bool) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        // The server tells everyone, us included, that the member left.
        if let Err(e) = conn.session.remove_member(user_id, ban).await {
            let action = if ban { "Ban" } else { "Remove member" };
            self.update_tx
                .emit(ClientUpdate::Error(format!("{action} failed: {e}")))
                .await;
        }
    }

    pub(super) async fn set_member_role(&mut self, user_id: String, role: Role) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        // The server pushes the member's new profile to everyone, us included.
        if let Err(e) = conn.session.set_member_role(user_id, role).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Change role failed: {e}")))
                .await;
        }
    }

    pub(super) async fn list_invites(&mut self) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        match conn.session.list_invites().await {
            Ok(resp) => {
                let (host, port) =
                    invite_address(&resp.public_host, resp.public_port, &conn.host, conn.port);
                let invites = resp
                    .invites
                    .into_iter()
                    .map(|info| ListedInvite {
                        uri: InviteUri::new(
                            host.clone(),
                            port,
                            conn.pinned_fingerprint,
                            Some(info.code.clone()),
                        ),
                        info,
                    })
                    .collect();
                self.update_tx
                    .emit(ClientUpdate::InvitesListed(invites))
                    .await;
            }
            Err(e) => {
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Listing invites failed: {e}")))
                    .await;
            }
        }
    }

    pub(super) async fn revoke_invite(&mut self, code: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.revoke_invite(code).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Revoke invite failed: {e}")))
                .await;
        }
        // The list again either way: after a failure, it may have changed meanwhile.
        self.list_invites().await;
    }

    pub(super) async fn list_bans(&mut self) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        match conn.session.list_bans().await {
            Ok(bans) => self.update_tx.emit(ClientUpdate::BansListed(bans)).await,
            Err(e) => {
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Listing bans failed: {e}")))
                    .await;
            }
        }
    }

    pub(super) async fn unban(&mut self, user_id: String) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.unban(user_id).await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Unban failed: {e}")))
                .await;
        }
        self.list_bans().await;
    }
}
