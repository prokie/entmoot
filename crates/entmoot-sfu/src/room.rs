//! In-memory voice room state, subscriber tracking, and room-level notification helpers.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use entmoot_proto::wire::{
    ActiveSpeakers, ClientCapabilities, StreamViewers, VideoStreamInfo, VideoStreamKind,
    VoiceChannelParticipants, VoiceParticipant, VoiceRoomEvent, voice_room_event,
};
use tokio::sync::mpsc;
use tracing::warn;

use crate::egress::RateMeter;
use crate::types::{DatagramSink, ViewerVideoMessage};

/// Sentinel value stored in [`VideoSubscriber::dropped_gop`] when no GOP is currently skipped.
pub(crate) const NO_DROPPED_GOP: u64 = u64::MAX;

/// Sentinel value stored in [`ActiveVideoStream::latest_gop`] before the first GOP starts.
pub(crate) const NO_GOP_STARTED: u64 = u64::MAX;

/// How long a participant stays an active speaker after their last voice frame flagged
/// [`entmoot_proto::media::AudioPacketHeader::FLAG_SPEECH`], bridging the short pauses between
/// words.
pub(crate) const SPEAKER_HOLD: Duration = Duration::from_millis(300);

pub(crate) struct VoicePeer {
    pub(crate) connection_id: u64,
    pub(crate) user_id: String,
    pub(crate) display_name: String,
    pub(crate) voice_track_id: u32,
    pub(crate) self_muted: bool,
    pub(crate) self_deafened: bool,
    pub(crate) capabilities: Option<ClientCapabilities>,
    pub(crate) sink: Arc<dyn DatagramSink>,
    pub(crate) events_tx: mpsc::Sender<VoiceRoomEvent>,
    pub(crate) video_tx: mpsc::Sender<ViewerVideoMessage>,
    /// [`crate::SfuRegistry::now_ms`] of the last voice frame flagged as speech (`0` = none yet).
    pub(crate) last_speech_ms: AtomicU64,
    /// Whether the latest active-speaker sweep counted this peer as speaking.
    pub(crate) speaking: AtomicBool,
}

impl VoicePeer {
    pub(crate) fn to_wire(&self, screen_sharing: bool) -> VoiceParticipant {
        VoiceParticipant {
            user_id: self.user_id.clone(),
            display_name: self.display_name.clone(),
            voice_track_id: self.voice_track_id,
            self_muted: self.self_muted,
            self_deafened: self.self_deafened,
            capabilities: self.capabilities.clone(),
            screen_sharing,
        }
    }
}

pub(crate) struct VideoSubscriber {
    pub(crate) connection_id: u64,
    pub(crate) include_audio: bool,
    /// Tracks a GOP ID whose tail frames are skipped after queue overflow (`NO_DROPPED_GOP` = none).
    pub(crate) dropped_gop: AtomicU64,
}

impl VideoSubscriber {
    /// Skips the rest of `gop_id` for this viewer. Never moves back to an older GOP, so a late
    /// frame of an older GOP cannot stop the skipping of a newer one. Returns `true` if `gop_id`
    /// was not already skipped.
    pub(crate) fn mark_gop_dropped(&self, gop_id: u32) -> bool {
        self.dropped_gop
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current == NO_DROPPED_GOP || gop_is_newer(gop_id, current as u32))
                    .then_some(u64::from(gop_id))
            })
            .is_ok()
    }
}

pub(crate) struct ActiveVideoStream {
    pub(crate) info: VideoStreamInfo,
    pub(crate) owner_connection_id: u64,
    pub(crate) subscribers: HashMap<String, VideoSubscriber>,
    /// Elapsed ms since [`crate::SfuRegistry::started_at`] when the last PLI was forwarded
    /// (`0` = never).
    pub(crate) last_pli_ms: AtomicU64,
    /// Newest GOP ID the publisher has started (`NO_GOP_STARTED` = none yet). Each GOP arrives on
    /// its own uni-stream read by its own task, and the publisher sends newer GOPs first, so the
    /// tail of an older GOP can arrive after a newer one started. Such stale messages are dropped.
    pub(crate) latest_gop: AtomicU64,
    /// Bytes the publisher sends, what each new viewer adds to the server's egress. Only
    /// recorded with an egress limit.
    pub(crate) ingress: RateMeter,
}

impl ActiveVideoStream {
    /// Makes `gop_id` the current GOP if it is newer than the current one. Returns `false` for a
    /// repeated or older GOP.
    pub(crate) fn try_advance_gop(&self, gop_id: u32) -> bool {
        self.latest_gop
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current == NO_GOP_STARTED || gop_is_newer(gop_id, current as u32))
                    .then_some(u64::from(gop_id))
            })
            .is_ok()
    }

    /// Whether `gop_id` is the newest GOP the publisher has started.
    pub(crate) fn is_current_gop(&self, gop_id: u32) -> bool {
        self.latest_gop.load(Ordering::Relaxed) == u64::from(gop_id)
    }
}

/// Whether GOP `candidate` comes after `current` in wrapping `u32` serial-number order.
fn gop_is_newer(candidate: u32, current: u32) -> bool {
    let diff = candidate.wrapping_sub(current);
    diff != 0 && diff < 0x8000_0000
}

#[derive(Default)]
pub(crate) struct VoiceRoom {
    pub(crate) peers: HashMap<String, VoicePeer>,
    pub(crate) streams: HashMap<u32, ActiveVideoStream>,
    /// Secondary index mapping paired `audio_track_id` -> `video_track_id` for O(1) datagram routing.
    pub(crate) screen_audio_tracks: HashMap<u32, u32>,
}

impl VoiceRoom {
    /// Whether `user_id` is currently publishing a screen-share stream in this room.
    pub(crate) fn is_screen_sharing(&self, user_id: &str) -> bool {
        self.streams.values().any(|s| {
            s.info.owner_user_id == user_id
                && s.info.kind == VideoStreamKind::VideoStreamScreen as i32
        })
    }
}

pub(crate) struct RegistryInner {
    pub(crate) rooms: HashMap<String, VoiceRoom>,
    pub(crate) user_room: HashMap<String, String>,
}

pub(crate) fn teardown_video_stream(room: &mut VoiceRoom, channel_id: &str, video_track_id: u32) {
    let Some(stream) = room.streams.remove(&video_track_id) else {
        return;
    };
    if stream.info.audio_track_id != 0 {
        room.screen_audio_tracks.remove(&stream.info.audio_track_id);
    }

    for (viewer_id, sub) in &stream.subscribers {
        if let Some(peer) = room.peers.get(viewer_id)
            && peer.connection_id == sub.connection_id
        {
            send_track_ended(&peer.video_tx, video_track_id);
        }
    }

    let stopped_event = VoiceRoomEvent {
        channel_id: channel_id.to_string(),
        event: Some(voice_room_event::Event::StreamStoppedTrackId(
            video_track_id,
        )),
    };
    for peer in room.peers.values() {
        if peer.user_id != stream.info.owner_user_id {
            send_room_event(&peer.events_tx, &peer.user_id, stopped_event.clone());
        }
    }
}

pub(crate) fn remove_peer_from_room(
    rooms: &mut HashMap<String, VoiceRoom>,
    channel_id: &str,
    user_id: &str,
) {
    let remove_room = if let Some(room) = rooms.get_mut(channel_id) {
        // 1. Unsubscribe leaving peer from all other streams, telling their owners, and close the
        //    GOP streams their connection's egress still holds open for them.
        let leaving = room.peers.get(user_id);
        for (&track_id, stream) in &mut room.streams {
            let Some(sub) = stream.subscribers.remove(user_id) else {
                continue;
            };
            if stream.info.owner_user_id != user_id {
                send_stream_viewers(&room.peers, channel_id, stream);
            }
            if let Some(peer) = leaving
                && peer.connection_id == sub.connection_id
            {
                send_track_ended(&peer.video_tx, track_id);
            }
        }

        // 2. Stop all video streams published by this peer and notify remaining members.
        let owned_tracks: Vec<u32> = room
            .streams
            .values()
            .filter(|s| s.info.owner_user_id == user_id)
            .map(|s| s.info.video_track_id)
            .collect();
        for track_id in owned_tracks {
            teardown_video_stream(room, channel_id, track_id);
        }

        // 3. Remove peer and emit LeftUserId, plus the shrunken speaker set if they were speaking.
        if let Some(removed) = room.peers.remove(user_id) {
            let left_event = VoiceRoomEvent {
                channel_id: channel_id.to_string(),
                event: Some(voice_room_event::Event::LeftUserId(user_id.to_string())),
            };
            for remaining in room.peers.values() {
                send_room_event(&remaining.events_tx, &remaining.user_id, left_event.clone());
            }
            if removed.speaking.load(Ordering::Relaxed) {
                broadcast_active_speakers(room, channel_id);
            }
        }
        room.peers.is_empty()
    } else {
        false
    };

    if remove_room {
        rooms.remove(channel_id);
    }
}

/// Everyone in `channel_id`, sorted by display name (none if the room no longer exists).
pub(crate) fn channel_participants(
    rooms: &HashMap<String, VoiceRoom>,
    channel_id: &str,
) -> VoiceChannelParticipants {
    let mut participants: Vec<VoiceParticipant> = rooms
        .get(channel_id)
        .map(|room| {
            room.peers
                .values()
                .map(|peer| peer.to_wire(room.is_screen_sharing(&peer.user_id)))
                .collect()
        })
        .unwrap_or_default();
    participants.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    VoiceChannelParticipants {
        channel_id: channel_id.to_string(),
        participants,
    }
}

/// Sorted user IDs of the peers the latest active-speaker sweep counted as speaking.
pub(crate) fn active_speaker_ids(room: &VoiceRoom) -> Vec<String> {
    let mut ids: Vec<String> = room
        .peers
        .values()
        .filter(|p| p.speaking.load(Ordering::Relaxed))
        .map(|p| p.user_id.clone())
        .collect();
    ids.sort_unstable();
    ids
}

pub(crate) fn broadcast_active_speakers(room: &VoiceRoom, channel_id: &str) {
    let event = VoiceRoomEvent {
        channel_id: channel_id.to_string(),
        event: Some(voice_room_event::Event::ActiveSpeakers(ActiveSpeakers {
            user_ids: active_speaker_ids(room),
        })),
    };
    for peer in room.peers.values() {
        send_room_event(&peer.events_tx, &peer.user_id, event.clone());
    }
}

/// Tells `stream`'s owner who is watching it now.
pub(crate) fn send_stream_viewers(
    peers: &HashMap<String, VoicePeer>,
    channel_id: &str,
    stream: &ActiveVideoStream,
) {
    let Some(owner) = peers
        .get(&stream.info.owner_user_id)
        .filter(|owner| owner.connection_id == stream.owner_connection_id)
    else {
        return;
    };
    let mut user_ids: Vec<String> = stream.subscribers.keys().cloned().collect();
    user_ids.sort_unstable();
    let event = VoiceRoomEvent {
        channel_id: channel_id.to_string(),
        event: Some(voice_room_event::Event::StreamViewers(StreamViewers {
            video_track_id: stream.info.video_track_id,
            user_ids,
        })),
    };
    send_room_event(&owner.events_tx, &owner.user_id, event);
}

/// Tells a viewer's egress task to close its open GOP stream for `track_id`.
///
/// Track IDs are never reused, so nothing else would ever close that stream. When the queue is
/// full the message waits for room on a spawned task instead of being dropped; once waiting, it
/// gets the next free slot before any later `try_send`.
pub(crate) fn send_track_ended(tx: &mpsc::Sender<ViewerVideoMessage>, track_id: u32) {
    if let Err(mpsc::error::TrySendError::Full(msg)) =
        tx.try_send(ViewerVideoMessage::TrackEnded { track_id })
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(msg).await;
        });
    }
}

pub(crate) fn send_room_event(
    tx: &mpsc::Sender<VoiceRoomEvent>,
    recipient_id: &str,
    event: VoiceRoomEvent,
) {
    if tx.try_send(event).is_err() {
        warn!(%recipient_id, "dropped VoiceRoomEvent because peer event queue is full or closed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{NO_DROPPED_GOP, VideoSubscriber, gop_is_newer};

    #[test]
    fn gop_order_wraps_around() {
        assert!(gop_is_newer(2, 1));
        assert!(!gop_is_newer(1, 2));
        assert!(!gop_is_newer(7, 7));
        assert!(gop_is_newer(0, u32::MAX));
        assert!(!gop_is_newer(u32::MAX, 0));
    }

    #[test]
    fn dropped_gop_marker_never_moves_back() {
        let sub = VideoSubscriber {
            connection_id: 1,
            include_audio: false,
            dropped_gop: AtomicU64::new(NO_DROPPED_GOP),
        };
        assert!(sub.mark_gop_dropped(2));
        assert!(!sub.mark_gop_dropped(2));
        assert!(!sub.mark_gop_dropped(1));
        assert_eq!(sub.dropped_gop.load(Ordering::Relaxed), 2);
        assert!(sub.mark_gop_dropped(3));
    }
}
