//! Public SFU error types, transport sinks, track descriptors, and room signaling messages.

use std::sync::Arc;

use bytes::Bytes;
use entmoot_proto::media::VideoGopHeader;
use entmoot_proto::wire::{
    ClientCapabilities, VideoCodec, VideoStreamInfo, VideoStreamKind, VoiceParticipant,
    VoiceRoomEvent,
};
use thiserror::Error;
use tokio::sync::mpsc;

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
