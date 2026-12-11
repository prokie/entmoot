//! Events the server pushes to one client: voice channel, member, channel list and chat
//! changes, and the events of the voice room it is in.

use std::collections::HashSet;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use entmoot_proto::wire::server_envelope::Payload;
use entmoot_proto::wire::{
    ChannelInfo, ChannelList, ChatEvent, MemberLeft, ServerAvatarUpdated, ServerEnvelope,
    SoundboardList, SoundboardSoundInfo, UserInfo, VoiceChannelParticipants, VoiceRoomEvent,
};
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

use super::{LEFT_SERVER_CLOSE_GRACE, ServerState, build_user_list};
use crate::presence::MemberUpdate;

/// Voice channel participant changes after the snapshot sent in `AuthSuccess`.
pub(super) struct VoiceChannelFeed {
    pub(super) rx: broadcast::Receiver<VoiceChannelParticipants>,
    /// Channels the client was last told are occupied.
    pub(super) occupied: HashSet<String>,
}

/// Presence, profile and membership updates after the member list sent in `AuthSuccess`.
pub(super) struct PresenceFeed {
    pub(super) rx: broadcast::Receiver<MemberUpdate>,
    /// Members the client was last told about.
    pub(super) members: HashSet<String>,
}

/// Forwards everything one connection is subscribed to into its control stream writer.
pub(super) struct EventBridge {
    pub(super) state: Arc<ServerState>,
    pub(super) conn: quinn::Connection,
    pub(super) connection_id: u64,
    pub(super) user_id: String,
    /// Set once our user stops being a member, so the control loop answers no more requests.
    pub(super) membership_ended: Arc<AtomicBool>,
    /// The control stream writer.
    pub(super) outbound_tx: mpsc::Sender<ServerEnvelope>,
    /// Events of the voice room this connection is in.
    pub(super) voice_events: mpsc::Receiver<VoiceRoomEvent>,
    pub(super) chat_rx: broadcast::Receiver<ChatEvent>,
    pub(super) voice_channels: VoiceChannelFeed,
    pub(super) presence: PresenceFeed,
    /// Channel list changes after the channels sent in `AuthSuccess`.
    pub(super) channels_rx: watch::Receiver<Vec<ChannelInfo>>,
    /// Soundboard list changes after the sounds sent in `AuthSuccess`.
    pub(super) soundboard_rx: watch::Receiver<Vec<SoundboardSoundInfo>>,
    /// Server avatar changes after the hash sent in `AuthSuccess`.
    pub(super) server_avatar_rx: watch::Receiver<Option<String>>,
}

impl EventBridge {
    /// Forwards events until the writer or the voice room event sender is gone, chat events
    /// stop, or the connection is closed because its member left or it fell behind.
    pub(super) async fn run(mut self) {
        let mut voice_channels_open = true;
        let mut presence_open = true;
        let mut channels_open = true;
        let mut soundboard_open = true;
        let mut server_avatar_open = true;
        loop {
            let flow = tokio::select! {
                update = self.voice_channels.rx.recv(), if voice_channels_open => {
                    let updates = match update {
                        Ok(update) => vec![update],
                        Err(RecvError::Lagged(skipped)) => {
                            self.resubscribe_voice_channels(skipped).await
                        }
                        Err(RecvError::Closed) => {
                            voice_channels_open = false;
                            Vec::new()
                        }
                    };
                    self.send_voice_channels(updates).await
                }
                update = self.presence.rx.recv(), if presence_open => {
                    let updates = match update {
                        Ok(update) => vec![update],
                        Err(RecvError::Lagged(skipped)) => self.resubscribe_presence(skipped).await,
                        Err(RecvError::Closed) => {
                            presence_open = false;
                            Vec::new()
                        }
                    };
                    self.send_member_updates(updates).await
                }
                changed = self.channels_rx.changed(), if channels_open => {
                    if changed.is_err() {
                        channels_open = false;
                        ControlFlow::Continue(())
                    } else {
                        let channels = self.channels_rx.borrow_and_update().clone();
                        self.send(Payload::ChannelsUpdated(ChannelList { channels })).await
                    }
                }
                changed = self.soundboard_rx.changed(), if soundboard_open => {
                    if changed.is_err() {
                        soundboard_open = false;
                        ControlFlow::Continue(())
                    } else {
                        let sounds = self.soundboard_rx.borrow_and_update().clone();
                        self.send(Payload::SoundboardUpdated(SoundboardList { sounds })).await
                    }
                }
                changed = self.server_avatar_rx.changed(), if server_avatar_open => {
                    if changed.is_err() {
                        server_avatar_open = false;
                        ControlFlow::Continue(())
                    } else {
                        let avatar_hash = self.server_avatar_rx.borrow_and_update().clone();
                        self.send(Payload::ServerAvatarUpdated(ServerAvatarUpdated { avatar_hash })).await
                    }
                }
                event = self.voice_events.recv() => match event {
                    Some(event) => self.send(Payload::VoiceEvent(event)).await,
                    None => ControlFlow::Break(()),
                },
                event = self.chat_rx.recv() => match event {
                    Ok(event) => self.send(Payload::ChatEvent(event)).await,
                    Err(RecvError::Lagged(skipped)) => {
                        self.close_lagging(skipped);
                        ControlFlow::Break(())
                    }
                    Err(RecvError::Closed) => ControlFlow::Break(()),
                },
            };
            if flow.is_break() {
                return;
            }
        }
    }

    /// Subscribes again to voice channel changes after missing `skipped` of them, and returns
    /// the updates that bring the client in step.
    async fn resubscribe_voice_channels(&mut self, skipped: u64) -> Vec<VoiceChannelParticipants> {
        warn!(
            connection_id = self.connection_id,
            skipped, "voice channel subscriber lagged; resending all channels"
        );
        let (rx, snapshot) = self.state.sfu.subscribe_voice_channels().await;
        self.voice_channels.rx = rx;
        resync_voice_channels(&self.voice_channels.occupied, snapshot)
    }

    /// Subscribes again to member updates after missing `skipped` of them, and returns the
    /// updates that bring the client in step.
    async fn resubscribe_presence(&mut self, skipped: u64) -> Vec<MemberUpdate> {
        warn!(
            connection_id = self.connection_id,
            skipped, "presence subscriber lagged; resending all members"
        );
        // Subscribe before reading the roster again, as at auth.
        self.presence.rx = self.state.roster.subscribe();
        match build_user_list(&self.state, None).await {
            Ok(users) => resync_members(&self.presence.members, users),
            Err(e) => {
                warn!(error = %e, "failed to list members for presence resync");
                Vec::new()
            }
        }
    }

    async fn send_voice_channels(
        &mut self,
        updates: Vec<VoiceChannelParticipants>,
    ) -> ControlFlow<()> {
        for update in updates {
            if update.participants.is_empty() {
                self.voice_channels.occupied.remove(&update.channel_id);
            } else {
                self.voice_channels
                    .occupied
                    .insert(update.channel_id.clone());
            }
            self.send(Payload::VoiceChannelParticipants(update)).await?;
        }
        ControlFlow::Continue(())
    }

    /// Sends `updates`, and closes the connection once one says its own member left.
    async fn send_member_updates(&mut self, updates: Vec<MemberUpdate>) -> ControlFlow<()> {
        for update in updates {
            let (payload, we_left) = match update {
                MemberUpdate::Updated(user) => {
                    self.presence.members.insert(user.id.clone());
                    (Payload::UserUpdated(user), false)
                }
                MemberUpdate::Left { user_id, removal } => {
                    self.presence.members.remove(&user_id);
                    let we_left = user_id == self.user_id;
                    let (removed_by_user_id, banned) = match removal {
                        Some(r) => (Some(r.by_user_id), r.banned),
                        None => (None, false),
                    };
                    let left = MemberLeft {
                        user_id,
                        removed_by_user_id,
                        banned,
                    };
                    (Payload::MemberLeft(left), we_left)
                }
            };
            if we_left {
                self.membership_ended.store(true, Ordering::Relaxed);
            }
            self.send(payload).await?;
            if we_left {
                // Our user left or was removed, here or on another connection, and is no longer
                // a member. The client should close the connection when it reads that.
                let _ = tokio::time::timeout(LEFT_SERVER_CLOSE_GRACE, self.conn.closed()).await;
                info!(
                    connection_id = self.connection_id,
                    user_id = %self.user_id,
                    "closing the connection of a member who left"
                );
                self.conn.close(0u32.into(), b"left server");
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    }

    /// Closes the connection of a client that missed `skipped` chat events. It cannot tell
    /// which messages, edits or deletions it missed; reconnecting makes it load the history
    /// again.
    fn close_lagging(&self, skipped: u64) {
        warn!(
            connection_id = self.connection_id,
            user_id = %self.user_id,
            skipped,
            "chat event subscriber lagged; closing the connection"
        );
        self.conn.close(0u32.into(), b"fell behind on events");
    }

    /// Queues `payload` for the client. Breaks once the writer is gone.
    async fn send(&self, payload: Payload) -> ControlFlow<()> {
        let envelope = ServerEnvelope {
            reply_to: 0,
            payload: Some(payload),
        };
        match self.outbound_tx.send(envelope).await {
            Ok(()) => ControlFlow::Continue(()),
            Err(_) => ControlFlow::Break(()),
        }
    }
}

/// Updates that bring a client that last saw `occupied` channels in step with `snapshot`:
/// every occupied channel, plus an empty update for each channel that emptied meanwhile.
fn resync_voice_channels(
    occupied: &HashSet<String>,
    snapshot: Vec<VoiceChannelParticipants>,
) -> Vec<VoiceChannelParticipants> {
    let emptied: Vec<VoiceChannelParticipants> = occupied
        .iter()
        .filter(|id| !snapshot.iter().any(|c| &c.channel_id == *id))
        .map(|id| VoiceChannelParticipants {
            channel_id: id.clone(),
            participants: Vec::new(),
        })
        .collect();
    snapshot.into_iter().chain(emptied).collect()
}

/// Updates that bring a client that last saw `members` in step with `users`, the full member
/// list: every member, plus a [`MemberUpdate::Left`] for each one who left meanwhile.
fn resync_members(members: &HashSet<String>, users: Vec<UserInfo>) -> Vec<MemberUpdate> {
    let current: HashSet<&str> = users.iter().map(|u| u.id.as_str()).collect();
    let left: Vec<MemberUpdate> = members
        .iter()
        .filter(|id| !current.contains(id.as_str()))
        .map(|id| MemberUpdate::Left {
            user_id: id.clone(),
            removal: None,
        })
        .collect();
    users
        .into_iter()
        .map(MemberUpdate::Updated)
        .chain(left)
        .collect()
}

#[cfg(test)]
mod tests {
    use entmoot_proto::wire::VoiceParticipant;

    use super::*;

    fn channel(id: &str, people: &[&str]) -> VoiceChannelParticipants {
        VoiceChannelParticipants {
            channel_id: id.to_string(),
            participants: people
                .iter()
                .map(|user_id| VoiceParticipant {
                    user_id: user_id.to_string(),
                    ..VoiceParticipant::default()
                })
                .collect(),
        }
    }

    #[test]
    fn resync_resends_occupied_channels_and_empties_vacated_ones() {
        let occupied: HashSet<String> = ["lounge".to_string(), "lobby".to_string()].into();
        let snapshot = vec![channel("lobby", &["bob"]), channel("studio", &["carol"])];
        let mut updates = resync_voice_channels(&occupied, snapshot);
        updates.sort_by(|a, b| a.channel_id.cmp(&b.channel_id));
        assert_eq!(
            updates,
            vec![
                channel("lobby", &["bob"]),
                channel("lounge", &[]),
                channel("studio", &["carol"]),
            ]
        );
    }

    fn member(id: &str) -> UserInfo {
        UserInfo {
            id: id.to_string(),
            ..UserInfo::default()
        }
    }

    #[test]
    fn member_resync_resends_members_and_reports_who_left() {
        let members: HashSet<String> = ["alice".to_string(), "bob".to_string()].into();
        let updates = resync_members(&members, vec![member("alice"), member("carol")]);
        assert_eq!(
            updates,
            vec![
                MemberUpdate::Updated(member("alice")),
                MemberUpdate::Updated(member("carol")),
                MemberUpdate::Left {
                    user_id: "bob".to_string(),
                    removal: None,
                },
            ]
        );
    }
}
