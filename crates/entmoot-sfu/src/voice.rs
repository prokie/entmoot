//! Voice room membership, moderation, zero-copy audio datagram fanout, and active speakers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};

use bytes::Bytes;
use entmoot_proto::media::{AudioFlags, AudioPacketHeader};
use entmoot_proto::wire::{
    SoundboardPlayed, VideoStreamInfo, VoiceChannelParticipants, VoiceKicked, VoiceMoved,
    VoiceParticipant, VoiceRoomEvent, voice_room_event,
};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

use crate::room::{
    SPEAKER_HOLD, VoicePeer, VoiceRoom, active_speaker_ids, broadcast_active_speakers,
    channel_participants, remove_peer_from_room, send_room_event,
};
use crate::types::{ForwardStats, JoinVoiceOutcome, JoinVoicePeer};
use crate::{ACTIVE_SPEAKER_SWEEP_INTERVAL, SfuRegistry};

impl SfuRegistry {
    /// Returns the number of currently occupied voice rooms.
    pub async fn room_count(&self) -> usize {
        self.inner.read().await.rooms.len()
    }

    /// Subscribes to voice channel participant changes and returns the participants of every
    /// occupied channel at the moment of subscribing, sorted by channel ID. The receiver gets
    /// exactly the changes made after that snapshot; a channel that empties is sent with no
    /// participants.
    pub async fn subscribe_voice_channels(
        &self,
    ) -> (
        broadcast::Receiver<VoiceChannelParticipants>,
        Vec<VoiceChannelParticipants>,
    ) {
        // Updates are only sent under the write lock, so none can slip between the two.
        let inner = self.inner.read().await;
        let rx = self.voice_channels_tx.subscribe();
        let mut snapshot: Vec<VoiceChannelParticipants> = inner
            .rooms
            .keys()
            .map(|channel_id| channel_participants(&inner.rooms, channel_id))
            .collect();
        snapshot.sort_by(|a, b| a.channel_id.cmp(&b.channel_id));
        (rx, snapshot)
    }

    /// Sends `channel_id`'s current participants to [`Self::subscribe_voice_channels`] receivers.
    pub(crate) fn publish_voice_channel(
        &self,
        rooms: &HashMap<String, VoiceRoom>,
        channel_id: &str,
    ) {
        // Fails only when nobody is subscribed.
        let _ = self
            .voice_channels_tx
            .send(channel_participants(rooms, channel_id));
    }

    /// Joins `peer` into `channel_id`, cleanly leaving any previously joined voice channel first.
    pub async fn join_voice(
        &self,
        channel_id: impl Into<String>,
        peer: JoinVoicePeer,
    ) -> JoinVoiceOutcome {
        let channel_id = channel_id.into();
        let voice_track_id = self.allocate_track_id();
        let user_id = peer.user_id.clone();

        let mut inner = self.inner.write().await;

        // Leave previous room if switching channels or rejoining.
        if let Some(prev_channel) = inner.user_room.remove(&user_id) {
            remove_peer_from_room(&mut inner.rooms, &prev_channel, &user_id);
            if prev_channel != channel_id {
                self.publish_voice_channel(&inner.rooms, &prev_channel);
            }
        }

        let connection_id = peer.connection_id;
        let voice_peer = VoicePeer {
            connection_id,
            user_id: peer.user_id,
            display_name: peer.display_name,
            voice_track_id,
            self_muted: peer.self_muted,
            self_deafened: peer.self_deafened,
            capabilities: peer.capabilities,
            sink: peer.sink,
            events_tx: peer.events_tx,
            video_tx: peer.video_tx,
            last_speech_ms: AtomicU64::new(0),
            speaking: AtomicBool::new(false),
        };
        let joined_wire = voice_peer.to_wire(false);

        let room = inner.rooms.entry(channel_id.clone()).or_default();

        // Notify existing participants of the newcomer.
        let joined_event = VoiceRoomEvent {
            channel_id: channel_id.clone(),
            event: Some(voice_room_event::Event::Joined(joined_wire)),
        };
        for existing in room.peers.values() {
            send_room_event(&existing.events_tx, &existing.user_id, joined_event.clone());
        }

        room.peers.insert(user_id.clone(), voice_peer);

        let mut participants: Vec<VoiceParticipant> = room
            .peers
            .values()
            .map(|p| p.to_wire(room.is_screen_sharing(&p.user_id)))
            .collect();
        participants.sort_by(|a, b| a.display_name.cmp(&b.display_name));

        let mut active_streams: Vec<VideoStreamInfo> =
            room.streams.values().map(|s| s.info.clone()).collect();
        active_streams.sort_by_key(|s| s.video_track_id);

        let active_speaker_user_ids = active_speaker_ids(room);

        inner.user_room.insert(user_id.clone(), channel_id.clone());
        self.publish_voice_channel(&inner.rooms, &channel_id);

        info!(
            %user_id,
            %channel_id,
            connection_id,
            voice_track_id,
            room_size = participants.len(),
            active_streams = active_streams.len(),
            "peer joined voice room"
        );

        JoinVoiceOutcome {
            channel_id,
            assigned_voice_track_id: voice_track_id,
            participants,
            active_streams,
            active_speaker_user_ids,
        }
    }

    /// Removes `user_id` from their current voice room only if the active voice membership belongs
    /// to `connection_id`, preventing a timed-out previous connection from evicting a reconnected
    /// session. Also cleans up any published video streams and active viewer subscriptions.
    pub async fn leave_voice(&self, user_id: &str, connection_id: u64) -> Option<String> {
        let mut inner = self.inner.write().await;
        let channel_id = inner.user_room.get(user_id)?.clone();
        if let Some(active_conn_id) = inner
            .rooms
            .get(&channel_id)
            .and_then(|room| room.peers.get(user_id))
            .map(|peer| peer.connection_id)
            && active_conn_id != connection_id
        {
            debug!(
                %user_id,
                stale_connection_id = connection_id,
                active_connection_id = active_conn_id,
                "ignoring leave_voice from superseded connection"
            );
            return None;
        }
        inner.user_room.remove(user_id);
        remove_peer_from_room(&mut inner.rooms, &channel_id, user_id);
        self.publish_voice_channel(&inner.rooms, &channel_id);
        info!(%user_id, %channel_id, connection_id, "peer left voice room");
        Some(channel_id)
    }

    /// Removes `user_id` from their voice room on `by_user_id`'s behalf (whatever connection
    /// they joined from), tells them with [`voice_room_event::Event::Kicked`] and the rest of
    /// the room as if they left. Returns the room's channel ID, or `None` if they were in none.
    pub async fn kick_from_voice(&self, user_id: &str, by_user_id: &str) -> Option<String> {
        let mut inner = self.inner.write().await;
        let channel_id = inner.user_room.remove(user_id)?;
        if let Some(peer) = inner
            .rooms
            .get(&channel_id)
            .and_then(|room| room.peers.get(user_id))
        {
            let event = VoiceRoomEvent {
                channel_id: channel_id.clone(),
                event: Some(voice_room_event::Event::Kicked(VoiceKicked {
                    by_user_id: by_user_id.to_string(),
                })),
            };
            send_room_event(&peer.events_tx, user_id, event);
        }
        remove_peer_from_room(&mut inner.rooms, &channel_id, user_id);
        self.publish_voice_channel(&inner.rooms, &channel_id);
        info!(%user_id, %by_user_id, %channel_id, "peer kicked from voice room");
        Some(channel_id)
    }

    /// Instructs `user_id` to move from their current voice room to `target_channel_id` on
    /// `by_user_id`'s behalf via [`voice_room_event::Event::Moved`]. Returns their current room's
    /// channel ID, or `None` if they are not in voice. If they are already in `target_channel_id`,
    /// no event is sent.
    pub async fn move_voice_user(
        &self,
        user_id: &str,
        target_channel_id: &str,
        by_user_id: &str,
    ) -> Option<String> {
        let inner = self.inner.read().await;
        let from_channel_id = inner.user_room.get(user_id)?.clone();
        if from_channel_id == target_channel_id {
            return Some(from_channel_id);
        }
        if let Some(peer) = inner
            .rooms
            .get(&from_channel_id)
            .and_then(|room| room.peers.get(user_id))
        {
            let event = VoiceRoomEvent {
                channel_id: from_channel_id.clone(),
                event: Some(voice_room_event::Event::Moved(VoiceMoved {
                    target_channel_id: target_channel_id.to_string(),
                    by_user_id: by_user_id.to_string(),
                })),
            };
            send_room_event(&peer.events_tx, user_id, event);
        }
        info!(%user_id, %by_user_id, %from_channel_id, %target_channel_id, "requested peer move to another voice room");
        Some(from_channel_id)
    }

    /// Broadcasts [`voice_room_event::Event::SoundboardPlayed`] to every participant (including
    /// the triggerer) in the voice room that `sender_user_id` currently occupies on
    /// `connection_id`. Returns the room's channel ID, or `None` if they are not in voice on that
    /// connection.
    pub async fn broadcast_soundboard_played(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        sound_id: &str,
    ) -> Option<String> {
        let inner = self.inner.read().await;
        let channel_id = inner.user_room.get(sender_user_id)?.clone();
        let room = inner.rooms.get(&channel_id)?;
        let sender = room.peers.get(sender_user_id)?;
        if sender.connection_id != connection_id {
            debug!(
                %sender_user_id,
                stale_connection_id = connection_id,
                active_connection_id = sender.connection_id,
                "ignoring soundboard play from superseded connection"
            );
            return None;
        }
        let event = VoiceRoomEvent {
            channel_id: channel_id.clone(),
            event: Some(voice_room_event::Event::SoundboardPlayed(
                SoundboardPlayed {
                    sound_id: sound_id.to_string(),
                    triggered_by_user_id: sender_user_id.to_string(),
                },
            )),
        };
        for peer in room.peers.values() {
            send_room_event(&peer.events_tx, &peer.user_id, event.clone());
        }
        info!(
            %sender_user_id,
            %channel_id,
            %sound_id,
            room_size = room.peers.len(),
            "broadcast soundboard play"
        );
        Some(channel_id)
    }

    /// Removes everyone from `channel_id`'s voice room (for a deleted channel), ending their
    /// streams and publishing the channel as empty. Returns how many peers were removed.
    pub async fn close_voice_room(&self, channel_id: &str) -> usize {
        let mut inner = self.inner.write().await;
        let Some(room) = inner.rooms.get(channel_id) else {
            return 0;
        };
        let user_ids: Vec<String> = room.peers.keys().cloned().collect();
        for user_id in &user_ids {
            inner.user_room.remove(user_id);
            remove_peer_from_room(&mut inner.rooms, channel_id, user_id);
        }
        self.publish_voice_channel(&inner.rooms, channel_id);
        info!(%channel_id, removed = user_ids.len(), "closed voice room");
        user_ids.len()
    }

    /// Updates a participant's self-mute and self-deafen state and broadcasts the change,
    /// ignoring requests from superseded connections.
    pub async fn set_voice_state(
        &self,
        user_id: &str,
        connection_id: u64,
        self_muted: bool,
        self_deafened: bool,
    ) -> Option<VoiceParticipant> {
        let mut inner = self.inner.write().await;
        let channel_id = inner.user_room.get(user_id)?.clone();
        let room = inner.rooms.get_mut(&channel_id)?;
        let screen_sharing = room.is_screen_sharing(user_id);
        let peer = room.peers.get_mut(user_id)?;
        if peer.connection_id != connection_id {
            debug!(
                %user_id,
                stale_connection_id = connection_id,
                active_connection_id = peer.connection_id,
                "ignoring set_voice_state from superseded connection"
            );
            return None;
        }

        peer.self_muted = self_muted;
        peer.self_deafened = self_deafened;
        let updated = peer.to_wire(screen_sharing);

        let event = VoiceRoomEvent {
            channel_id: channel_id.clone(),
            event: Some(voice_room_event::Event::StateUpdated(updated.clone())),
        };
        for other in room.peers.values() {
            if other.user_id != user_id {
                send_room_event(&other.events_tx, &other.user_id, event.clone());
            }
        }
        self.publish_voice_channel(&inner.rooms, &channel_id);

        info!(%user_id, %channel_id, self_muted, self_deafened, "updated peer voice state");
        Some(updated)
    }

    /// Renames `user_id` in their voice room, if they are in one, and on the streams they
    /// publish there. Everyone in the room, them included, gets the participant as a state
    /// update, and the channel's participants are published again.
    pub async fn rename_peer(&self, user_id: &str, display_name: &str) {
        let mut inner = self.inner.write().await;
        let Some(channel_id) = inner.user_room.get(user_id).cloned() else {
            return;
        };
        let Some(room) = inner.rooms.get_mut(&channel_id) else {
            return;
        };
        let screen_sharing = room.is_screen_sharing(user_id);
        let Some(peer) = room.peers.get_mut(user_id) else {
            return;
        };
        if peer.display_name == display_name {
            return;
        }
        peer.display_name = display_name.to_string();
        let updated = peer.to_wire(screen_sharing);
        for stream in room.streams.values_mut() {
            if stream.info.owner_user_id == user_id {
                stream.info.owner_display_name = display_name.to_string();
            }
        }

        let event = VoiceRoomEvent {
            channel_id: channel_id.clone(),
            event: Some(voice_room_event::Event::StateUpdated(updated)),
        };
        for peer in room.peers.values() {
            send_room_event(&peer.events_tx, &peer.user_id, event.clone());
        }
        self.publish_voice_channel(&inner.rooms, &channel_id);
        info!(%user_id, %channel_id, "renamed voice peer");
    }

    /// Validates an incoming audio datagram's 18-byte [`AudioPacketHeader`] and fans out
    /// the raw [`Bytes`] payload zero-copy:
    /// - Voice track: delivered to all non-deafened peers in the room (when sender is unmuted).
    /// - Screen/game audio track: delivered only to non-deafened viewers subscribed to the paired
    ///   video stream with `include_audio = true` (unaffected by sender's microphone mute).
    pub async fn forward_audio_datagram(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        packet: Bytes,
    ) -> ForwardStats {
        let mut header_slice = packet.as_ref();
        let header = match AudioPacketHeader::decode(&mut header_slice) {
            Ok(h) => h,
            Err(e) => {
                debug!(%sender_user_id, error = %e, "dropped malformed audio datagram");
                return ForwardStats {
                    rejected: true,
                    ..ForwardStats::default()
                };
            }
        };

        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(sender_user_id) else {
            debug!(%sender_user_id, "dropped audio datagram from user not in voice room");
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(room) = inner.rooms.get(channel_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(sender) = room.peers.get(sender_user_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };

        if sender.connection_id != connection_id {
            debug!(
                %sender_user_id,
                stale_connection_id = connection_id,
                active_connection_id = sender.connection_id,
                "dropped audio datagram from superseded connection"
            );
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }

        // 1. Primary microphone voice track fanout.
        if header.track_id == sender.voice_track_id {
            if sender.self_muted {
                return ForwardStats {
                    rejected: true,
                    ..ForwardStats::default()
                };
            }
            if header.flags.contains(AudioFlags::SPEECH) {
                sender
                    .last_speech_ms
                    .store(self.now_ms(), Ordering::Relaxed);
            }

            let mut stats = ForwardStats::default();
            for peer in room.peers.values() {
                if peer.user_id == sender_user_id || peer.self_deafened {
                    continue;
                }
                // `Bytes::clone` bumps the refcount with zero payload copy.
                match peer.sink.send_datagram(packet.clone()) {
                    Ok(()) => stats.delivered += 1,
                    Err(_) => stats.dropped += 1,
                }
            }
            self.count_audio_egress(packet.len() * stats.delivered);
            return stats;
        }

        // 2. Opt-in screen/game audio track fanout to subscribed viewers.
        if let Some(&video_track_id) = room.screen_audio_tracks.get(&header.track_id)
            && let Some(stream) = room.streams.get(&video_track_id)
            && stream.info.owner_user_id == sender_user_id
            && stream.owner_connection_id == connection_id
        {
            let mut stats = ForwardStats::default();
            for (viewer_id, sub) in &stream.subscribers {
                if !sub.include_audio || viewer_id == sender_user_id {
                    continue;
                }
                let Some(peer) = room.peers.get(viewer_id) else {
                    continue;
                };
                if peer.connection_id != sub.connection_id || peer.self_deafened {
                    continue;
                }
                match peer.sink.send_datagram(packet.clone()) {
                    Ok(()) => stats.delivered += 1,
                    Err(_) => stats.dropped += 1,
                }
            }
            self.count_audio_egress(packet.len() * stats.delivered);
            return stats;
        }

        warn!(
            %sender_user_id,
            claimed_track = header.track_id,
            expected_track = sender.voice_track_id,
            "rejected audio datagram with mismatched track_id"
        );
        ForwardStats {
            rejected: true,
            ..ForwardStats::default()
        }
    }

    /// Recomputes who is speaking in every room and sends [`entmoot_proto::wire::ActiveSpeakers`]
    /// to all participants of each room whose speaker set changed since the previous sweep.
    pub async fn sweep_active_speakers(&self) {
        self.sweep_active_speakers_at(self.now_ms()).await;
    }

    pub(crate) async fn sweep_active_speakers_at(&self, now_ms: u64) {
        let hold_ms = SPEAKER_HOLD.as_millis() as u64;
        let inner = self.inner.read().await;
        for (channel_id, room) in &inner.rooms {
            let mut changed = false;
            for peer in room.peers.values() {
                let last = peer.last_speech_ms.load(Ordering::Relaxed);
                let speaking =
                    !peer.self_muted && last != 0 && now_ms.saturating_sub(last) < hold_ms;
                if peer.speaking.swap(speaking, Ordering::Relaxed) != speaking {
                    changed = true;
                }
            }
            if changed {
                broadcast_active_speakers(room, channel_id);
            }
        }
    }

    /// Spawns a task that calls [`Self::sweep_active_speakers`] every
    /// [`ACTIVE_SPEAKER_SWEEP_INTERVAL`] until the registry is dropped.
    pub fn spawn_active_speaker_task(self: &Arc<Self>) -> JoinHandle<()> {
        let registry: Weak<Self> = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(ACTIVE_SPEAKER_SWEEP_INTERVAL);
            ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let Some(registry) = registry.upgrade() else {
                    break;
                };
                registry.sweep_active_speakers().await;
            }
        })
    }

    /// Charges audio sent to peers to the egress budget. Audio is never held back for it.
    fn count_audio_egress(&self, bytes: usize) {
        if bytes == 0 || !self.egress.is_limited() {
            return;
        }
        self.egress.spend_always(bytes);
        self.audio_egress.record(bytes);
    }
}
