//! Live online presence: who is connected, broadcast to every session as it changes, along with
//! members leaving the server.

use std::collections::HashMap;

use entmoot_proto::wire::UserInfo;
use tokio::sync::{RwLock, broadcast};
use tracing::info;

/// Capacity of the [`OnlineRoster`] presence broadcast before slow subscribers lag.
const PRESENCE_CHANNEL_CAPACITY: usize = 256;

/// A change to the member list, broadcast to every session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberUpdate {
    /// A member came online, went offline, joined the server or changed their profile.
    Updated(UserInfo),
    /// A member left the server, or was removed from it.
    Left {
        /// Who left.
        user_id: String,
        /// Set when an Admin or Owner removed them.
        removal: Option<Removal>,
    },
}

/// How a member was removed from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removal {
    /// The Admin or Owner who removed them.
    pub by_user_id: String,
    /// Whether they were banned too.
    pub banned: bool,
}

/// One online member: how many authenticated connections they have, and the profile their most
/// recent connection authenticated with.
#[derive(Debug)]
struct OnlineUser {
    connections: usize,
    info: UserInfo,
}

/// Tracks currently connected users across active QUIC sessions (ref-counted per user ID) and
/// broadcasts a [`MemberUpdate`] whenever a member's presence or profile changes, or they leave.
///
/// Updates are sent while the roster lock is held, so subscribers see them in the order the
/// roster changed.
#[derive(Debug)]
pub struct OnlineRoster {
    online: RwLock<HashMap<String, OnlineUser>>,
    updates: broadcast::Sender<MemberUpdate>,
}

impl Default for OnlineRoster {
    fn default() -> Self {
        Self {
            online: RwLock::new(HashMap::new()),
            updates: broadcast::channel(PRESENCE_CHANNEL_CAPACITY).0,
        }
    }
}

impl OnlineRoster {
    /// Subscribes to presence, profile and membership updates.
    ///
    /// Subscribe before reading a snapshot of the roster: applying every update received
    /// afterwards to that snapshot then always ends at the current state.
    pub fn subscribe(&self) -> broadcast::Receiver<MemberUpdate> {
        self.updates.subscribe()
    }

    /// Counts one more connection for `user` and broadcasts them as online if this is their first
    /// connection or their profile changed (a rename, or a member who just joined).
    pub async fn mark_online(&self, mut user: UserInfo) {
        user.online = true;
        let mut map = self.online.write().await;
        let (came_online, changed) = match map.get_mut(&user.id) {
            Some(entry) => {
                entry.connections += 1;
                let changed = entry.info != user;
                entry.info = user.clone();
                (false, changed)
            }
            None => {
                map.insert(
                    user.id.clone(),
                    OnlineUser {
                        connections: 1,
                        info: user.clone(),
                    },
                );
                (true, true)
            }
        };
        if came_online {
            info!(user_id = %user.id, display_name = %user.display_name, "user came online");
        }
        if changed {
            // No subscribers simply means nobody else is connected.
            let _ = self.updates.send(MemberUpdate::Updated(user));
        }
    }

    /// Counts one fewer connection for `user_id` and broadcasts them as offline when their last
    /// connection closes.
    pub async fn mark_offline(&self, user_id: &str) {
        let mut map = self.online.write().await;
        let Some(entry) = map.get_mut(user_id) else {
            return;
        };
        entry.connections = entry.connections.saturating_sub(1);
        if entry.connections > 0 {
            return;
        }
        if let Some(OnlineUser { mut info, .. }) = map.remove(user_id) {
            info!(%user_id, "user went offline");
            info.online = false;
            let _ = self.updates.send(MemberUpdate::Updated(info));
        }
    }

    /// Records that online member `user_id` set or removed their avatar, and broadcasts their
    /// profile if it changed.
    pub async fn set_avatar(&self, user_id: &str, avatar_hash: Option<String>) {
        let mut map = self.online.write().await;
        let Some(entry) = map.get_mut(user_id) else {
            return;
        };
        if entry.info.avatar_hash != avatar_hash {
            entry.info.avatar_hash = avatar_hash;
            let _ = self.updates.send(MemberUpdate::Updated(entry.info.clone()));
        }
    }

    /// Records that online member `user_id` renamed themselves to `display_name`, and
    /// broadcasts their profile if it changed.
    pub async fn set_display_name(&self, user_id: &str, display_name: &str) {
        let mut map = self.online.write().await;
        let Some(entry) = map.get_mut(user_id) else {
            return;
        };
        if entry.info.display_name != display_name {
            entry.info.display_name = display_name.to_string();
            let _ = self.updates.send(MemberUpdate::Updated(entry.info.clone()));
        }
    }

    /// Broadcasts that `user_id` left the server, or was removed from it with `removal`. Their
    /// connections, which the sessions then close, no longer count: closing them announces
    /// nothing more.
    pub async fn member_left(&self, user_id: &str, removal: Option<Removal>) {
        let mut map = self.online.write().await;
        map.remove(user_id);
        let _ = self.updates.send(MemberUpdate::Left {
            user_id: user_id.to_string(),
            removal,
        });
    }

    /// Records that `user`, as stored, got another role, and broadcasts their profile. Returns
    /// that profile, marked online if they are connected.
    pub async fn set_role(&self, mut user: UserInfo) -> UserInfo {
        let mut map = self.online.write().await;
        match map.get_mut(&user.id) {
            Some(entry) => {
                entry.info.role = user.role;
                user = entry.info.clone();
            }
            None => user.online = false,
        }
        let _ = self.updates.send(MemberUpdate::Updated(user.clone()));
        user
    }

    /// Returns true if `user_id` has at least one active authenticated connection.
    pub async fn is_online(&self, user_id: &str) -> bool {
        self.online.read().await.contains_key(user_id)
    }
}

#[cfg(test)]
mod tests {
    use entmoot_proto::wire::Role;

    use super::*;

    fn member(id: &str, name: &str) -> UserInfo {
        UserInfo {
            id: id.to_string(),
            display_name: name.to_string(),
            ..UserInfo::default()
        }
    }

    fn updated(rx: &mut broadcast::Receiver<MemberUpdate>) -> UserInfo {
        match rx.try_recv().unwrap() {
            MemberUpdate::Updated(user) => user,
            other => panic!("expected an update, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn roster_broadcasts_first_connection_last_disconnect_and_renames() {
        let roster = OnlineRoster::default();
        let mut rx = roster.subscribe();

        roster.mark_online(member("bob", "Bob")).await;
        let update = updated(&mut rx);
        assert_eq!((update.id.as_str(), update.online), ("bob", true));

        // A second device with the same profile changes nothing others can see.
        roster.mark_online(member("bob", "Bob")).await;
        assert!(rx.try_recv().is_err());

        // A third connection under a new name is pushed as a profile change.
        roster.mark_online(member("bob", "Robert")).await;
        let update = updated(&mut rx);
        assert_eq!(
            (update.display_name.as_str(), update.online),
            ("Robert", true)
        );

        roster.mark_offline("bob").await;
        roster.mark_offline("bob").await;
        assert!(rx.try_recv().is_err());
        assert!(roster.is_online("bob").await);

        // The last disconnect is pushed with the latest profile.
        roster.mark_offline("bob").await;
        let update = updated(&mut rx);
        assert_eq!(
            (update.display_name.as_str(), update.online),
            ("Robert", false)
        );
        assert!(!roster.is_online("bob").await);

        // Disconnects of users who are not online are ignored.
        roster.mark_offline("bob").await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn avatar_changes_are_broadcast_and_kept_for_later_connections() {
        let roster = OnlineRoster::default();
        roster.mark_online(member("bob", "Bob")).await;
        let mut rx = roster.subscribe();

        roster.set_avatar("bob", Some("abc".to_string())).await;
        assert_eq!(updated(&mut rx).avatar_hash.as_deref(), Some("abc"));
        // The same avatar again, or one for someone offline, changes nothing.
        roster.set_avatar("bob", Some("abc".to_string())).await;
        roster.set_avatar("carol", Some("def".to_string())).await;
        assert!(rx.try_recv().is_err());

        // A new connection reads the avatar from the database, which matches.
        roster
            .mark_online(UserInfo {
                avatar_hash: Some("abc".to_string()),
                ..member("bob", "Bob")
            })
            .await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn renames_are_broadcast_and_kept_for_later_connections() {
        let roster = OnlineRoster::default();
        roster.mark_online(member("bob", "Bob")).await;
        let mut rx = roster.subscribe();

        roster.set_display_name("bob", "Robert").await;
        let update = updated(&mut rx);
        assert_eq!(
            (update.display_name.as_str(), update.online),
            ("Robert", true)
        );
        // The same name again, or a name for someone offline, changes nothing.
        roster.set_display_name("bob", "Robert").await;
        roster.set_display_name("carol", "Caroline").await;
        assert!(rx.try_recv().is_err());

        // A new connection reads the name from the database, which matches.
        roster.mark_online(member("bob", "Robert")).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn members_who_left_are_not_announced_offline() {
        let roster = OnlineRoster::default();
        roster.mark_online(member("bob", "Bob")).await;
        roster.mark_online(member("bob", "Bob")).await;
        let mut rx = roster.subscribe();

        roster.member_left("bob", None).await;
        assert_eq!(
            rx.try_recv().unwrap(),
            MemberUpdate::Left {
                user_id: "bob".to_string(),
                removal: None,
            }
        );
        assert!(!roster.is_online("bob").await);

        // Their connections closing afterwards would otherwise bring them back as offline.
        roster.mark_offline("bob").await;
        roster.mark_offline("bob").await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn role_changes_are_broadcast_for_members_online_or_not() {
        let roster = OnlineRoster::default();
        roster
            .mark_online(UserInfo {
                avatar_hash: Some("abc".to_string()),
                ..member("bob", "Bob")
            })
            .await;
        let mut rx = roster.subscribe();

        // An online member keeps their live profile, now with the new role.
        let admin = Role::Admin as i32;
        let bob = roster
            .set_role(UserInfo {
                role: admin,
                ..member("bob", "Bob")
            })
            .await;
        assert_eq!(
            (bob.role, bob.online, bob.avatar_hash.as_deref()),
            (admin, true, Some("abc"))
        );
        assert_eq!(updated(&mut rx), bob);
        // Later connections with that profile announce nothing.
        roster.mark_online(bob).await;
        assert!(rx.try_recv().is_err());

        // An offline member is announced offline, as stored.
        let carol = roster
            .set_role(UserInfo {
                role: admin,
                online: true,
                ..member("carol", "Carol")
            })
            .await;
        assert_eq!((carol.role, carol.online), (admin, false));
        assert_eq!(updated(&mut rx), carol);
    }
}
