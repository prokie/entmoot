//! Zero-decode passthrough Selective Forwarding Unit (SFU).
//!
//! Routes live audio datagrams and MoQ-style GOP-per-QUIC-stream video frames verbatim using
//! reference-counted [`bytes::Bytes`] buffers without decoding or transcoding media payloads.

mod egress;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use entmoot_proto::media::{AudioPacketHeader, VideoGopHeader};
use entmoot_proto::wire::{
    ActiveSpeakers, ClientCapabilities, StreamViewers, VideoCodec, VideoStreamInfo,
    VideoStreamKind, VoiceChannelParticipants, VoiceKicked, VoiceMoved, VoiceParticipant,
    VoiceRoomEvent, voice_room_event,
};
use thiserror::Error;
use tokio::sync::{RwLock, broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

pub use crate::egress::EgressBudget;
use crate::egress::RateMeter;

/// Minimum interval between forwarded PLI keyframe requests for the same video track.
const PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);

/// Sentinel value stored in [`VideoSubscriber::dropped_gop`] when no GOP is currently skipped.
const NO_DROPPED_GOP: u64 = u64::MAX;

/// Sentinel value stored in [`ActiveVideoStream::latest_gop`] before the first GOP starts.
const NO_GOP_STARTED: u64 = u64::MAX;

/// How long a participant stays an active speaker after their last voice frame flagged
/// [`AudioPacketHeader::FLAG_SPEECH`], bridging the short pauses between words.
const SPEAKER_HOLD: Duration = Duration::from_millis(300);

/// Interval between the active-speaker sweeps run by [`SfuRegistry::spawn_active_speaker_task`].
pub const ACTIVE_SPEAKER_SWEEP_INTERVAL: Duration = Duration::from_millis(50);

/// Updates a [`SfuRegistry::subscribe_voice_channels`] receiver may fall behind by before it
/// lags and has to resubscribe.
const VOICE_CHANNEL_UPDATES_CAPACITY: usize = 256;

/// Errors produced when enqueueing an outgoing media datagram onto a peer transport.
#[derive(Debug, Error)]
pub enum DatagramSendError {
    /// Transport connection is already closed.
    #[error("peer transport closed")]
    Closed,
    /// Datagram exceeded the peer's current QUIC max datagram payload size.
    #[error("datagram exceeds peer MTU")]
    TooLarge,
    /// Transport datagram send buffer is temporarily full (packet dropped).
    #[error("peer datagram queue full")]
    QueueFull,
}

/// Errors returned by SFU video stream signaling operations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum SfuError {
    /// Caller is not currently an active member of a voice room on this connection.
    #[error("user is not in a voice channel")]
    NotInVoice,
    /// Target video stream does not exist in the caller's current voice room.
    #[error("video stream not found in current voice room")]
    StreamNotFound,
    /// Caller attempted to stop a video stream published by another peer or connection.
    #[error("only the stream publisher can stop this video stream")]
    NotStreamOwner,
    /// Stream parameters (dimensions or framerate) fell outside valid bounds.
    #[error("invalid video stream parameters: {0}")]
    InvalidParams(&'static str),
    /// Another viewer would take the server's upload past its egress limit.
    #[error("the server is at its upload limit; try again when fewer streams are being watched")]
    EgressLimitReached,
}

/// Non-blocking zero-copy datagram output sink implemented by each connected peer transport.
pub trait DatagramSink: Send + Sync {
    /// Enqueues a raw media datagram without copying its payload buffer.
    fn send_datagram(&self, payload: Bytes) -> Result<(), DatagramSendError>;
}

/// Zero-copy video messages pushed from the SFU to a subscribed viewer's QUIC egress writer.
#[derive(Debug, Clone)]
pub enum ViewerVideoMessage {
    /// Opens a fresh unidirectional QUIC stream for `(header.track_id, header.gop_id)`.
    /// Any older lagging GOP stream for the same `track_id` should be aborted via `reset()`.
    StartGop {
        /// Parsed 20-byte GOP stream header.
        header: VideoGopHeader,
        /// Pre-encoded 20-byte wire header written verbatim to the new uni-stream.
        raw_header: Bytes,
    },
    /// Appends one zero-copy encoded video frame to the active GOP stream.
    Frame {
        /// SFU-assigned video track ID.
        track_id: u32,
        /// Monotonic GOP identifier this frame belongs to.
        gop_id: u32,
        /// Pre-encoded 18-byte `VideoFrameHeader` wire bytes.
        raw_frame_header: Bytes,
        /// Raw encoded AV1/HEVC/H.264 access unit bytes (ref-counted zero-copy buffer).
        payload: Bytes,
    },
    /// Gracefully closes (`finish()`) the active GOP stream for `(track_id, gop_id)`.
    EndGop {
        /// SFU-assigned video track ID.
        track_id: u32,
        /// GOP identifier to finish.
        gop_id: u32,
    },
    /// Stream stopped, or the viewer unsubscribed or left the voice room; abort/close any open
    /// stream for `track_id`.
    TrackEnded {
        /// SFU-assigned video track ID.
        track_id: u32,
    },
}

/// Descriptor for an active published media track routed verbatim by the SFU.
#[derive(Debug, Clone)]
pub struct PublishedTrack {
    /// SFU-assigned numeric track ID carried in binary media packet headers.
    pub track_id: u32,
    /// User ID of the track publisher.
    pub owner_user_id: String,
    /// Voice channel ID the track belongs to.
    pub channel_id: String,
    /// Media category of this track.
    pub kind: TrackKind,
}

/// Media track classification for routing and priority decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    /// Microphone Opus voice stream.
    VoiceAudio,
    /// Per-application or system stereo Opus stream attached to a screen share.
    ScreenAudio,
    /// Encoded screen or game share video stream.
    ScreenVideo,
    /// Encoded webcam video stream.
    WebcamVideo,
}

/// Parameters supplied when publishing a new screen-share or webcam video stream in a voice room.
#[derive(Debug, Clone, Copy)]
pub struct StartVideoStreamParams {
    /// Screen share or webcam stream kind.
    pub kind: VideoStreamKind,
    /// Encoded bitstream codec (AV1, HEVC, or H.264).
    pub codec: VideoCodec,
    /// Video frame width in pixels (`16..=7680`).
    pub width: u32,
    /// Video frame height in pixels (`16..=4320`).
    pub height: u32,
    /// Target framerate numerator (`1..=240`).
    pub fps_num: u32,
    /// True if encoded with 4:4:4 chroma subsampling for crisp text.
    pub chroma_444: bool,
    /// When true, the SFU also allocates a paired screen/game audio track ID.
    pub with_audio: bool,
}

/// Snapshot returned when a peer joins a voice room.
#[derive(Debug, Clone)]
pub struct JoinVoiceOutcome {
    /// Channel ID joined.
    pub channel_id: String,
    /// SFU-assigned `track_id` the client must stamp into outgoing `AudioPacketHeader`s.
    pub assigned_voice_track_id: u32,
    /// All participants currently in the room (including the joining peer).
    pub participants: Vec<VoiceParticipant>,
    /// All screen/webcam video streams currently active in the room.
    pub active_streams: Vec<VideoStreamInfo>,
    /// Sorted user IDs of the participants speaking at join time.
    pub active_speaker_user_ids: Vec<String>,
}

/// Per-packet/frame fanout accounting returned by SFU forwarding methods.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForwardStats {
    /// Number of subscribed peers that accepted the packet or frame.
    pub delivered: usize,
    /// Number of subscribed peers whose queue or datagram sink dropped the packet or frame.
    pub dropped: usize,
    /// True if the packet/frame was rejected before fanout (malformed, muted, spoofed track ID, or
    /// part of a GOP older than the stream's newest one).
    pub rejected: bool,
}

/// Registration data supplied when a peer joins a voice channel.
pub struct JoinVoicePeer {
    /// Unique identifier for the QUIC connection joining voice (guards against stale disconnects).
    pub connection_id: u64,
    /// Unique server user ID.
    pub user_id: String,
    /// Current user display name for participant snapshots.
    pub display_name: String,
    /// Initial self-mute state.
    pub self_muted: bool,
    /// Initial self-deafen state.
    pub self_deafened: bool,
    /// Media capabilities advertised by this peer's connection in `ClientHello`.
    pub capabilities: Option<ClientCapabilities>,
    /// Zero-copy datagram sink for forwarding incoming audio to this peer.
    pub sink: Arc<dyn DatagramSink>,
    /// Bounded push channel for asynchronous [`VoiceRoomEvent`] notifications.
    pub events_tx: mpsc::Sender<VoiceRoomEvent>,
    /// Bounded push channel for zero-copy [`ViewerVideoMessage`] GOP fanout.
    pub video_tx: mpsc::Sender<ViewerVideoMessage>,
}

struct VoicePeer {
    connection_id: u64,
    user_id: String,
    display_name: String,
    voice_track_id: u32,
    self_muted: bool,
    self_deafened: bool,
    capabilities: Option<ClientCapabilities>,
    sink: Arc<dyn DatagramSink>,
    events_tx: mpsc::Sender<VoiceRoomEvent>,
    video_tx: mpsc::Sender<ViewerVideoMessage>,
    /// [`SfuRegistry::now_ms`] of the last voice frame flagged as speech (`0` = none yet).
    last_speech_ms: AtomicU64,
    /// Whether the latest active-speaker sweep counted this peer as speaking.
    speaking: AtomicBool,
}

impl VoicePeer {
    fn to_wire(&self) -> VoiceParticipant {
        VoiceParticipant {
            user_id: self.user_id.clone(),
            display_name: self.display_name.clone(),
            voice_track_id: self.voice_track_id,
            self_muted: self.self_muted,
            self_deafened: self.self_deafened,
            capabilities: self.capabilities.clone(),
        }
    }
}

struct VideoSubscriber {
    connection_id: u64,
    include_audio: bool,
    /// Tracks a GOP ID whose tail frames are skipped after queue overflow (`NO_DROPPED_GOP` = none).
    dropped_gop: AtomicU64,
}

impl VideoSubscriber {
    /// Skips the rest of `gop_id` for this viewer. Never moves back to an older GOP, so a late
    /// frame of an older GOP cannot stop the skipping of a newer one. Returns `true` if `gop_id`
    /// was not already skipped.
    fn mark_gop_dropped(&self, gop_id: u32) -> bool {
        self.dropped_gop
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current == NO_DROPPED_GOP || gop_is_newer(gop_id, current as u32))
                    .then_some(u64::from(gop_id))
            })
            .is_ok()
    }
}

struct ActiveVideoStream {
    info: VideoStreamInfo,
    owner_connection_id: u64,
    subscribers: HashMap<String, VideoSubscriber>,
    /// Elapsed ms since [`SfuRegistry::started_at`] when the last PLI was forwarded (`0` = never).
    last_pli_ms: AtomicU64,
    /// Newest GOP ID the publisher has started (`NO_GOP_STARTED` = none yet). Each GOP arrives on
    /// its own uni-stream read by its own task, and the publisher sends newer GOPs first, so the
    /// tail of an older GOP can arrive after a newer one started. Such stale messages are dropped.
    latest_gop: AtomicU64,
    /// Bytes the publisher sends, what each new viewer adds to the server's egress. Only
    /// recorded with an egress limit.
    ingress: RateMeter,
}

impl ActiveVideoStream {
    /// Makes `gop_id` the current GOP if it is newer than the current one. Returns `false` for a
    /// repeated or older GOP.
    fn try_advance_gop(&self, gop_id: u32) -> bool {
        self.latest_gop
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                (current == NO_GOP_STARTED || gop_is_newer(gop_id, current as u32))
                    .then_some(u64::from(gop_id))
            })
            .is_ok()
    }

    /// Whether `gop_id` is the newest GOP the publisher has started.
    fn is_current_gop(&self, gop_id: u32) -> bool {
        self.latest_gop.load(Ordering::Relaxed) == u64::from(gop_id)
    }
}

/// Whether GOP `candidate` comes after `current` in wrapping `u32` serial-number order.
fn gop_is_newer(candidate: u32, current: u32) -> bool {
    let diff = candidate.wrapping_sub(current);
    diff != 0 && diff < 0x8000_0000
}

#[derive(Default)]
struct VoiceRoom {
    peers: HashMap<String, VoicePeer>,
    streams: HashMap<u32, ActiveVideoStream>,
    /// Secondary index mapping paired `audio_track_id` -> `video_track_id` for O(1) datagram routing.
    screen_audio_tracks: HashMap<u32, u32>,
}

struct RegistryInner {
    rooms: HashMap<String, VoiceRoom>,
    user_room: HashMap<String, String>,
}

/// Thread-safe in-memory SFU registry managing active voice rooms, video streams, and zero-copy
/// packet routing.
pub struct SfuRegistry {
    started_at: Instant,
    next_track_id: AtomicU32,
    inner: RwLock<RegistryInner>,
    /// Participant list of a voice channel, sent (under the write lock) whenever it changes.
    voice_channels_tx: broadcast::Sender<VoiceChannelParticipants>,
    /// The server's upload budget. Audio is always sent and counted; video is sent while
    /// budget is left.
    egress: Arc<EgressBudget>,
    /// Voice and stream audio sent to peers. Only recorded with an egress limit.
    audio_egress: RateMeter,
}

impl Default for SfuRegistry {
    fn default() -> Self {
        Self::with_egress(Arc::new(EgressBudget::unlimited()))
    }
}

impl SfuRegistry {
    /// Creates a new shared [`SfuRegistry`] without an egress limit.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Creates a new shared [`SfuRegistry`] that keeps its media within `egress`. Voice is
    /// always forwarded. A viewer's video skips the rest of a GOP once the budget runs out, and
    /// [`Self::subscribe_video`] refuses viewers that would take the server past the limit.
    pub fn with_egress_budget(egress: Arc<EgressBudget>) -> Arc<Self> {
        Arc::new(Self::with_egress(egress))
    }

    fn with_egress(egress: Arc<EgressBudget>) -> Self {
        Self {
            started_at: Instant::now(),
            next_track_id: AtomicU32::new(1),
            inner: RwLock::new(RegistryInner {
                rooms: HashMap::new(),
                user_room: HashMap::new(),
            }),
            voice_channels_tx: broadcast::channel(VOICE_CHANNEL_UPDATES_CAPACITY).0,
            egress,
            audio_egress: RateMeter::new(),
        }
    }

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
    fn publish_voice_channel(&self, rooms: &HashMap<String, VoiceRoom>, channel_id: &str) {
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
        let joined_wire = voice_peer.to_wire();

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

        let mut participants: Vec<VoiceParticipant> =
            room.peers.values().map(VoicePeer::to_wire).collect();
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
        let updated = peer.to_wire();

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

    /// Publishes a new screen-share or webcam video stream in the caller's active voice room,
    /// replacing any previous stream of the same [`VideoStreamKind`] owned by the caller.
    pub async fn start_video_stream(
        &self,
        user_id: &str,
        connection_id: u64,
        params: StartVideoStreamParams,
    ) -> Result<VideoStreamInfo, SfuError> {
        if !(16..=7680).contains(&params.width) || !(16..=4320).contains(&params.height) {
            return Err(SfuError::InvalidParams(
                "width must be 16..=7680 and height must be 16..=4320",
            ));
        }
        if !(1..=240).contains(&params.fps_num) {
            return Err(SfuError::InvalidParams("fps_num must be 1..=240"));
        }

        let video_track_id = self.allocate_track_id();
        let audio_track_id = if params.with_audio {
            self.allocate_track_id()
        } else {
            0
        };

        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        let display_name = match room.peers.get(user_id) {
            Some(peer) if peer.connection_id == connection_id => peer.display_name.clone(),
            _ => return Err(SfuError::NotInVoice),
        };

        // Stop any existing stream of the same kind owned by this user before registering the new one.
        let replaced_tracks: Vec<u32> = room
            .streams
            .values()
            .filter(|s| s.info.owner_user_id == user_id && s.info.kind == params.kind as i32)
            .map(|s| s.info.video_track_id)
            .collect();
        for old_track_id in replaced_tracks {
            teardown_video_stream(room, &channel_id, old_track_id);
        }

        let info = VideoStreamInfo {
            owner_user_id: user_id.to_string(),
            owner_display_name: display_name,
            video_track_id,
            audio_track_id,
            kind: params.kind as i32,
            codec: params.codec as i32,
            width: params.width,
            height: params.height,
            fps_num: params.fps_num,
            chroma_444: params.chroma_444,
        };

        room.streams.insert(
            video_track_id,
            ActiveVideoStream {
                info: info.clone(),
                owner_connection_id: connection_id,
                subscribers: HashMap::new(),
                last_pli_ms: AtomicU64::new(0),
                latest_gop: AtomicU64::new(NO_GOP_STARTED),
                ingress: RateMeter::new(),
            },
        );
        if audio_track_id != 0 {
            room.screen_audio_tracks
                .insert(audio_track_id, video_track_id);
        }
        // Nobody watches yet; telling the owner so shows them a viewer count from the start.
        if let Some(stream) = room.streams.get(&video_track_id) {
            send_stream_viewers(&room.peers, &channel_id, stream);
        }

        let started_event = VoiceRoomEvent {
            channel_id: channel_id.clone(),
            event: Some(voice_room_event::Event::StreamStarted(info.clone())),
        };
        for other in room.peers.values() {
            if other.user_id != user_id {
                send_room_event(&other.events_tx, &other.user_id, started_event.clone());
            }
        }

        info!(
            %user_id,
            %channel_id,
            video_track_id,
            audio_track_id,
            kind = ?params.kind,
            codec = ?params.codec,
            width = params.width,
            height = params.height,
            fps = params.fps_num,
            "started published video stream"
        );
        Ok(info)
    }

    /// Stops an active video stream owned by `(user_id, connection_id)` and notifies room peers
    /// and subscribed viewers.
    pub async fn stop_video_stream(
        &self,
        user_id: &str,
        connection_id: u64,
        video_track_id: u32,
    ) -> Result<(), SfuError> {
        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        if !room
            .peers
            .get(user_id)
            .is_some_and(|p| p.connection_id == connection_id)
        {
            return Err(SfuError::NotInVoice);
        }

        match room.streams.get(&video_track_id) {
            Some(stream)
                if stream.info.owner_user_id == user_id
                    && stream.owner_connection_id == connection_id => {}
            Some(_) => return Err(SfuError::NotStreamOwner),
            None => return Err(SfuError::StreamNotFound),
        }

        teardown_video_stream(room, &channel_id, video_track_id);
        info!(%user_id, %channel_id, video_track_id, "stopped published video stream");
        Ok(())
    }

    /// Subscribes a voice room member to an active video stream (opt-in viewing) and immediately
    /// triggers an IDR keyframe request (PLI) to the stream publisher.
    pub async fn subscribe_video(
        &self,
        viewer_user_id: &str,
        viewer_connection_id: u64,
        video_track_id: u32,
        include_audio: bool,
    ) -> Result<VideoStreamInfo, SfuError> {
        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(viewer_user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        // Media the server sends now, for the egress limit check below.
        let egress_now = self
            .egress
            .is_limited()
            .then(|| self.projected_egress(&inner.rooms));
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        if !room
            .peers
            .get(viewer_user_id)
            .is_some_and(|p| p.connection_id == viewer_connection_id)
        {
            return Err(SfuError::NotInVoice);
        }

        let now_ms = self.now_ms();
        let (stream_info, owner_user_id, new_viewer) = {
            let stream = room
                .streams
                .get_mut(&video_track_id)
                .ok_or(SfuError::StreamNotFound)?;
            if let (Some(limit), Some(egress_now)) = (self.egress.limit_bytes_per_sec(), egress_now)
                && !stream.subscribers.contains_key(viewer_user_id)
            {
                let stream_rate = stream.ingress.bytes_per_sec();
                if egress_now.saturating_add(stream_rate) > limit {
                    warn!(
                        %viewer_user_id,
                        %channel_id,
                        video_track_id,
                        egress_kbps = egress_now / 125,
                        stream_kbps = stream_rate / 125,
                        limit_kbps = limit / 125,
                        "refused video subscription over the egress limit"
                    );
                    return Err(SfuError::EgressLimitReached);
                }
            }
            let new_viewer = stream
                .subscribers
                .insert(
                    viewer_user_id.to_string(),
                    VideoSubscriber {
                        connection_id: viewer_connection_id,
                        include_audio,
                        dropped_gop: AtomicU64::new(NO_DROPPED_GOP),
                    },
                )
                .is_none();
            stream.last_pli_ms.store(now_ms, Ordering::Relaxed);
            (
                stream.info.clone(),
                stream.info.owner_user_id.clone(),
                new_viewer,
            )
        };

        // Immediately ask the publisher for a fresh IDR keyframe so the new viewer starts fast.
        if let Some(owner) = room.peers.get(&owner_user_id) {
            send_room_event(
                &owner.events_tx,
                &owner.user_id,
                VoiceRoomEvent {
                    channel_id: channel_id.clone(),
                    event: Some(voice_room_event::Event::KeyframeRequestedTrackId(
                        video_track_id,
                    )),
                },
            );
        }
        if new_viewer && let Some(stream) = room.streams.get(&video_track_id) {
            send_stream_viewers(&room.peers, &channel_id, stream);
        }

        info!(
            %viewer_user_id,
            %channel_id,
            video_track_id,
            include_audio,
            "peer subscribed to video stream"
        );
        Ok(stream_info)
    }

    /// Unsubscribes a viewer from `video_track_id` and signals their video egress task to close
    /// any open GOP stream for that track.
    pub async fn unsubscribe_video(
        &self,
        viewer_user_id: &str,
        viewer_connection_id: u64,
        video_track_id: u32,
    ) -> Result<(), SfuError> {
        let mut inner = self.inner.write().await;
        let channel_id = inner
            .user_room
            .get(viewer_user_id)
            .cloned()
            .ok_or(SfuError::NotInVoice)?;
        let room = inner
            .rooms
            .get_mut(&channel_id)
            .ok_or(SfuError::NotInVoice)?;
        if !room
            .peers
            .get(viewer_user_id)
            .is_some_and(|p| p.connection_id == viewer_connection_id)
        {
            return Err(SfuError::NotInVoice);
        }

        if let Some(stream) = room.streams.get_mut(&video_track_id)
            && stream
                .subscribers
                .get(viewer_user_id)
                .is_some_and(|s| s.connection_id == viewer_connection_id)
        {
            stream.subscribers.remove(viewer_user_id);
            send_stream_viewers(&room.peers, &channel_id, stream);
        }

        if let Some(viewer) = room.peers.get(viewer_user_id) {
            send_track_ended(&viewer.video_tx, video_track_id);
        }

        info!(%viewer_user_id, %channel_id, video_track_id, "peer unsubscribed from video stream");
        Ok(())
    }

    /// Forwards a viewer's PLI (`RequestKeyframe`) to the stream publisher, rate-limited per track
    /// to prevent encoder flooding. Returns `true` if the PLI was delivered.
    pub async fn request_keyframe(
        &self,
        requester_user_id: &str,
        requester_connection_id: u64,
        video_track_id: u32,
    ) -> bool {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(requester_user_id) else {
            return false;
        };
        let Some(room) = inner.rooms.get(channel_id) else {
            return false;
        };
        if !room
            .peers
            .get(requester_user_id)
            .is_some_and(|p| p.connection_id == requester_connection_id)
        {
            return false;
        }
        let Some(stream) = room.streams.get(&video_track_id) else {
            return false;
        };
        let is_subscriber = stream
            .subscribers
            .get(requester_user_id)
            .is_some_and(|s| s.connection_id == requester_connection_id);
        if !is_subscriber {
            debug!(
                %requester_user_id,
                video_track_id,
                "ignored keyframe request from non-subscribed peer"
            );
            return false;
        }
        self.try_send_rate_limited_pli(room, channel_id, stream)
    }

    /// Checks whether `(sender_user_id, connection_id)` owns the published video track named in
    /// `header` so unauthorized unidirectional QUIC streams are rejected immediately.
    pub async fn validate_video_gop_publisher(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        header: &VideoGopHeader,
    ) -> bool {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(sender_user_id) else {
            return false;
        };
        let Some(room) = inner.rooms.get(channel_id) else {
            return false;
        };
        room.streams.get(&header.track_id).is_some_and(|stream| {
            stream.info.owner_user_id == sender_user_id
                && stream.owner_connection_id == connection_id
        })
    }

    /// Begins zero-copy GOP fanout for a validated publisher uni-stream.
    pub async fn forward_video_gop_start(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        header: VideoGopHeader,
        raw_header: Bytes,
    ) -> ForwardStats {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(sender_user_id) else {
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
        let Some(stream) = room.streams.get(&header.track_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        if stream.info.owner_user_id != sender_user_id
            || stream.owner_connection_id != connection_id
        {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }
        if !stream.try_advance_gop(header.gop_id) {
            debug!(
                %sender_user_id,
                track_id = header.track_id,
                gop_id = header.gop_id,
                latest_gop = stream.latest_gop.load(Ordering::Relaxed),
                "dropped GOP that started after a newer one"
            );
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }

        let mut stats = ForwardStats::default();
        let mut trigger_pli = false;
        for (viewer_id, sub) in &stream.subscribers {
            let Some(peer) = room.peers.get(viewer_id) else {
                continue;
            };
            if peer.connection_id != sub.connection_id {
                continue;
            }
            sub.dropped_gop.store(NO_DROPPED_GOP, Ordering::Relaxed);
            match peer.video_tx.try_send(ViewerVideoMessage::StartGop {
                header,
                raw_header: raw_header.clone(),
            }) {
                Ok(()) => stats.delivered += 1,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    sub.mark_gop_dropped(header.gop_id);
                    trigger_pli = true;
                    stats.dropped += 1;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    sub.mark_gop_dropped(header.gop_id);
                    stats.dropped += 1;
                }
            }
        }
        if trigger_pli {
            let _ = self.try_send_rate_limited_pli(room, channel_id, stream);
        }
        stats
    }

    /// Fans out one encoded video frame (`raw_frame_header` + zero-copy `payload`) to all
    /// subscribed viewers without decoding or blocking on congested viewers.
    pub async fn forward_video_frame(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        track_id: u32,
        gop_id: u32,
        raw_frame_header: Bytes,
        payload: Bytes,
    ) -> ForwardStats {
        let inner = self.inner.read().await;
        let Some(channel_id) = inner.user_room.get(sender_user_id) else {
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
        let Some(stream) = room.streams.get(&track_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        if stream.info.owner_user_id != sender_user_id
            || stream.owner_connection_id != connection_id
        {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }
        if !stream.is_current_gop(gop_id) {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }

        let frame_bytes = raw_frame_header.len() + payload.len();
        if self.egress.is_limited() {
            stream.ingress.record(frame_bytes);
        }
        let mut stats = ForwardStats::default();
        let mut trigger_pli = false;
        let gop_u64 = u64::from(gop_id);
        // Viewers late in the order are the first to go without when the egress budget runs
        // out, so each GOP starts at a different viewer.
        let viewers = stream.subscribers.len();
        let first = gop_id as usize % viewers.max(1);
        for (viewer_id, sub) in stream.subscribers.iter().cycle().skip(first).take(viewers) {
            let Some(peer) = room.peers.get(viewer_id) else {
                continue;
            };
            if peer.connection_id != sub.connection_id {
                continue;
            }
            if sub.dropped_gop.load(Ordering::Relaxed) == gop_u64 {
                stats.dropped += 1;
                continue;
            }
            if !self.egress.try_spend(frame_bytes) {
                // The viewer resumes at the next GOP's keyframe. No PLI: an early keyframe
                // would only cost more of the budget.
                if sub.mark_gop_dropped(gop_id) {
                    debug!(
                        %viewer_id,
                        track_id,
                        gop_id,
                        "skipping the rest of a GOP for a viewer at the egress limit"
                    );
                }
                stats.dropped += 1;
                continue;
            }
            match peer.video_tx.try_send(ViewerVideoMessage::Frame {
                track_id,
                gop_id,
                raw_frame_header: raw_frame_header.clone(),
                payload: payload.clone(),
            }) {
                Ok(()) => stats.delivered += 1,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Skip remaining P-frames of this GOP for this lagging viewer and send a
                    // rate-limited PLI so their picture recovers in ~1 RTT rather than 2 s.
                    if sub.mark_gop_dropped(gop_id) {
                        trigger_pli = true;
                    }
                    stats.dropped += 1;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    sub.mark_gop_dropped(gop_id);
                    stats.dropped += 1;
                }
            }
        }
        if trigger_pli {
            let _ = self.try_send_rate_limited_pli(room, channel_id, stream);
        }
        stats
    }

    /// Signals subscribed viewers to gracefully `finish()` the completed GOP stream.
    pub async fn forward_video_gop_end(
        &self,
        sender_user_id: &str,
        connection_id: u64,
        track_id: u32,
        gop_id: u32,
    ) -> ForwardStats {
        let inner = self.inner.read().await;
        let Some(room) = inner
            .user_room
            .get(sender_user_id)
            .and_then(|ch| inner.rooms.get(ch))
        else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        let Some(stream) = room.streams.get(&track_id) else {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        };
        if stream.info.owner_user_id != sender_user_id
            || stream.owner_connection_id != connection_id
        {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }
        if !stream.is_current_gop(gop_id) {
            return ForwardStats {
                rejected: true,
                ..ForwardStats::default()
            };
        }

        let mut stats = ForwardStats::default();
        let gop_u64 = u64::from(gop_id);
        for (viewer_id, sub) in &stream.subscribers {
            let Some(peer) = room.peers.get(viewer_id) else {
                continue;
            };
            if peer.connection_id != sub.connection_id {
                continue;
            }
            if sub.dropped_gop.load(Ordering::Relaxed) == gop_u64 {
                continue;
            }
            match peer
                .video_tx
                .try_send(ViewerVideoMessage::EndGop { track_id, gop_id })
            {
                Ok(()) => stats.delivered += 1,
                Err(_) => stats.dropped += 1,
            }
        }
        stats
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
            if header.flags & AudioPacketHeader::FLAG_SPEECH != 0 {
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

    /// Recomputes who is speaking in every room and sends [`ActiveSpeakers`] to all participants
    /// of each room whose speaker set changed since the previous sweep.
    pub async fn sweep_active_speakers(&self) {
        self.sweep_active_speakers_at(self.now_ms()).await;
    }

    async fn sweep_active_speakers_at(&self, now_ms: u64) {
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

    fn now_ms(&self) -> u64 {
        (self.started_at.elapsed().as_millis() as u64).max(1)
    }

    /// Charges audio sent to peers to the egress budget. Audio is never held back for it.
    fn count_audio_egress(&self, bytes: usize) {
        if bytes == 0 || !self.egress.is_limited() {
            return;
        }
        self.egress.spend_always(bytes);
        self.audio_egress.record(bytes);
    }

    /// Bytes per second of media the server sends: recent audio, plus each video stream's
    /// rate once per viewer. Counts what viewers would get even while the egress limit holds
    /// some of it back.
    fn projected_egress(&self, rooms: &HashMap<String, VoiceRoom>) -> u64 {
        let video: u64 = rooms
            .values()
            .flat_map(|room| room.streams.values())
            .map(|stream| {
                stream
                    .ingress
                    .bytes_per_sec()
                    .saturating_mul(stream.subscribers.len() as u64)
            })
            .fold(0, u64::saturating_add);
        video.saturating_add(self.audio_egress.bytes_per_sec())
    }

    fn try_send_rate_limited_pli(
        &self,
        room: &VoiceRoom,
        channel_id: &str,
        stream: &ActiveVideoStream,
    ) -> bool {
        let now_ms = self.now_ms();
        let min_gap = PLI_MIN_INTERVAL.as_millis() as u64;
        loop {
            let prev = stream.last_pli_ms.load(Ordering::Relaxed);
            if prev != 0 && now_ms.saturating_sub(prev) < min_gap {
                return false;
            }
            if stream
                .last_pli_ms
                .compare_exchange(prev, now_ms, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
        if let Some(owner) = room.peers.get(&stream.info.owner_user_id) {
            send_room_event(
                &owner.events_tx,
                &owner.user_id,
                VoiceRoomEvent {
                    channel_id: channel_id.to_string(),
                    event: Some(voice_room_event::Event::KeyframeRequestedTrackId(
                        stream.info.video_track_id,
                    )),
                },
            );
            return true;
        }
        false
    }

    fn allocate_track_id(&self) -> u32 {
        loop {
            let id = self.next_track_id.fetch_add(1, Ordering::Relaxed);
            if id != 0 {
                return id;
            }
        }
    }
}

fn teardown_video_stream(room: &mut VoiceRoom, channel_id: &str, video_track_id: u32) {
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

fn remove_peer_from_room(rooms: &mut HashMap<String, VoiceRoom>, channel_id: &str, user_id: &str) {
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
fn channel_participants(
    rooms: &HashMap<String, VoiceRoom>,
    channel_id: &str,
) -> VoiceChannelParticipants {
    let mut participants: Vec<VoiceParticipant> = rooms
        .get(channel_id)
        .map(|room| room.peers.values().map(VoicePeer::to_wire).collect())
        .unwrap_or_default();
    participants.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    VoiceChannelParticipants {
        channel_id: channel_id.to_string(),
        participants,
    }
}

/// Sorted user IDs of the peers the latest active-speaker sweep counted as speaking.
fn active_speaker_ids(room: &VoiceRoom) -> Vec<String> {
    let mut ids: Vec<String> = room
        .peers
        .values()
        .filter(|p| p.speaking.load(Ordering::Relaxed))
        .map(|p| p.user_id.clone())
        .collect();
    ids.sort_unstable();
    ids
}

fn broadcast_active_speakers(room: &VoiceRoom, channel_id: &str) {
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
fn send_stream_viewers(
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
fn send_track_ended(tx: &mpsc::Sender<ViewerVideoMessage>, track_id: u32) {
    if let Err(mpsc::error::TrySendError::Full(msg)) =
        tx.try_send(ViewerVideoMessage::TrackEnded { track_id })
    {
        let tx = tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(msg).await;
        });
    }
}

fn send_room_event(tx: &mpsc::Sender<VoiceRoomEvent>, recipient_id: &str, event: VoiceRoomEvent) {
    if tx.try_send(event).is_err() {
        warn!(%recipient_id, "dropped VoiceRoomEvent because peer event queue is full or closed");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use bytes::BytesMut;
    use entmoot_proto::media::{AudioCodecId, VideoCodecId, VideoFrameHeader};

    use super::*;

    #[derive(Default)]
    struct MockSink {
        received: Mutex<Vec<Bytes>>,
    }

    impl MockSink {
        fn take_all(&self) -> Vec<Bytes> {
            std::mem::take(&mut *self.received.lock().unwrap())
        }
    }

    impl DatagramSink for MockSink {
        fn send_datagram(&self, payload: Bytes) -> Result<(), DatagramSendError> {
            self.received.lock().unwrap().push(payload);
            Ok(())
        }
    }

    fn build_audio_packet(track_id: u32, flags: u8, seq: u32, body: &[u8]) -> Bytes {
        let hdr = AudioPacketHeader {
            flags,
            codec: AudioCodecId::Opus,
            track_id,
            seq,
            timestamp_us: 20_000 * u64::from(seq),
        };
        let mut buf = BytesMut::with_capacity(AudioPacketHeader::ENCODED_LEN + body.len());
        hdr.encode(&mut buf);
        buf.extend_from_slice(body);
        buf.freeze()
    }

    fn encode_gop_header(header: VideoGopHeader) -> Bytes {
        let mut buf = BytesMut::with_capacity(VideoGopHeader::ENCODED_LEN);
        header.encode(&mut buf);
        buf.freeze()
    }

    fn encode_frame_header(header: VideoFrameHeader) -> Bytes {
        let mut buf = BytesMut::with_capacity(VideoFrameHeader::ENCODED_LEN);
        header.encode(&mut buf);
        buf.freeze()
    }

    #[tokio::test]
    async fn zero_copy_fanout_respects_mute_deafen_and_track_validation() {
        let sfu = SfuRegistry::new();

        let alice_sink = Arc::new(MockSink::default());
        let bob_sink = Arc::new(MockSink::default());
        let carol_sink = Arc::new(MockSink::default());

        let (alice_tx, mut alice_ev) = mpsc::channel(16);
        let (bob_tx, _bob_ev) = mpsc::channel(16);
        let (carol_tx, _carol_ev) = mpsc::channel(16);
        let (alice_vtx, _alice_vrx) = mpsc::channel(16);
        let (bob_vtx, _bob_vrx) = mpsc::channel(16);
        let (carol_vtx, _carol_vrx) = mpsc::channel(16);

        let alice = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 1,
                    user_id: "u1".into(),
                    display_name: "Alice".into(),
                    self_muted: false,
                    self_deafened: false,
                    capabilities: None,
                    sink: alice_sink.clone(),
                    events_tx: alice_tx,
                    video_tx: alice_vtx,
                },
            )
            .await;

        let bob = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 2,
                    user_id: "u2".into(),
                    display_name: "Bob".into(),
                    self_muted: false,
                    self_deafened: false,
                    capabilities: None,
                    sink: bob_sink.clone(),
                    events_tx: bob_tx,
                    video_tx: bob_vtx,
                },
            )
            .await;

        let _carol = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 3,
                    user_id: "u3".into(),
                    display_name: "Carol".into(),
                    self_muted: false,
                    self_deafened: true,
                    capabilities: None,
                    sink: carol_sink.clone(),
                    events_tx: carol_tx,
                    video_tx: carol_vtx,
                },
            )
            .await;

        let ev1 = alice_ev.recv().await.unwrap();
        assert!(matches!(ev1.event, Some(voice_room_event::Event::Joined(p)) if p.user_id == "u2"));
        let ev2 = alice_ev.recv().await.unwrap();
        assert!(matches!(ev2.event, Some(voice_room_event::Event::Joined(p)) if p.user_id == "u3"));

        let pkt = build_audio_packet(
            alice.assigned_voice_track_id,
            AudioPacketHeader::FLAG_STEREO,
            1,
            b"opus-frame",
        );
        let stats = sfu.forward_audio_datagram("u1", 1, pkt.clone()).await;
        assert_eq!(
            stats,
            ForwardStats {
                delivered: 1,
                dropped: 0,
                rejected: false
            }
        );
        assert!(alice_sink.take_all().is_empty());
        assert_eq!(bob_sink.take_all(), vec![pkt]);
        assert!(carol_sink.take_all().is_empty());

        let spoofed = build_audio_packet(
            bob.assigned_voice_track_id,
            AudioPacketHeader::FLAG_STEREO,
            2,
            b"spoof",
        );
        let stats = sfu.forward_audio_datagram("u1", 1, spoofed).await;
        assert!(stats.rejected);
        assert!(bob_sink.take_all().is_empty());

        sfu.set_voice_state("u1", 1, true, false).await.unwrap();
        let muted_pkt = build_audio_packet(
            alice.assigned_voice_track_id,
            AudioPacketHeader::FLAG_STEREO,
            3,
            b"muted",
        );
        assert!(
            sfu.forward_audio_datagram("u1", 1, muted_pkt)
                .await
                .rejected
        );

        sfu.leave_voice("u1", 1).await;
        sfu.leave_voice("u2", 2).await;
        sfu.leave_voice("u3", 3).await;
        assert_eq!(sfu.room_count().await, 0);
    }

    fn join_peer(
        user_id: &str,
        connection_id: u64,
    ) -> (
        JoinVoicePeer,
        mpsc::Receiver<VoiceRoomEvent>,
        mpsc::Receiver<ViewerVideoMessage>,
    ) {
        let (events_tx, events_rx) = mpsc::channel(64);
        let (video_tx, video_rx) = mpsc::channel(16);
        let peer = JoinVoicePeer {
            connection_id,
            user_id: user_id.into(),
            display_name: user_id.into(),
            self_muted: false,
            self_deafened: false,
            capabilities: None,
            sink: Arc::new(MockSink::default()),
            events_tx,
            video_tx,
        };
        (peer, events_rx, video_rx)
    }

    /// Drains queued events and returns the viewer lists sent for `track`, in order.
    fn viewer_events(rx: &mut mpsc::Receiver<VoiceRoomEvent>, track: u32) -> Vec<Vec<String>> {
        let mut lists = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Some(voice_room_event::Event::StreamViewers(v)) = ev.event
                && v.video_track_id == track
            {
                lists.push(v.user_ids);
            }
        }
        lists
    }

    /// The next queued event that is not a viewer list.
    fn next_non_viewer_event(rx: &mut mpsc::Receiver<VoiceRoomEvent>) -> Option<VoiceRoomEvent> {
        loop {
            let ev = rx.try_recv().ok()?;
            if !matches!(ev.event, Some(voice_room_event::Event::StreamViewers(_))) {
                return Some(ev);
            }
        }
    }

    /// Drains queued events and returns the speaker sets of the `ActiveSpeakers` ones, in order.
    fn speaker_events(rx: &mut mpsc::Receiver<VoiceRoomEvent>) -> Vec<Vec<String>> {
        let mut sets = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let Some(voice_room_event::Event::ActiveSpeakers(s)) = ev.event {
                sets.push(s.user_ids);
            }
        }
        sets
    }

    #[tokio::test]
    async fn active_speakers_follow_speech_flags_hold_mute_and_leave() {
        let sfu = SfuRegistry::new();
        let (alice_peer, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (bob_peer, mut bob_ev, _bob_vrx) = join_peer("bob", 2);
        let alice = sfu.join_voice("lounge", alice_peer).await;
        let bob = sfu.join_voice("lounge", bob_peer).await;
        assert!(bob.active_speaker_user_ids.is_empty());

        // Frames without the speech flag (e.g. Open Mic background noise) are not speech.
        let quiet = build_audio_packet(alice.assigned_voice_track_id, 0, 1, b"noise");
        assert!(!sfu.forward_audio_datagram("alice", 1, quiet).await.rejected);
        sfu.sweep_active_speakers().await;
        assert!(speaker_events(&mut bob_ev).is_empty());

        let speech = |seq| {
            build_audio_packet(
                alice.assigned_voice_track_id,
                AudioPacketHeader::FLAG_SPEECH,
                seq,
                b"speech",
            )
        };
        assert!(
            !sfu.forward_audio_datagram("alice", 1, speech(2))
                .await
                .rejected
        );
        sfu.sweep_active_speakers().await;
        assert_eq!(speaker_events(&mut bob_ev), vec![vec!["alice".to_string()]]);
        assert_eq!(
            speaker_events(&mut alice_ev),
            vec![vec!["alice".to_string()]]
        );

        // An unchanged set is not re-sent, and late joiners get it in their join snapshot.
        sfu.sweep_active_speakers().await;
        assert!(speaker_events(&mut bob_ev).is_empty());
        let (carol_peer, mut carol_ev, _carol_vrx) = join_peer("carol", 3);
        let carol = sfu.join_voice("lounge", carol_peer).await;
        assert_eq!(carol.active_speaker_user_ids, vec!["alice".to_string()]);

        // The speaker is dropped once the hold time passes without speech.
        let later = sfu.now_ms() + SPEAKER_HOLD.as_millis() as u64 + 1;
        sfu.sweep_active_speakers_at(later).await;
        assert_eq!(speaker_events(&mut bob_ev), vec![Vec::<String>::new()]);
        assert_eq!(speaker_events(&mut carol_ev), vec![Vec::<String>::new()]);

        // Muting ends speaking immediately, without waiting for the hold time.
        assert!(
            !sfu.forward_audio_datagram("alice", 1, speech(3))
                .await
                .rejected
        );
        sfu.sweep_active_speakers().await;
        assert_eq!(speaker_events(&mut bob_ev), vec![vec!["alice".to_string()]]);
        sfu.set_voice_state("alice", 1, true, false).await.unwrap();
        sfu.sweep_active_speakers().await;
        assert_eq!(speaker_events(&mut bob_ev), vec![Vec::<String>::new()]);

        // Leaving while speaking sends the shrunken set right away.
        sfu.set_voice_state("alice", 1, false, false).await.unwrap();
        assert!(
            !sfu.forward_audio_datagram("alice", 1, speech(4))
                .await
                .rejected
        );
        sfu.sweep_active_speakers().await;
        assert_eq!(speaker_events(&mut bob_ev), vec![vec!["alice".to_string()]]);
        sfu.leave_voice("alice", 1).await;
        assert_eq!(speaker_events(&mut bob_ev), vec![Vec::<String>::new()]);
        assert_eq!(speaker_events(&mut carol_ev).last(), Some(&Vec::new()));
    }

    /// Drains queued voice channel updates as `(channel_id, [(user_id, muted)])`.
    fn channel_updates(
        rx: &mut broadcast::Receiver<VoiceChannelParticipants>,
    ) -> Vec<(String, Vec<(String, bool)>)> {
        let mut updates = Vec::new();
        while let Ok(update) = rx.try_recv() {
            let people = update
                .participants
                .into_iter()
                .map(|p| (p.user_id, p.self_muted))
                .collect();
            updates.push((update.channel_id, people));
        }
        updates
    }

    #[tokio::test]
    async fn voice_channel_participants_are_published_to_subscribers() {
        let sfu = SfuRegistry::new();
        let (mut rx, snapshot) = sfu.subscribe_voice_channels().await;
        assert!(snapshot.is_empty());

        let (alice_peer, _alice_ev, _alice_vrx) = join_peer("alice", 1);
        sfu.join_voice("lounge", alice_peer).await;
        let alice = || ("alice".to_string(), false);
        assert_eq!(
            channel_updates(&mut rx),
            vec![("lounge".to_string(), vec![alice()])]
        );

        // A late subscriber starts from a snapshot instead of the history.
        let (bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
        sfu.join_voice("lobby", bob_peer).await;
        let (mut late_rx, snapshot) = sfu.subscribe_voice_channels().await;
        let snapshot: Vec<(String, usize)> = snapshot
            .into_iter()
            .map(|c| (c.channel_id, c.participants.len()))
            .collect();
        assert_eq!(
            snapshot,
            vec![("lobby".to_string(), 1), ("lounge".to_string(), 1)]
        );
        assert!(channel_updates(&mut late_rx).is_empty());

        sfu.set_voice_state("alice", 1, true, false).await.unwrap();
        let alice_muted = ("alice".to_string(), true);
        let bob = ("bob".to_string(), false);
        assert_eq!(
            channel_updates(&mut late_rx),
            vec![("lounge".to_string(), vec![alice_muted])]
        );

        // Switching channels updates both; leaving empties the channel.
        let (alice_peer, _alice_ev2, _alice_vrx2) = join_peer("alice", 1);
        sfu.join_voice("lobby", alice_peer).await;
        assert_eq!(
            channel_updates(&mut late_rx),
            vec![
                ("lounge".to_string(), vec![]),
                ("lobby".to_string(), vec![alice(), bob.clone()]),
            ]
        );
        sfu.leave_voice("alice", 1).await;
        sfu.leave_voice("bob", 2).await;
        assert_eq!(
            channel_updates(&mut late_rx),
            vec![
                ("lobby".to_string(), vec![bob]),
                ("lobby".to_string(), vec![]),
            ]
        );
        assert_eq!(channel_updates(&mut rx).len(), 6);
    }

    #[tokio::test]
    async fn closing_a_voice_room_removes_everyone_in_it() {
        let sfu = SfuRegistry::new();
        let (alice_peer, _alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
        let (carol_peer, mut carol_ev, _carol_vrx) = join_peer("carol", 3);
        sfu.join_voice("lounge", alice_peer).await;
        sfu.join_voice("lounge", bob_peer).await;
        sfu.join_voice("lobby", carol_peer).await;
        let (mut rx, _) = sfu.subscribe_voice_channels().await;

        assert_eq!(sfu.close_voice_room("lounge").await, 2);
        assert_eq!(sfu.room_count().await, 1);
        assert_eq!(
            channel_updates(&mut rx),
            vec![("lounge".to_string(), vec![])]
        );
        // Nobody is left to leave, and the other room is untouched.
        assert_eq!(sfu.leave_voice("alice", 1).await, None);
        assert!(carol_ev.try_recv().is_err());
        assert_eq!(sfu.close_voice_room("lounge").await, 0);

        // The removed peers can join again.
        let (alice_peer, _alice_ev, _alice_vrx) = join_peer("alice", 1);
        let joined = sfu.join_voice("lobby", alice_peer).await;
        assert_eq!(joined.participants.len(), 2);
    }

    #[tokio::test]
    async fn kicking_removes_a_peer_and_tells_them() {
        let sfu = SfuRegistry::new();
        let (alice_peer, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (bob_peer, mut bob_ev, _bob_vrx) = join_peer("bob", 2);
        sfu.join_voice("lounge", alice_peer).await;
        sfu.join_voice("lounge", bob_peer).await;
        while alice_ev.try_recv().is_ok() {}
        while bob_ev.try_recv().is_ok() {}
        let (mut rx, _) = sfu.subscribe_voice_channels().await;

        assert_eq!(
            sfu.kick_from_voice("bob", "alice").await.as_deref(),
            Some("lounge")
        );
        let kicked = bob_ev.try_recv().unwrap();
        assert_eq!(kicked.channel_id, "lounge");
        assert!(matches!(
            kicked.event,
            Some(voice_room_event::Event::Kicked(VoiceKicked { by_user_id })) if by_user_id == "alice"
        ));
        assert!(matches!(
            alice_ev.try_recv().unwrap().event,
            Some(voice_room_event::Event::LeftUserId(uid)) if uid == "bob"
        ));
        let updates = channel_updates(&mut rx);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, "lounge");
        assert_eq!(updates[0].1.len(), 1);

        // Someone in no room cannot be kicked; the kicked peer can join again.
        assert_eq!(sfu.kick_from_voice("bob", "alice").await, None);
        let (bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
        assert_eq!(
            sfu.join_voice("lounge", bob_peer).await.participants.len(),
            2
        );
    }

    #[tokio::test]
    async fn moving_tells_the_peer_which_channel_to_join() {
        let sfu = SfuRegistry::new();
        let (bob_peer, mut bob_ev, _bob_vrx) = join_peer("bob", 1);
        sfu.join_voice("lounge", bob_peer).await;
        while bob_ev.try_recv().is_ok() {}

        // Moving to the same channel is a no-op with no event.
        assert_eq!(
            sfu.move_voice_user("bob", "lounge", "alice")
                .await
                .as_deref(),
            Some("lounge")
        );
        assert!(bob_ev.try_recv().is_err());

        // Moving to another channel delivers VoiceMoved only to that peer.
        assert_eq!(
            sfu.move_voice_user("bob", "gaming", "alice")
                .await
                .as_deref(),
            Some("lounge")
        );
        let moved = bob_ev.try_recv().unwrap();
        assert_eq!(moved.channel_id, "lounge");
        assert!(matches!(
            moved.event,
            Some(voice_room_event::Event::Moved(VoiceMoved {
                target_channel_id,
                by_user_id,
            })) if target_channel_id == "gaming" && by_user_id == "alice"
        ));

        // Someone not in voice returns None.
        assert_eq!(sfu.move_voice_user("carol", "gaming", "alice").await, None);
    }

    #[tokio::test]
    async fn stale_connection_disconnect_does_not_evict_reconnected_peer() {
        let sfu = SfuRegistry::new();
        let bob_sink = Arc::new(MockSink::default());
        let alice_old_sink = Arc::new(MockSink::default());
        let alice_new_sink = Arc::new(MockSink::default());

        let (bob_tx, _bob_ev) = mpsc::channel(16);
        let (alice_old_tx, _alice_old_ev) = mpsc::channel(16);
        let (alice_new_tx, _alice_new_ev) = mpsc::channel(16);
        let (bob_vtx, _bob_vrx) = mpsc::channel(16);
        let (alice_old_vtx, _alice_old_vrx) = mpsc::channel(16);
        let (alice_new_vtx, _alice_new_vrx) = mpsc::channel(16);

        let _bob = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 10,
                    user_id: "bob".into(),
                    display_name: "Bob".into(),
                    self_muted: false,
                    self_deafened: false,
                    capabilities: None,
                    sink: bob_sink.clone(),
                    events_tx: bob_tx,
                    video_tx: bob_vtx,
                },
            )
            .await;

        let alice_old = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 11,
                    user_id: "alice".into(),
                    display_name: "Alice".into(),
                    self_muted: false,
                    self_deafened: false,
                    capabilities: None,
                    sink: alice_old_sink,
                    events_tx: alice_old_tx,
                    video_tx: alice_old_vtx,
                },
            )
            .await;

        let alice_new = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 12,
                    user_id: "alice".into(),
                    display_name: "Alice".into(),
                    self_muted: false,
                    self_deafened: false,
                    capabilities: None,
                    sink: alice_new_sink,
                    events_tx: alice_new_tx,
                    video_tx: alice_new_vtx,
                },
            )
            .await;

        assert!(sfu.set_voice_state("alice", 11, true, true).await.is_none());
        let stale_pkt = build_audio_packet(
            alice_old.assigned_voice_track_id,
            AudioPacketHeader::FLAG_STEREO,
            1,
            b"stale",
        );
        assert!(
            sfu.forward_audio_datagram("alice", 11, stale_pkt)
                .await
                .rejected
        );
        assert!(sfu.leave_voice("alice", 11).await.is_none());

        let fresh_pkt = build_audio_packet(
            alice_new.assigned_voice_track_id,
            AudioPacketHeader::FLAG_STEREO,
            2,
            b"fresh",
        );
        let stats = sfu
            .forward_audio_datagram("alice", 12, fresh_pkt.clone())
            .await;
        assert_eq!(stats.delivered, 1);
        assert!(!stats.rejected);
        assert_eq!(bob_sink.take_all(), vec![fresh_pkt]);

        assert_eq!(
            sfu.leave_voice("alice", 12).await.as_deref(),
            Some("lounge")
        );
    }

    #[tokio::test]
    async fn video_opt_in_fanout_paired_screen_audio_pli_and_slow_viewer_skip() {
        let sfu = SfuRegistry::new();
        let alice_sink = Arc::new(MockSink::default());
        let bob_sink = Arc::new(MockSink::default());
        let carol_sink = Arc::new(MockSink::default());

        let (alice_tx, mut alice_ev) = mpsc::channel(16);
        let (bob_tx, mut bob_ev) = mpsc::channel(16);
        let (carol_tx, _carol_ev) = mpsc::channel(16);
        let (alice_vtx, _alice_vrx) = mpsc::channel(16);
        let (bob_vtx, mut bob_vrx) = mpsc::channel(16);
        // Tiny 1-slot queue for Carol to simulate a congested/slow viewer.
        let (carol_vtx, mut carol_vrx) = mpsc::channel(1);

        let _alice = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 1,
                    user_id: "alice".into(),
                    display_name: "Alice".into(),
                    self_muted: true, // Mic muted: screen audio must STILL forward!
                    self_deafened: false,
                    capabilities: None,
                    sink: alice_sink,
                    events_tx: alice_tx,
                    video_tx: alice_vtx,
                },
            )
            .await;

        let _bob = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 2,
                    user_id: "bob".into(),
                    display_name: "Bob".into(),
                    self_muted: false,
                    self_deafened: false,
                    capabilities: None,
                    sink: bob_sink.clone(),
                    events_tx: bob_tx,
                    video_tx: bob_vtx,
                },
            )
            .await;

        let _carol = sfu
            .join_voice(
                "lounge",
                JoinVoicePeer {
                    connection_id: 3,
                    user_id: "carol".into(),
                    display_name: "Carol".into(),
                    self_muted: false,
                    self_deafened: false,
                    capabilities: None,
                    sink: carol_sink.clone(),
                    events_tx: carol_tx,
                    video_tx: carol_vtx,
                },
            )
            .await;
        // Drain Join events on Alice & Bob.
        let _ = alice_ev.recv().await;
        let _ = alice_ev.recv().await;
        let _ = bob_ev.recv().await;

        // Alice starts a 1440p60 AV1 screen share with paired stereo game audio.
        let stream = sfu
            .start_video_stream(
                "alice",
                1,
                StartVideoStreamParams {
                    kind: VideoStreamKind::VideoStreamScreen,
                    codec: VideoCodec::Av1,
                    width: 2560,
                    height: 1440,
                    fps_num: 60,
                    chroma_444: true,
                    with_audio: true,
                },
            )
            .await
            .unwrap();
        assert_ne!(stream.video_track_id, 0);
        assert_ne!(stream.audio_track_id, 0);

        let ev = bob_ev.recv().await.unwrap();
        assert!(matches!(
            ev.event,
            Some(voice_room_event::Event::StreamStarted(s)) if s.video_track_id == stream.video_track_id
        ));

        // Before anyone subscribes, GOP fanout delivers to 0 viewers (opt-in viewing).
        let gop0 = VideoGopHeader {
            codec: VideoCodecId::Av1,
            layer_id: 0,
            flags: VideoGopHeader::FLAG_SCREEN_SHARE | VideoGopHeader::FLAG_CHROMA_444,
            track_id: stream.video_track_id,
            gop_id: 0,
            width: 2560,
            height: 1440,
            fps_num: 60,
        };
        assert_eq!(
            sfu.forward_video_gop_start("alice", 1, gop0, encode_gop_header(gop0))
                .await
                .delivered,
            0
        );

        // Bob subscribes WITH audio; Alice immediately receives an IDR keyframe request (PLI).
        sfu.subscribe_video("bob", 2, stream.video_track_id, true)
            .await
            .unwrap();
        let pli = next_non_viewer_event(&mut alice_ev).unwrap();
        assert!(matches!(
            pli.event,
            Some(voice_room_event::Event::KeyframeRequestedTrackId(tid))
                if tid == stream.video_track_id
        ));

        // Immediate repeat PLI within 250ms cooldown is rate-limited.
        assert!(!sfu.request_keyframe("bob", 2, stream.video_track_id).await);

        // Carol subscribes WITHOUT audio.
        sfu.subscribe_video("carol", 3, stream.video_track_id, false)
            .await
            .unwrap();
        let _ = next_non_viewer_event(&mut alice_ev).unwrap();

        // Screen audio forwards ONLY to Bob (not Carol, even though Alice's mic is muted).
        let game_pkt = build_audio_packet(
            stream.audio_track_id,
            AudioPacketHeader::FLAG_STEREO | AudioPacketHeader::FLAG_SCREEN_AUDIO,
            1,
            b"game-audio-opus",
        );
        let audio_stats = sfu
            .forward_audio_datagram("alice", 1, game_pkt.clone())
            .await;
        assert_eq!(audio_stats.delivered, 1);
        assert_eq!(bob_sink.take_all(), vec![game_pkt]);
        assert!(carol_sink.take_all().is_empty());

        // Forward GOP 1 after PLI cooldown: Carol's 1-slot queue accepts StartGop, then overflows
        // on frame 0, skipping frame 1 AND automatically sending a recovery PLI to Alice.
        tokio::time::sleep(Duration::from_millis(260)).await;
        let gop1 = VideoGopHeader { gop_id: 1, ..gop0 };
        let start_stats = sfu
            .forward_video_gop_start("alice", 1, gop1, encode_gop_header(gop1))
            .await;
        assert_eq!(start_stats.delivered, 2);

        let f0 = VideoFrameHeader {
            frame_idx: 0,
            flags: VideoFrameHeader::FLAG_KEYFRAME,
            pts_us: 0,
            payload_len: 5,
        };
        let f0_stats = sfu
            .forward_video_frame(
                "alice",
                1,
                stream.video_track_id,
                1,
                encode_frame_header(f0),
                Bytes::from_static(b"idr-0"),
            )
            .await;
        assert_eq!(f0_stats.delivered, 1);
        assert_eq!(f0_stats.dropped, 1);
        let overflow_pli = next_non_viewer_event(&mut alice_ev)
            .expect("first dropped frame on viewer overflow must trigger recovery PLI");
        assert!(matches!(
            overflow_pli.event,
            Some(voice_room_event::Event::KeyframeRequestedTrackId(tid))
                if tid == stream.video_track_id
        ));

        // Even if Carol drains StartGop now, remaining P-frame 1 of GOP 1 is still skipped cleanly.
        let _ = carol_vrx.try_recv().unwrap();
        let f1 = VideoFrameHeader {
            frame_idx: 1,
            flags: 0,
            pts_us: 16_666,
            payload_len: 5,
        };
        let f1_stats = sfu
            .forward_video_frame(
                "alice",
                1,
                stream.video_track_id,
                1,
                encode_frame_header(f1),
                Bytes::from_static(b"pfr-1"),
            )
            .await;
        assert_eq!(f1_stats.delivered, 1);
        assert_eq!(f1_stats.dropped, 1);
        assert!(carol_vrx.try_recv().is_err());

        // On GOP 2 (fresh IDR), Carol automatically recovers and receives StartGop again.
        let gop2 = VideoGopHeader { gop_id: 2, ..gop0 };
        let gop2_stats = sfu
            .forward_video_gop_start("alice", 1, gop2, encode_gop_header(gop2))
            .await;
        assert_eq!(gop2_stats.delivered, 2);
        assert!(matches!(
            carol_vrx.try_recv().unwrap(),
            ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 2
        ));

        // Bob received StartGop(1), Frame(0), Frame(1), StartGop(2) without a single drop.
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 1
        ));
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::Frame { gop_id: 1, .. }
        ));
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::Frame { gop_id: 1, .. }
        ));
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 2
        ));

        // Alice disconnects -> stream stops automatically and Bob receives StreamStopped + TrackEnded.
        sfu.leave_voice("alice", 1).await;
        let stop_ev = bob_ev.recv().await.unwrap();
        assert!(matches!(
            stop_ev.event,
            Some(voice_room_event::Event::StreamStoppedTrackId(tid))
                if tid == stream.video_track_id
        ));
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::TrackEnded { track_id } if track_id == stream.video_track_id
        ));
    }

    fn screen_params() -> StartVideoStreamParams {
        StartVideoStreamParams {
            kind: VideoStreamKind::VideoStreamScreen,
            codec: VideoCodec::Av1,
            width: 1920,
            height: 1080,
            fps_num: 60,
            chroma_444: false,
            with_audio: false,
        }
    }

    fn gop_header(track_id: u32, gop_id: u32) -> VideoGopHeader {
        VideoGopHeader {
            codec: VideoCodecId::Av1,
            layer_id: 0,
            flags: VideoGopHeader::FLAG_SCREEN_SHARE,
            track_id,
            gop_id,
            width: 1920,
            height: 1080,
            fps_num: 60,
        }
    }

    async fn forward_frame(sfu: &SfuRegistry, track_id: u32, gop_id: u32) -> ForwardStats {
        let hdr = VideoFrameHeader {
            frame_idx: 0,
            flags: 0,
            pts_us: 0,
            payload_len: 5,
        };
        sfu.forward_video_frame(
            "alice",
            1,
            track_id,
            gop_id,
            encode_frame_header(hdr),
            Bytes::from_static(b"frame"),
        )
        .await
    }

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

    #[tokio::test]
    async fn late_messages_of_an_older_gop_are_not_forwarded() {
        let sfu = SfuRegistry::new();
        let (alice, _alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (bob, _bob_ev, mut bob_vrx) = join_peer("bob", 2);
        sfu.join_voice("lounge", alice).await;
        sfu.join_voice("lounge", bob).await;
        let track = sfu
            .start_video_stream("alice", 1, screen_params())
            .await
            .unwrap()
            .video_track_id;
        sfu.subscribe_video("bob", 2, track, false).await.unwrap();

        // GOP 2 starts before GOP 1, as when GOP 1's header is retransmitted.
        let gop2 = gop_header(track, 2);
        let gop1 = gop_header(track, 1);
        assert_eq!(
            sfu.forward_video_gop_start("alice", 1, gop2, encode_gop_header(gop2))
                .await
                .delivered,
            1
        );
        assert!(
            sfu.forward_video_gop_start("alice", 1, gop1, encode_gop_header(gop1))
                .await
                .rejected
        );
        assert!(
            sfu.forward_video_gop_start("alice", 1, gop2, encode_gop_header(gop2))
                .await
                .rejected,
            "a repeated GOP must not restart the viewer's stream"
        );

        // The tail of GOP 1 is dropped; GOP 2 keeps flowing.
        assert!(forward_frame(&sfu, track, 1).await.rejected);
        assert!(
            sfu.forward_video_gop_end("alice", 1, track, 1)
                .await
                .rejected
        );
        assert_eq!(forward_frame(&sfu, track, 2).await.delivered, 1);
        assert_eq!(
            sfu.forward_video_gop_end("alice", 1, track, 2)
                .await
                .delivered,
            1
        );

        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::StartGop { header, .. } if header.gop_id == 2
        ));
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::Frame { gop_id: 2, .. }
        ));
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::EndGop { gop_id: 2, .. }
        ));
        assert!(bob_vrx.try_recv().is_err());
    }

    #[tokio::test]
    async fn leaving_or_switching_voice_ends_the_viewers_watched_tracks() {
        let sfu = SfuRegistry::new();
        let (alice, _alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (bob, _bob_ev, mut bob_vrx) = join_peer("bob", 2);
        let (carol, _carol_ev, mut carol_vrx) = join_peer("carol", 3);
        sfu.join_voice("lounge", alice).await;
        sfu.join_voice("lounge", bob).await;
        sfu.join_voice("lounge", carol).await;
        let track = sfu
            .start_video_stream("alice", 1, screen_params())
            .await
            .unwrap()
            .video_track_id;
        sfu.subscribe_video("bob", 2, track, false).await.unwrap();
        sfu.subscribe_video("carol", 3, track, false).await.unwrap();

        sfu.leave_voice("bob", 2).await;
        assert!(matches!(
            bob_vrx.try_recv().unwrap(),
            ViewerVideoMessage::TrackEnded { track_id } if track_id == track
        ));

        // Carol switches channel: the egress behind her previous room membership is told to
        // close the track.
        let (carol_elsewhere, _ev, _vrx) = join_peer("carol", 3);
        sfu.join_voice("other", carol_elsewhere).await;
        assert!(matches!(
            carol_vrx.try_recv().unwrap(),
            ViewerVideoMessage::TrackEnded { track_id } if track_id == track
        ));
    }

    #[tokio::test]
    async fn owners_learn_who_watches_their_streams() {
        let sfu = SfuRegistry::new();
        let (alice, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (bob, mut bob_ev, _bob_vrx) = join_peer("bob", 2);
        let (carol, _carol_ev, _carol_vrx) = join_peer("carol", 3);
        for peer in [alice, bob, carol] {
            sfu.join_voice("lounge", peer).await;
        }
        let track = sfu
            .start_video_stream("alice", 1, screen_params())
            .await
            .unwrap()
            .video_track_id;
        sfu.subscribe_video("bob", 2, track, false).await.unwrap();
        // Subscribing again changes nothing worth telling.
        sfu.subscribe_video("bob", 2, track, true).await.unwrap();
        sfu.subscribe_video("carol", 3, track, false).await.unwrap();
        sfu.unsubscribe_video("bob", 2, track).await.unwrap();
        sfu.leave_voice("carol", 3).await;

        let lists = viewer_events(&mut alice_ev, track);
        let expected: [&[&str]; 5] = [&[], &["bob"], &["bob", "carol"], &["carol"], &[]];
        assert_eq!(lists, expected);
        assert!(
            viewer_events(&mut bob_ev, track).is_empty(),
            "only the owner hears who watches"
        );
    }

    #[tokio::test]
    async fn track_ended_waits_for_room_in_a_full_viewer_queue() {
        let sfu = SfuRegistry::new();
        let (alice, _alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (mut bob, _bob_ev, _) = join_peer("bob", 2);
        let (bob_vtx, mut bob_vrx) = mpsc::channel(1);
        bob.video_tx = bob_vtx;
        sfu.join_voice("lounge", alice).await;
        sfu.join_voice("lounge", bob).await;
        let track = sfu
            .start_video_stream("alice", 1, screen_params())
            .await
            .unwrap()
            .video_track_id;
        sfu.subscribe_video("bob", 2, track, false).await.unwrap();

        // StartGop fills Bob's one-slot queue, then the stream stops.
        let gop = gop_header(track, 1);
        sfu.forward_video_gop_start("alice", 1, gop, encode_gop_header(gop))
            .await;
        sfu.stop_video_stream("alice", 1, track).await.unwrap();

        assert!(matches!(
            bob_vrx.recv().await.unwrap(),
            ViewerVideoMessage::StartGop { .. }
        ));
        let ended = tokio::time::timeout(Duration::from_secs(1), bob_vrx.recv())
            .await
            .expect("TrackEnded must arrive once the queue has room")
            .unwrap();
        assert!(matches!(
            ended,
            ViewerVideoMessage::TrackEnded { track_id } if track_id == track
        ));
    }

    #[tokio::test]
    async fn join_and_state_updates_preserve_peer_capabilities() {
        let sfu = SfuRegistry::new();
        let alice_caps = ClientCapabilities {
            supported_video_decoders: vec![
                VideoCodec::Av1 as i32,
                VideoCodec::Hevc as i32,
                VideoCodec::H264 as i32,
            ],
            supported_video_encoders: vec![VideoCodec::Av1 as i32],
            max_audio_bitrate_kbps: 510,
        };
        let bob_caps = ClientCapabilities {
            supported_video_decoders: vec![VideoCodec::H264 as i32],
            supported_video_encoders: vec![VideoCodec::H264 as i32],
            max_audio_bitrate_kbps: 256,
        };

        let (mut alice_peer, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
        alice_peer.capabilities = Some(alice_caps.clone());
        let alice_join = sfu.join_voice("lounge", alice_peer).await;
        assert_eq!(
            alice_join.participants[0].capabilities,
            Some(alice_caps.clone())
        );

        let (mut bob_peer, _bob_ev, _bob_vrx) = join_peer("bob", 2);
        bob_peer.capabilities = Some(bob_caps.clone());
        let bob_join = sfu.join_voice("lounge", bob_peer).await;
        let bob_view_of_alice = bob_join
            .participants
            .iter()
            .find(|p| p.user_id == "alice")
            .unwrap();
        assert_eq!(bob_view_of_alice.capabilities, Some(alice_caps.clone()));

        let joined_ev = alice_ev.recv().await.unwrap();
        match joined_ev.event {
            Some(voice_room_event::Event::Joined(p)) => {
                assert_eq!(p.user_id, "bob");
                assert_eq!(p.capabilities, Some(bob_caps.clone()));
            }
            other => panic!("expected Joined event, got {other:?}"),
        }

        // Mute/deafen updates must preserve advertised capabilities.
        let updated = sfu.set_voice_state("bob", 2, true, false).await.unwrap();
        assert_eq!(updated.capabilities, Some(bob_caps.clone()));
        let state_ev = alice_ev.recv().await.unwrap();
        match state_ev.event {
            Some(voice_room_event::Event::StateUpdated(p)) => {
                assert_eq!(p.user_id, "bob");
                assert!(p.self_muted);
                assert_eq!(p.capabilities, Some(bob_caps.clone()));
            }
            other => panic!("expected StateUpdated event, got {other:?}"),
        }

        let (_rx, snapshot) = sfu.subscribe_voice_channels().await;
        assert_eq!(snapshot.len(), 1);
        assert_eq!(
            snapshot[0]
                .participants
                .iter()
                .find(|p| p.user_id == "bob")
                .unwrap()
                .capabilities,
            Some(bob_caps)
        );
    }

    async fn forward_frame_of(
        sfu: &SfuRegistry,
        track_id: u32,
        gop_id: u32,
        len: usize,
    ) -> ForwardStats {
        let hdr = VideoFrameHeader {
            frame_idx: 0,
            flags: 0,
            pts_us: 0,
            payload_len: len as u32,
        };
        sfu.forward_video_frame(
            "alice",
            1,
            track_id,
            gop_id,
            encode_frame_header(hdr),
            Bytes::from(vec![0u8; len]),
        )
        .await
    }

    async fn start_gop(sfu: &SfuRegistry, track_id: u32, gop_id: u32) -> ForwardStats {
        let gop = gop_header(track_id, gop_id);
        sfu.forward_video_gop_start("alice", 1, gop, encode_gop_header(gop))
            .await
    }

    #[tokio::test]
    async fn video_over_the_egress_limit_skips_gops_while_voice_goes_out() {
        // 8 Mbps: 1 MB per second, and a 1 MB bucket.
        let sfu = SfuRegistry::with_egress_budget(Arc::new(EgressBudget::new(8)));
        let (alice, mut alice_ev, _alice_vrx) = join_peer("alice", 1);
        let (bob, _bob_ev, _bob_vrx) = join_peer("bob", 2);
        let (carol, _carol_ev, _carol_vrx) = join_peer("carol", 3);
        sfu.join_voice("lounge", alice).await;
        let bob_voice = sfu.join_voice("lounge", bob).await.assigned_voice_track_id;
        sfu.join_voice("lounge", carol).await;
        let track = sfu
            .start_video_stream("alice", 1, screen_params())
            .await
            .unwrap()
            .video_track_id;
        sfu.subscribe_video("bob", 2, track, false).await.unwrap();
        sfu.subscribe_video("carol", 3, track, false).await.unwrap();
        // Let the subscriptions' keyframe requests stop holding back the next one.
        tokio::time::sleep(PLI_MIN_INTERVAL + Duration::from_millis(50)).await;
        while alice_ev.try_recv().is_ok() {}

        // A frame larger than the bucket reaches one viewer, who overdraws it; the other
        // skips the rest of the GOP, and so does the first one while the debt lasts.
        assert_eq!(start_gop(&sfu, track, 1).await.delivered, 2);
        let big = forward_frame_of(&sfu, track, 1, 1_200_000).await;
        assert_eq!((big.delivered, big.dropped), (1, 1));
        let next = forward_frame_of(&sfu, track, 1, 1000).await;
        assert_eq!((next.delivered, next.dropped), (0, 2));
        assert!(
            next_non_viewer_event(&mut alice_ev).is_none(),
            "no keyframe request: a keyframe would only cost more"
        );

        // Voice still goes out, deeper into debt.
        let voice = sfu
            .forward_audio_datagram("bob", 2, build_audio_packet(bob_voice, 0, 1, &[0; 100]))
            .await;
        assert_eq!(voice.delivered, 2);

        // Once the 200 kB debt is repaid, both viewers get the next GOP.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(start_gop(&sfu, track, 2).await.delivered, 2);
        assert_eq!(forward_frame_of(&sfu, track, 2, 1000).await.delivered, 2);
    }

    #[tokio::test]
    async fn viewers_are_refused_once_watched_streams_would_exceed_the_egress_limit() {
        // 8 Mbps: 1 MB per second.
        let sfu = SfuRegistry::with_egress_budget(Arc::new(EgressBudget::new(8)));
        let mut receivers = Vec::new();
        for (i, user) in ["alice", "bob", "carol", "dave"].into_iter().enumerate() {
            let (peer, events, video) = join_peer(user, i as u64 + 1);
            sfu.join_voice("lounge", peer).await;
            receivers.push((events, video));
        }
        let track = sfu
            .start_video_stream("alice", 1, screen_params())
            .await
            .unwrap()
            .video_track_id;
        sfu.subscribe_video("bob", 2, track, false).await.unwrap();

        // 800 kB in the meter's first window reads as about 400 kB per second.
        start_gop(&sfu, track, 1).await;
        forward_frame_of(&sfu, track, 1, 800_000).await;

        // Bob's 400 kB/s plus Carol's fits in 1 MB/s; Dave's would not.
        sfu.subscribe_video("carol", 3, track, false).await.unwrap();
        assert_eq!(
            sfu.subscribe_video("dave", 4, track, false).await,
            Err(SfuError::EgressLimitReached)
        );
        // Changing an existing subscription adds no viewer.
        sfu.subscribe_video("bob", 2, track, true).await.unwrap();
        // A viewer leaving makes room.
        sfu.unsubscribe_video("carol", 3, track).await.unwrap();
        sfu.subscribe_video("dave", 4, track, false).await.unwrap();
    }
}
