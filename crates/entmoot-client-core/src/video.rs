//! Live screen/game video publishing and opt-in multi-stream viewing engines.
//!
//! Bridges `entmoot-video` (OS screen capture + hardware AV1/HEVC/H.264 encode/decode),
//! `entmoot-audio` (256–320 kbps stereo screen/game audio capture bypassing voice DSP), and
//! `entmoot-client-core`'s MoQ-style QUIC GOP streams and unreliable audio datagrams.

mod config;
mod frame_slot;
mod publish;
mod timing;
mod viewer;

use std::collections::HashMap;

use entmoot_audio::{AudioError, AudioTrackCodecInfo};
use entmoot_proto::media::VideoCodecId;
use entmoot_video::VideoError;
use thiserror::Error;

pub use config::{
    ScreenShareConfig, StreamQuality, WebcamShareConfig, capabilities_to_proto,
    compute_encode_dimensions, negotiate_codec_for_participants, participant_decoder_codecs,
    proto_codec_from_video, video_codec_from_proto,
};
pub use frame_slot::{DecodedVideoFrame, VideoFrameSlot};
pub use publish::{
    AttachedStreamAudio, VideoPublishControl, VideoPublishEngine, VideoPublishStartParams,
};
pub use viewer::VideoViewerManager;

/// Errors returned while starting a [`VideoPublishEngine`].
#[derive(Debug, Error)]
pub enum VideoEngineError {
    /// Video encoder or decoder initialization failed.
    #[error("video codec error: {0}")]
    Video(#[from] VideoError),
    /// Attached stream audio Opus encoder initialization failed.
    #[error("stream audio codec error: {0}")]
    Audio(#[from] AudioError),
    /// Failed to spawn dedicated video or stream-audio worker threads.
    #[error("failed to spawn video worker thread: {0}")]
    ThreadSpawn(#[from] std::io::Error),
}

/// Live telemetry snapshot for an actively published screen/game video stream.
#[derive(Debug, Clone)]
pub struct VideoPublishTelemetry {
    /// SFU-assigned video track ID.
    pub track_id: u32,
    /// Active encoded codec.
    pub codec: VideoCodecId,
    /// Human-readable encoder backend label (e.g. `"av1_vaapi (VA-API)"`).
    pub backend_label: String,
    /// Encoded frame width.
    pub width: u32,
    /// Encoded frame height.
    pub height: u32,
    /// Target framerate.
    pub target_fps: u32,
    /// Active target bitrate in kbps.
    pub bitrate_kbps: u32,
    /// Cumulative encoded video frames transmitted.
    pub frames_sent: u64,
    /// Cumulative IDR keyframes / GOP streams started.
    pub keyframes_sent: u64,
    /// Cumulative encoded bitstream bytes sent over QUIC.
    pub bytes_sent: u64,
    /// Capture frames dropped because a newer frame arrived before encoding finished.
    pub capture_dropped_frames: u64,
    /// Cumulative frames the capture source delivered (encoded, dropped, or skipped to keep to
    /// the target frame rate).
    pub frames_captured: u64,
    /// Average time to convert a frame to the encoder's pixel format on the CPU, in ms.
    pub convert_ms: f32,
    /// Average time to upload a converted frame to the GPU, in ms (zero for CPU encoders).
    pub upload_ms: f32,
    /// Average time the codec took to encode a frame, in ms.
    pub encode_ms: f32,
    /// Cumulative paired screen/game audio Opus datagrams sent.
    pub audio_packets_sent: u64,
    /// Cumulative paired screen/game audio Opus payload bytes sent.
    pub audio_bytes_sent: u64,
    /// Codec settings of the paired screen/game audio encoder, when audio is attached.
    pub audio_codec: Option<AudioTrackCodecInfo>,
}

/// Live telemetry snapshot for a single watched remote video stream.
#[derive(Debug, Clone, Default)]
pub struct VideoViewerTelemetry {
    /// SFU-assigned video track ID.
    pub track_id: u32,
    /// Active decoded codec (once the first GOP header is received).
    pub codec: Option<VideoCodecId>,
    /// Human-readable decoder backend label (e.g. `"av1 (VA-API)"`).
    pub backend_label: String,
    /// Current decoded display width.
    pub width: u32,
    /// Current decoded display height.
    pub height: u32,
    /// Cumulative NV12 frames decoded and published to [`VideoFrameSlot`].
    pub frames_decoded: u64,
    /// Frames discarded due to unsynced mid-GOP arrival, stale GOPs, or decode errors.
    pub frames_dropped: u64,
    /// Cumulative decoded frames the UI drew at least once. The rest were replaced by a newer
    /// frame before the next redraw, so they never reached the screen.
    pub frames_shown: u64,
    /// Cumulative encoded bytes received for the track.
    pub bytes_received: u64,
    /// Cumulative keyframes received (each starts a GOP).
    pub keyframes_received: u64,
    /// Cumulative keyframe requests (PLIs) sent to recover from a lost frame or a decode error.
    pub recovery_requests: u64,
    /// Average time a received frame waited for the decoder, in ms.
    pub queue_ms: f32,
    /// Average time to decode a frame, including copying it out of GPU memory, in ms.
    pub decode_ms: f32,
    /// RFC 3550 interarrival jitter: how far the spacing of frames' arrivals strays from the
    /// spacing of their capture timestamps, in ms.
    pub jitter_ms: f32,
    /// Largest gap between the sender's capture timestamps over the last second of frames, in
    /// ms; `None` until a second has been measured.
    pub sender_worst_gap_ms: Option<f32>,
    /// Largest gap between frames the UI drew over the last second of frames, in ms; `None`
    /// until a second has been measured.
    pub shown_worst_gap_ms: Option<f32>,
    /// Size of the largest frame received over the last 5 to 10 seconds, in bytes; `0` before
    /// the first frame.
    pub largest_frame_bytes: u32,
    /// Whether that largest frame was a keyframe.
    pub largest_frame_keyframe: bool,
    /// Latest received GOP ID (if any).
    pub latest_gop_id: Option<u32>,
}

/// Combined live video telemetry snapshot emitted to the UI while in a voice channel.
#[derive(Debug, Clone, Default)]
pub struct VideoTelemetrySnapshot {
    /// Live stats for the local user's outgoing screen share, if publishing.
    pub publishing: Option<VideoPublishTelemetry>,
    /// Live stats for the local user's outgoing webcam stream, if publishing.
    pub webcam_publishing: Option<VideoPublishTelemetry>,
    /// Live stats for every currently watched remote video stream, keyed by `video_track_id`.
    pub watching: HashMap<u32, VideoViewerTelemetry>,
}
