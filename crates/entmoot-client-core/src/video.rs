//! Live screen/game video publishing and opt-in multi-stream viewing engines.
//!
//! Bridges `entmoot-video` (OS screen capture + hardware AV1/HEVC/H.264 encode/decode),
//! `entmoot-audio` (256–320 kbps stereo screen/game audio capture bypassing voice DSP), and
//! `entmoot-client-core`'s MoQ-style QUIC GOP streams and unreliable audio datagrams.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use entmoot_audio::{
    AudioError, AudioProfile, CaptureStream, FrameDurationMode, MAX_OPUS_PACKET_BYTES,
    OpusVoiceEncoder,
};
use entmoot_proto::media::{VideoCodecId, VideoFrameHeader, VideoGopHeader};
use entmoot_proto::wire::{ClientCapabilities, VideoCodec, VideoStreamKind};
use entmoot_video::{
    CaptureRecv, EncodedVideoPacket, FfmpegVideoDecoder, Nv12Scaler, VideoCapabilities,
    VideoCaptureStream, VideoDecoder, VideoEncoder, VideoError, VideoFrame,
};
use thiserror::Error;
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinHandle as TokioJoinHandle;
use tracing::{debug, info, warn};

use crate::client::{
    VideoGopReceiver, VideoGopSender, VideoStreamTransport, VoiceDatagramTransport,
};

/// Minimum delay between consecutive automatic recovery PLI requests per watched track.
const CLIENT_PLI_MIN_INTERVAL_MS: u64 = 400;

/// Bounding box for local screen-share preview frames (downscaled to fit, keeping the aspect).
const PREVIEW_MAX_WIDTH: u32 = 1280;
/// See [`PREVIEW_MAX_WIDTH`].
const PREVIEW_MAX_HEIGHT: u32 = 720;
/// Minimum spacing between frames handed to the preview worker (caps the preview at ~30 fps).
const PREVIEW_MIN_INTERVAL: Duration = Duration::from_millis(33);

/// Upper bound for reading an incoming GOP stream's header after the stream is accepted.
const GOP_HEADER_TIMEOUT: Duration = Duration::from_secs(2);

/// Sentinel value indicating no GOP has been received yet on a watched track.
const NO_GOP_RECEIVED: u64 = u64::MAX;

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

/// Resolution, framerate, bitrate, and audio settings for publishing a screen/game stream.
#[derive(Debug, Clone)]
pub struct ScreenShareConfig {
    /// Maximum encoded width (`0` = preserve native capture width, rounded to even).
    pub target_width: u32,
    /// Maximum encoded height (`0` = preserve native capture height, rounded to even).
    pub target_height: u32,
    /// Target framerate (`1..=240`, default `60`).
    pub fps_num: u32,
    /// Target video bitrate in kbps (e.g. `12_000` for 1080p60, `22_000` for 1440p60).
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds (default `2`).
    pub gop_secs: u32,
    /// Optional preferred codec (`None` = auto-pick best probed hardware-backed codec).
    pub codec: Option<VideoCodecId>,
    /// Enable 4:4:4 sharp desktop text encoding when supported by the selected encoder.
    pub chroma_444: bool,
    /// Prefer hardware GPU encoding before software fallback.
    pub prefer_hardware: bool,
    /// Optional OS capture source ID (used on Windows WGC; ignored on Linux XDG Portal).
    pub capture_source_id: Option<String>,
    /// Include the OS mouse cursor in captured frames.
    pub include_cursor: bool,
    /// Optional per-app or system audio source ID (`None` = video only, no paired audio track).
    pub audio_source_id: Option<String>,
    /// Stereo Opus bitrate in kbps for attached screen/game audio (default `256`).
    pub audio_bitrate_kbps: u32,
}

impl Default for ScreenShareConfig {
    fn default() -> Self {
        Self::preset_1080p60()
    }
}

impl ScreenShareConfig {
    /// `1080p60 @ 12 Mbps` preset (ideal general-purpose stream quality).
    pub fn preset_1080p60() -> Self {
        Self {
            target_width: 1920,
            target_height: 1080,
            fps_num: 60,
            bitrate_kbps: 12_000,
            gop_secs: 2,
            codec: None,
            chroma_444: false,
            prefer_hardware: true,
            capture_source_id: None,
            include_cursor: true,
            audio_source_id: None,
            audio_bitrate_kbps: 256,
        }
    }

    /// `1440p60 @ 22 Mbps` preset (high-detail gaming & desktop sharing on fiber).
    pub fn preset_1440p60() -> Self {
        Self {
            target_width: 2560,
            target_height: 1440,
            fps_num: 60,
            bitrate_kbps: 22_000,
            ..Self::preset_1080p60()
        }
    }

    /// `4K60 @ 35 Mbps` preset (ultra-sharp 2160p60 sharing on gigabit fiber).
    pub fn preset_4k60() -> Self {
        Self {
            target_width: 3840,
            target_height: 2160,
            fps_num: 60,
            bitrate_kbps: 35_000,
            ..Self::preset_1080p60()
        }
    }

    /// Native capture resolution at 60 fps with caller-chosen bitrate in kbps.
    pub fn preset_native_60fps(bitrate_kbps: u32) -> Self {
        Self {
            target_width: 0,
            target_height: 0,
            fps_num: 60,
            bitrate_kbps,
            ..Self::preset_1080p60()
        }
    }
}

/// Resolution, framerate, bitrate, and device settings for publishing a webcam stream.
#[derive(Debug, Clone)]
pub struct WebcamShareConfig {
    /// Preferred capture and max encoded width in pixels (default `1280`).
    pub target_width: u32,
    /// Preferred capture and max encoded height in pixels (default `720`).
    pub target_height: u32,
    /// Target framerate (`1..=60`, default `30`).
    pub fps_num: u32,
    /// Target video bitrate in kbps (default `2_500` for 720p30).
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds (default `2`).
    pub gop_secs: u32,
    /// Optional preferred codec (`None` = auto-pick best probed hardware-backed codec).
    pub codec: Option<VideoCodecId>,
    /// Prefer hardware GPU encoding before software fallback.
    pub prefer_hardware: bool,
    /// Optional OS webcam device ID (`None` = saved preference or system default camera).
    pub device_id: Option<String>,
}

impl Default for WebcamShareConfig {
    fn default() -> Self {
        Self::preset_720p30()
    }
}

impl WebcamShareConfig {
    /// `720p30 @ 2.5 Mbps` preset (crisp default webcam quality).
    pub fn preset_720p30() -> Self {
        Self {
            target_width: 1280,
            target_height: 720,
            fps_num: 30,
            bitrate_kbps: 2_500,
            gop_secs: 2,
            codec: None,
            prefer_hardware: true,
            device_id: None,
        }
    }

    /// `1080p30 @ 4 Mbps` preset (high-definition webcam quality).
    pub fn preset_1080p30() -> Self {
        Self {
            target_width: 1920,
            target_height: 1080,
            fps_num: 30,
            bitrate_kbps: 4_000,
            ..Self::preset_720p30()
        }
    }
}

/// Computes aspect-preserving, even-aligned encode dimensions fitting within `(max_w, max_h)`
/// without ever upscaling beyond `(src_w, src_h)`.
///
/// Passing `max_w == 0 || max_h == 0` preserves native captured dimensions (rounded to even).
pub fn compute_encode_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let sw = (src_w & !1).max(2);
    let sh = (src_h & !1).max(2);
    if max_w == 0 || max_h == 0 {
        return (sw, sh);
    }
    let mw = (max_w & !1).max(2);
    let mh = (max_h & !1).max(2);
    if sw <= mw && sh <= mh {
        return (sw, sh);
    }

    let scale_w = f64::from(mw) / f64::from(sw);
    let scale_h = f64::from(mh) / f64::from(sh);
    let scale = scale_w.min(scale_h);

    let out_w = (((f64::from(sw) * scale).floor() as u32) & !1).clamp(2, mw);
    let out_h = (((f64::from(sh) * scale).floor() as u32) & !1).clamp(2, mh);
    (out_w, out_h)
}

/// Converts a binary media [`VideoCodecId`] to its Protobuf wire [`VideoCodec`] enum.
pub const fn proto_codec_from_video(codec: VideoCodecId) -> VideoCodec {
    match codec {
        VideoCodecId::Av1 => VideoCodec::Av1,
        VideoCodecId::Hevc => VideoCodec::Hevc,
        VideoCodecId::H264 => VideoCodec::H264,
    }
}

/// Converts a Protobuf wire `VideoCodec` integer into a [`VideoCodecId`].
pub fn video_codec_from_proto(raw: i32) -> Option<VideoCodecId> {
    match VideoCodec::try_from(raw).ok()? {
        VideoCodec::Av1 => Some(VideoCodecId::Av1),
        VideoCodec::Hevc => Some(VideoCodecId::Hevc),
        VideoCodec::H264 => Some(VideoCodecId::H264),
    }
}

/// Builds a [`ClientCapabilities`] advertisement from real probed FFmpeg video capabilities.
pub fn capabilities_to_proto(caps: &VideoCapabilities) -> ClientCapabilities {
    let mut encoders = Vec::new();
    for enc in &caps.encoders {
        let wire = proto_codec_from_video(enc.codec) as i32;
        if !encoders.contains(&wire) {
            encoders.push(wire);
        }
    }
    if encoders.is_empty() {
        encoders.push(VideoCodec::H264 as i32);
    }

    let mut decoders = Vec::new();
    for dec in &caps.decoders {
        let wire = proto_codec_from_video(dec.codec) as i32;
        if !decoders.contains(&wire) {
            decoders.push(wire);
        }
    }
    if decoders.is_empty() {
        decoders.push(VideoCodec::H264 as i32);
    }

    ClientCapabilities {
        supported_video_decoders: decoders,
        supported_video_encoders: encoders,
        max_audio_bitrate_kbps: 510,
    }
}

/// Decoded NV12 video frame snapshot shared between the viewer decode thread and the UI GPU shader.
#[derive(Debug, Clone)]
pub struct DecodedVideoFrame {
    /// Monotonically increasing frame counter so the GPU renderer skips redundant uploads.
    pub generation: u64,
    /// Decoded display width in pixels.
    pub width: u32,
    /// Decoded display height in pixels.
    pub height: u32,
    /// Presentation timestamp in microseconds.
    pub pts_us: u64,
    /// Tightly packed [`entmoot_video::PixelFormat::Nv12`] frame (`planes[0]` = Y, `planes[1]` = UV).
    pub frame: VideoFrame,
}

/// Thread-safe latest-frame slot handed to the UI layer (`entmoot-app`) when watching a stream.
///
/// Decoded NV12 frames are published directly by the viewer decode thread without copying raw
/// pixel planes through Elm message channels; the `wgpu` shader widget polls [`Self::generation`]
/// and reads [`Self::latest`] on redraw.
#[derive(Debug, Clone, Default)]
pub struct VideoFrameSlot {
    inner: Arc<RwLock<Option<Arc<DecodedVideoFrame>>>>,
    generation: Arc<AtomicU64>,
    reads: Arc<AtomicU64>,
}

impl VideoFrameSlot {
    /// Creates an empty [`VideoFrameSlot`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes a newly decoded NV12 frame and returns its new generation number.
    pub fn publish(&self, frame: VideoFrame) -> u64 {
        let next_gen = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        let wrapped = Arc::new(DecodedVideoFrame {
            generation: next_gen,
            width: frame.width,
            height: frame.height,
            pts_us: frame.pts_us,
            frame,
        });
        let displaced = self.inner.write().ok().and_then(|mut g| g.replace(wrapped));
        drop(displaced);
        next_gen
    }

    /// Returns the most recently decoded frame (cheap `Arc::clone`), or `None` before the first IDR.
    pub fn latest(&self) -> Option<Arc<DecodedVideoFrame>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        self.inner.read().ok().and_then(|g| g.clone())
    }

    /// Number of [`Self::latest`] calls so far. A producer can skip work while this stops
    /// changing, because nothing is displaying the slot.
    pub fn read_count(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Lock-free generation counter incremented on every newly decoded frame.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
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
    /// Cumulative paired screen/game audio Opus datagrams sent.
    pub audio_packets_sent: u64,
}

/// Live telemetry snapshot for a single watched remote video stream.
#[derive(Debug, Clone)]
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

/// Attached screen/game audio stream parameters passed to [`VideoPublishEngine::start`].
pub struct AttachedStreamAudio {
    /// Active 48 kHz stereo per-app or system loopback capture stream.
    pub capture: CaptureStream,
    /// SFU-assigned screen audio track ID returned by `StartVideoStreamResponse`.
    pub audio_track_id: u32,
    /// Target stereo Opus bitrate in kbps (`64..=510`, default `256`).
    pub bitrate_kbps: u32,
    /// QUIC datagram transport shared with the voice session.
    pub transport: VoiceDatagramTransport,
}

/// Configuration parameters for starting [`VideoPublishEngine::start`].
pub struct VideoPublishStartParams {
    /// SFU-assigned video track ID returned by `StartVideoStreamResponse`.
    pub video_track_id: u32,
    /// Whether this publisher carries a screen share or a webcam feed.
    pub kind: VideoStreamKind,
    /// Initial encoded frame width.
    pub width: u32,
    /// Initial encoded frame height.
    pub height: u32,
    /// Bounding box the encoded size is fitted into when the capture size changes, with the
    /// aspect ratio kept (`0` × `0` encodes at the capture size).
    pub max_width: u32,
    /// See [`Self::max_width`].
    pub max_height: u32,
    /// Target framerate (`1..=240`).
    pub fps_num: u32,
    /// Initial target bitrate in kbps.
    pub bitrate_kbps: u32,
    /// True if encoding with 4:4:4 sharp desktop text chroma.
    pub chroma_444: bool,
    /// QUIC uni-stream transport for MoQ-style GOP publishing.
    pub video_transport: VideoStreamTransport,
    /// Optional paired screen/game stereo audio publisher.
    pub attached_audio: Option<AttachedStreamAudio>,
}

enum PublishCmd {
    SetBitrateKbps(u32),
}

struct SharedPublishState {
    track_id: u32,
    codec: VideoCodecId,
    backend_label: String,
    /// Current encoded size; changes when the captured window is resized.
    width: AtomicU32,
    height: AtomicU32,
    /// Bounding box for the encoded size (`0` × `0`: the capture size).
    max_width: u32,
    max_height: u32,
    target_fps: u32,
    stop_flag: AtomicBool,
    pli_requested: AtomicBool,
    bitrate_kbps: AtomicU32,
    frames_sent: AtomicU64,
    keyframes_sent: AtomicU64,
    bytes_sent: AtomicU64,
    capture_dropped_frames: AtomicU64,
    audio_packets_sent: AtomicU64,
}

/// Cloneable, thread-safe handle for sending PLI keyframe requests and bitrate changes to an
/// active [`VideoPublishEngine`].
#[derive(Clone)]
pub struct VideoPublishControl {
    shared: Arc<SharedPublishState>,
    cmd_tx: std_mpsc::Sender<PublishCmd>,
}

impl VideoPublishControl {
    /// Requests an immediate IDR keyframe (called when the SFU delivers a viewer PLI event).
    pub fn request_keyframe(&self) {
        self.shared.pli_requested.store(true, Ordering::Release);
    }

    /// Updates the live video encoder bitrate in kbps.
    pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) {
        let clamped = bitrate_kbps.clamp(200, 150_000);
        self.shared.bitrate_kbps.store(clamped, Ordering::Relaxed);
        let _ = self.cmd_tx.send(PublishCmd::SetBitrateKbps(clamped));
    }

    /// Returns a point-in-time telemetry snapshot for the active outgoing stream.
    pub fn telemetry_snapshot(&self) -> VideoPublishTelemetry {
        VideoPublishTelemetry {
            track_id: self.shared.track_id,
            codec: self.shared.codec,
            backend_label: self.shared.backend_label.clone(),
            width: self.shared.width.load(Ordering::Relaxed),
            height: self.shared.height.load(Ordering::Relaxed),
            target_fps: self.shared.target_fps,
            bitrate_kbps: self.shared.bitrate_kbps.load(Ordering::Relaxed),
            frames_sent: self.shared.frames_sent.load(Ordering::Relaxed),
            keyframes_sent: self.shared.keyframes_sent.load(Ordering::Relaxed),
            bytes_sent: self.shared.bytes_sent.load(Ordering::Relaxed),
            capture_dropped_frames: self.shared.capture_dropped_frames.load(Ordering::Relaxed),
            audio_packets_sent: self.shared.audio_packets_sent.load(Ordering::Relaxed),
        }
    }
}

/// Active screen/game video publisher owning capture → encode, QUIC GOP TX, and optional stereo
/// screen-audio TX workers.
///
/// Dropping [`VideoPublishEngine`] stops all workers and closes the OS capture & portal sessions.
pub struct VideoPublishEngine {
    control: VideoPublishControl,
    preview_slot: VideoFrameSlot,
    net_task: TokioJoinHandle<()>,
    video_thread: Option<JoinHandle<()>>,
    preview_thread: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
}

impl VideoPublishEngine {
    /// Launches the live video publisher pipeline and optional paired screen-audio encoder.
    pub fn start(
        capture: VideoCaptureStream,
        encoder: Box<dyn VideoEncoder>,
        params: VideoPublishStartParams,
    ) -> Result<Self, VideoEngineError> {
        let codec = encoder.codec();
        let backend_label = encoder.backend_label();
        let fps_num = params.fps_num.clamp(1, 240);

        let shared = Arc::new(SharedPublishState {
            track_id: params.video_track_id,
            codec,
            backend_label: backend_label.clone(),
            width: AtomicU32::new(params.width),
            height: AtomicU32::new(params.height),
            max_width: params.max_width,
            max_height: params.max_height,
            target_fps: fps_num,
            stop_flag: AtomicBool::new(false),
            pli_requested: AtomicBool::new(true),
            bitrate_kbps: AtomicU32::new(params.bitrate_kbps),
            frames_sent: AtomicU64::new(0),
            keyframes_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            capture_dropped_frames: AtomicU64::new(0),
            audio_packets_sent: AtomicU64::new(0),
        });

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<PublishCmd>();
        let (pkt_tx, pkt_rx) = tokio_mpsc::channel::<PublishedPacket>(64);

        // 1. Optional paired 48 kHz stereo Opus screen/game audio thread (bypasses voice DSP).
        let audio_thread = if let Some(attached) = params.attached_audio {
            let audio_enc = OpusVoiceEncoder::new(
                attached.audio_track_id,
                AudioProfile::ScreenAudio {
                    bitrate_kbps: attached.bitrate_kbps,
                },
                FrameDurationMode::Ms20,
            )?;
            let audio_shared = Arc::clone(&shared);
            let handle = thread::Builder::new()
                .name("entmoot-stream-audio-tx".to_string())
                .spawn(move || {
                    run_screen_audio_tx_loop(
                        attached.capture,
                        audio_enc,
                        attached.transport,
                        audio_shared,
                    );
                })?;
            Some(handle)
        } else {
            None
        };

        // 2. Async QUIC GOP-per-uni-stream sender task.
        let net_shared = Arc::clone(&shared);
        let net_task = tokio::spawn(run_video_publish_net(
            params.video_transport,
            pkt_rx,
            params.kind,
            params.chroma_444,
            net_shared,
        ));

        // 3. Local preview worker: downscales captured frames to NV12 off the encode thread.
        let preview_slot = VideoFrameSlot::new();
        let (preview_tx, preview_rx) = std_mpsc::sync_channel::<Arc<VideoFrame>>(1);
        let worker_slot = preview_slot.clone();
        let track_id = params.video_track_id;
        let preview_thread = thread::Builder::new()
            .name("entmoot-video-preview".to_string())
            .spawn(move || run_preview_loop(preview_rx, worker_slot, track_id))?;

        // 4. Dedicated capture + video encode thread.
        let enc_shared = Arc::clone(&shared);
        let preview = PreviewFeed::new(preview_tx);
        let video_thread = thread::Builder::new()
            .name("entmoot-video-pub".to_string())
            .spawn(move || {
                run_video_encode_loop(
                    capture,
                    encoder,
                    fps_num,
                    cmd_rx,
                    pkt_tx,
                    enc_shared,
                    Some(preview),
                );
            })?;

        info!(
            track_id = params.video_track_id,
            kind = ?params.kind,
            ?codec,
            backend = %backend_label,
            width = params.width,
            height = params.height,
            fps = fps_num,
            bitrate_kbps = params.bitrate_kbps,
            has_audio = audio_thread.is_some(),
            "started VideoPublishEngine"
        );

        Ok(Self {
            control: VideoPublishControl { shared, cmd_tx },
            preview_slot,
            net_task,
            video_thread: Some(video_thread),
            preview_thread: Some(preview_thread),
            audio_thread,
        })
    }

    /// Returns a cloneable control handle for PLI keyframe triggers, bitrate updates, and stats.
    pub fn control(&self) -> VideoPublishControl {
        self.control.clone()
    }

    /// Returns the slot holding downscaled NV12 frames of the local capture, for a self-preview.
    ///
    /// Frames are produced only while something keeps calling [`VideoFrameSlot::latest`].
    pub fn preview_slot(&self) -> VideoFrameSlot {
        self.preview_slot.clone()
    }

    /// Stops all capture, encode, and transmit tasks cleanly.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.control.shared.stop_flag.store(true, Ordering::Release);
        self.net_task.abort();
        if let Some(handle) = self.video_thread.take() {
            let _ = handle.join();
        }
        // Ends once the encode thread has dropped its sender.
        if let Some(handle) = self.preview_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.audio_thread.take() {
            let _ = handle.join();
        }
        info!(
            track_id = self.control.shared.track_id,
            "stopped VideoPublishEngine"
        );
    }
}

impl Drop for VideoPublishEngine {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// An encoded packet on its way to the network task, with the frame size it was encoded at (for
/// the header of the GOP it starts).
struct PublishedPacket {
    packet: EncodedVideoPacket,
    width: u32,
    height: u32,
}

/// How long a new capture size must hold before the encoder switches to it.
const RESIZE_SETTLE: Duration = Duration::from_millis(250);

/// Decides when the encoder should switch to a new frame size. It waits until the wanted size
/// has held for [`RESIZE_SETTLE`], so dragging a window edge doesn't reopen the encoder (and
/// send a keyframe) on every frame; until then frames are scaled to the current size.
struct ResizeDebouncer {
    current: (u32, u32),
    /// Wanted size that differs from `current`, and when it was first seen.
    candidate: Option<((u32, u32), Instant)>,
    /// Size the encoder refused, not retried until a different size is wanted.
    rejected: Option<(u32, u32)>,
}

impl ResizeDebouncer {
    fn new(current: (u32, u32)) -> Self {
        Self {
            current,
            candidate: None,
            rejected: None,
        }
    }

    /// Records the encoded size the newest captured frame calls for.
    fn observe(&mut self, wanted: (u32, u32), now: Instant) {
        if wanted == self.current || Some(wanted) == self.rejected {
            self.candidate = None;
        } else if self.candidate.is_none_or(|(size, _)| size != wanted) {
            self.candidate = Some((wanted, now));
        }
    }

    /// The size to switch to, once it has held for [`RESIZE_SETTLE`].
    fn due(&self, now: Instant) -> Option<(u32, u32)> {
        self.candidate
            .filter(|(_, since)| now.duration_since(*since) >= RESIZE_SETTLE)
            .map(|(size, _)| size)
    }

    fn applied(&mut self, size: (u32, u32)) {
        self.current = size;
        self.candidate = None;
        self.rejected = None;
    }

    fn rejected(&mut self, size: (u32, u32)) {
        self.rejected = Some(size);
        self.candidate = None;
    }
}

/// Hands captured frames to the preview worker, at most once per [`PREVIEW_MIN_INTERVAL`] and
/// never blocking: a frame is skipped while the worker is still busy with the previous one.
struct PreviewFeed {
    tx: std_mpsc::SyncSender<Arc<VideoFrame>>,
    last_sent: Option<Instant>,
}

impl PreviewFeed {
    fn new(tx: std_mpsc::SyncSender<Arc<VideoFrame>>) -> Self {
        Self {
            tx,
            last_sent: None,
        }
    }

    /// Returns whether `frame` was handed over.
    fn offer(&mut self, frame: &Arc<VideoFrame>) -> bool {
        if self
            .last_sent
            .is_some_and(|at| at.elapsed() < PREVIEW_MIN_INTERVAL)
        {
            return false;
        }
        // `Full` means the worker is busy; `Disconnected` means it gave up. Skip either way.
        let sent = self.tx.try_send(Arc::clone(frame)).is_ok();
        if sent {
            self.last_sent = Some(Instant::now());
        }
        sent
    }
}

/// Downscales captured frames to NV12 and publishes them into `slot` for the self-preview.
///
/// Conversion is skipped while nothing reads `slot` (e.g. the voice stage isn't shown), and the
/// worker stops for good on the first conversion error. It exits when the encode thread ends.
fn run_preview_loop(rx: std_mpsc::Receiver<Arc<VideoFrame>>, slot: VideoFrameSlot, track_id: u32) {
    let mut scaler = Nv12Scaler::new();
    let mut seen_reads = None;
    while let Ok(frame) = rx.recv() {
        let reads = slot.read_count();
        if seen_reads == Some(reads) {
            continue;
        }
        seen_reads = Some(reads);

        let (width, height) = compute_encode_dimensions(
            frame.width,
            frame.height,
            PREVIEW_MAX_WIDTH,
            PREVIEW_MAX_HEIGHT,
        );
        match scaler.to_nv12(&frame, width, height) {
            Ok(nv12) => {
                slot.publish(nv12);
            }
            Err(e) => {
                warn!(track_id, error = %e, "screen share preview conversion failed; preview stopped");
                return;
            }
        }
    }
}

fn run_video_encode_loop(
    capture: VideoCaptureStream,
    mut encoder: Box<dyn VideoEncoder>,
    fps_num: u32,
    cmd_rx: std_mpsc::Receiver<PublishCmd>,
    pkt_tx: tokio_mpsc::Sender<PublishedPacket>,
    shared: Arc<SharedPublishState>,
    mut preview: Option<PreviewFeed>,
) {
    let frame_interval = Duration::from_secs_f64(1.0 / f64::from(fps_num.max(1)));
    // Allow minor compositor vsync jitter (75% of interval) without falsely dropping 60 Hz frames,
    // while decimating higher refresh-rate monitors (e.g. 240 Hz -> 60 fps).
    let min_encode_spacing = frame_interval.mul_f64(0.75);
    let idle_wait = frame_interval.min(Duration::from_millis(20));
    let mut last_encode_at: Option<Instant> = None;
    // Newest captured frame not encoded yet (held back by `min_encode_spacing`), with the instant
    // it arrived. A newer capture replaces it.
    let mut pending: Option<(VideoFrame, Instant)> = None;
    // Last encoded frame, kept (not cloned) so a static screen can be re-encoded as an IDR.
    // Shared with the preview worker, which may still hold it briefly.
    let mut last_encoded: Option<(Arc<VideoFrame>, Instant)> = None;
    let mut encoded_out: Vec<EncodedVideoPacket> = Vec::with_capacity(4);
    let mut resize = ResizeDebouncer::new((
        shared.width.load(Ordering::Relaxed),
        shared.height.load(Ordering::Relaxed),
    ));

    while !shared.stop_flag.load(Ordering::Acquire) {
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PublishCmd::SetBitrateKbps(kbps) => {
                    if let Err(e) = encoder.set_bitrate_kbps(kbps) {
                        warn!(kbps, error = %e, "failed to update live video encoder bitrate");
                    }
                }
            }
        }

        // While a frame is held back, wake when it becomes due so the last frame of a burst
        // (e.g. the final keystroke before the screen goes static) is still encoded.
        let wait = match (&pending, last_encode_at) {
            (Some(_), Some(at)) => min_encode_spacing
                .saturating_sub(at.elapsed())
                .min(idle_wait),
            (Some(_), None) => Duration::ZERO,
            (None, _) => idle_wait,
        };
        match capture.recv_frame_timeout(wait) {
            CaptureRecv::Frame(frame) => {
                shared
                    .capture_dropped_frames
                    .store(capture.dropped_frames(), Ordering::Relaxed);
                resize.observe(
                    compute_encode_dimensions(
                        frame.width,
                        frame.height,
                        shared.max_width,
                        shared.max_height,
                    ),
                    Instant::now(),
                );
                pending = Some((frame, Instant::now()));
            }
            CaptureRecv::Timeout => {}
            CaptureRecv::Closed => {
                info!(
                    track_id = shared.track_id,
                    "screen capture source closed; stopping video encode loop"
                );
                break;
            }
        }

        if let Some((width, height)) = resize.due(Instant::now()) {
            match encoder.set_dimensions(width, height) {
                Ok(()) => {
                    // Stored before the first frame at the new size is encoded, so its GOP
                    // header carries the new size.
                    shared.width.store(width, Ordering::Release);
                    shared.height.store(height, Ordering::Release);
                    resize.applied((width, height));
                    // Re-encodes the last frame at the new size even if the screen is static.
                    shared.pli_requested.store(true, Ordering::Release);
                    info!(
                        track_id = shared.track_id,
                        width, height, "screen share source resized; encoding at new size"
                    );
                }
                Err(e) => {
                    resize.rejected((width, height));
                    warn!(
                        track_id = shared.track_id,
                        width,
                        height,
                        error = %e,
                        "video encoder can't switch to the resized capture size; scaling frames"
                    );
                }
            }
        }

        let pli = shared.pli_requested.load(Ordering::Acquire);
        let spacing_ok = last_encode_at.is_none_or(|at| at.elapsed() >= min_encode_spacing);
        let next = if pending.is_some() && (spacing_ok || pli) {
            pending.take()
        } else if pending.is_none() && pli {
            // Damage-driven compositors (Wayland, WGC) send nothing while the screen is static:
            // re-encode the last frame so a newly joined viewer gets an IDR. Its timestamp
            // advances from the capture clock by the time since that frame arrived.
            last_encoded.take().map(|(frame, arrived_at)| {
                // Copies the frame only if the preview worker still holds it.
                let mut frame = Arc::unwrap_or_clone(frame);
                let elapsed_us = u64::try_from(arrived_at.elapsed().as_micros()).unwrap_or(0);
                frame.pts_us = frame.pts_us.saturating_add(elapsed_us);
                (frame, Instant::now())
            })
        } else {
            None
        };
        let Some((frame, arrived_at)) = next else {
            continue;
        };

        if shared.pli_requested.swap(false, Ordering::AcqRel) {
            encoder.request_keyframe();
        }

        encoded_out.clear();
        let encode_result = encoder.encode(&frame, &mut encoded_out);
        let frame = Arc::new(frame);
        if let Some(feed) = preview.as_mut() {
            let _ = feed.offer(&frame);
        }
        last_encoded = Some((frame, arrived_at));
        match encode_result {
            Ok(()) => {
                last_encode_at = Some(Instant::now());
                let (width, height) = resize.current;
                for packet in encoded_out.drain(..) {
                    match pkt_tx.try_send(PublishedPacket {
                        packet,
                        width,
                        height,
                    }) {
                        Ok(()) => {}
                        Err(tokio_mpsc::error::TrySendError::Full(_)) => {
                            // Uplink queue backed up: drop delta and ask for a fresh IDR once
                            // space opens so latency never builds up.
                            shared.pli_requested.store(true, Ordering::Release);
                            debug!(
                                track_id = shared.track_id,
                                "video publish queue full; dropped encoded packet and queued IDR"
                            );
                        }
                        Err(tokio_mpsc::error::TrySendError::Closed(_)) => {
                            return;
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    track_id = shared.track_id,
                    error = %e,
                    "video encoder failed on captured frame"
                );
            }
        }
    }
}

async fn run_video_publish_net(
    transport: VideoStreamTransport,
    mut pkt_rx: tokio_mpsc::Receiver<PublishedPacket>,
    kind: VideoStreamKind,
    chroma_444: bool,
    shared: Arc<SharedPublishState>,
) {
    let mut active_gop: Option<VideoGopSender> = None;
    let mut next_gop_id: u32 = 1;
    let mut frame_idx: u16 = 0;
    let kind_flag = match kind {
        VideoStreamKind::VideoStreamWebcam => VideoGopHeader::FLAG_WEBCAM,
        VideoStreamKind::VideoStreamScreen => VideoGopHeader::FLAG_SCREEN_SHARE,
    };
    let gop_flags = kind_flag
        | if chroma_444 {
            VideoGopHeader::FLAG_CHROMA_444
        } else {
            0
        };

    while let Some(PublishedPacket {
        packet: pkt,
        width,
        height,
    }) = pkt_rx.recv().await
    {
        if shared.stop_flag.load(Ordering::Acquire) {
            break;
        }
        let Ok(payload_len) = u32::try_from(pkt.data.len()) else {
            continue;
        };

        if pkt.is_keyframe || active_gop.is_none() {
            if let Some(prev) = active_gop.take() {
                prev.finish();
            }
            let gop_id = next_gop_id;
            next_gop_id = next_gop_id.wrapping_add(1).max(1);
            frame_idx = 0;

            let gop_header = VideoGopHeader {
                codec: shared.codec,
                layer_id: 0,
                flags: gop_flags,
                track_id: shared.track_id,
                gop_id,
                width: width.min(u32::from(u16::MAX)) as u16,
                height: height.min(u32::from(u16::MAX)) as u16,
                fps_num: shared.target_fps.min(u32::from(u16::MAX)) as u16,
            };

            match transport.open_gop_stream(gop_header).await {
                Ok(sender) => {
                    active_gop = Some(sender);
                    shared.keyframes_sent.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    debug!(
                        track_id = shared.track_id,
                        gop_id,
                        error = %e,
                        "failed to open outgoing video GOP stream"
                    );
                    shared.pli_requested.store(true, Ordering::Release);
                    continue;
                }
            }
        }

        let Some(sender) = active_gop.as_mut() else {
            continue;
        };
        let frame_hdr = VideoFrameHeader {
            frame_idx,
            flags: if pkt.is_keyframe {
                VideoFrameHeader::FLAG_KEYFRAME
            } else {
                0
            },
            pts_us: pkt.pts_us,
            payload_len,
        };

        match sender.send_frame(frame_hdr, &pkt.data).await {
            Ok(()) => {
                frame_idx = frame_idx.saturating_add(1);
                shared.frames_sent.fetch_add(1, Ordering::Relaxed);
                shared
                    .bytes_sent
                    .fetch_add(u64::from(payload_len), Ordering::Relaxed);
            }
            Err(e) => {
                debug!(
                    track_id = shared.track_id,
                    error = %e,
                    "outgoing video GOP frame send failed; resetting GOP and requesting IDR"
                );
                if let Some(broken) = active_gop.take() {
                    broken.reset();
                }
                shared.pli_requested.store(true, Ordering::Release);
            }
        }
    }

    if let Some(prev) = active_gop.take() {
        prev.finish();
    }
}

fn run_screen_audio_tx_loop(
    mut capture: CaptureStream,
    mut encoder: OpusVoiceEncoder,
    transport: VoiceDatagramTransport,
    shared: Arc<SharedPublishState>,
) {
    let mut pcm = vec![0.0f32; encoder.expected_pcm_len()];
    let mut opus_buf = [0u8; MAX_OPUS_PACKET_BYTES];

    while !shared.stop_flag.load(Ordering::Acquire) {
        if !capture.try_read_frame(&mut pcm) {
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        let max_payload = transport
            .max_audio_payload_bytes()
            .unwrap_or(MAX_OPUS_PACKET_BYTES)
            .min(MAX_OPUS_PACKET_BYTES);
        if max_payload == 0 {
            encoder.advance_silence_timestamp();
            continue;
        }

        match encoder.encode_frame(&pcm, &mut opus_buf[..max_payload]) {
            Ok(info) => {
                if transport
                    .send_audio_datagram(info.header, &opus_buf[..info.payload_len])
                    .is_ok()
                {
                    shared.audio_packets_sent.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(e) => {
                warn!(
                    track_id = shared.track_id,
                    error = %e,
                    "screen audio Opus frame encode failed"
                );
            }
        }
    }
}

struct IncomingVideoUnit {
    gop_header: VideoGopHeader,
    frame_header: VideoFrameHeader,
    payload: Bytes,
}

struct WatchedTrackShared {
    track_id: u32,
    frame_slot: VideoFrameSlot,
    pkt_tx: std_mpsc::SyncSender<IncomingVideoUnit>,
    latest_gop_id: AtomicU64,
    stop_flag: AtomicBool,
    frames_decoded: AtomicU64,
    frames_dropped: AtomicU64,
    last_pli_ms: AtomicU64,
    started_at: Instant,
    pli_tx: tokio_mpsc::UnboundedSender<u32>,
    meta: RwLock<(Option<VideoCodecId>, String, u32, u32)>,
}

impl WatchedTrackShared {
    fn request_recovery_pli(&self) {
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        loop {
            let prev = self.last_pli_ms.load(Ordering::Relaxed);
            if prev != 0 && now_ms.saturating_sub(prev) < CLIENT_PLI_MIN_INTERVAL_MS {
                return;
            }
            let target = now_ms.max(1);
            if self
                .last_pli_ms
                .compare_exchange(prev, target, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                let _ = self.pli_tx.send(self.track_id);
                return;
            }
        }
    }

    fn try_advance_gop(&self, gop_id: u32) -> bool {
        let gop_u64 = u64::from(gop_id);
        loop {
            let current = self.latest_gop_id.load(Ordering::Acquire);
            if current != NO_GOP_RECEIVED {
                let prev = current as u32;
                let diff = gop_id.wrapping_sub(prev);
                if diff == 0 || diff >= 0x8000_0000 {
                    return false;
                }
            }
            if self
                .latest_gop_id
                .compare_exchange(current, gop_u64, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return true;
            }
        }
    }

    fn is_current_gop(&self, gop_id: u32) -> bool {
        self.latest_gop_id.load(Ordering::Acquire) == u64::from(gop_id)
    }

    fn telemetry(&self) -> VideoViewerTelemetry {
        let (codec, backend_label, width, height) = self
            .meta
            .read()
            .map(|g| g.clone())
            .unwrap_or((None, String::new(), 0, 0));
        let raw_gop = self.latest_gop_id.load(Ordering::Acquire);
        VideoViewerTelemetry {
            track_id: self.track_id,
            codec,
            backend_label,
            width,
            height,
            frames_decoded: self.frames_decoded.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            latest_gop_id: (raw_gop != NO_GOP_RECEIVED).then_some(raw_gop as u32),
        }
    }
}

struct WatchedTrackHandle {
    shared: Arc<WatchedTrackShared>,
    decode_thread: Option<JoinHandle<()>>,
}

impl WatchedTrackHandle {
    fn stop(mut self) {
        self.shared.stop_flag.store(true, Ordering::Release);
        if let Some(handle) = self.decode_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Manages incoming QUIC GOP streams and per-track hardware/software decoders for all watched
/// remote video streams in an active voice channel.
pub struct VideoViewerManager {
    watched_map: Arc<RwLock<HashMap<u32, Arc<WatchedTrackShared>>>>,
    handles: HashMap<u32, WatchedTrackHandle>,
    accept_task: TokioJoinHandle<()>,
    pli_tx: tokio_mpsc::UnboundedSender<u32>,
    prefer_hardware: bool,
}

impl VideoViewerManager {
    /// Starts the background QUIC GOP accept loop for an active voice channel.
    pub fn new(
        video_transport: VideoStreamTransport,
        pli_tx: tokio_mpsc::UnboundedSender<u32>,
        prefer_hardware: bool,
    ) -> Self {
        let watched_map: Arc<RwLock<HashMap<u32, Arc<WatchedTrackShared>>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let accept_map = Arc::clone(&watched_map);
        let accept_task = tokio::spawn(run_video_accept_loop(video_transport, accept_map));

        Self {
            watched_map,
            handles: HashMap::new(),
            accept_task,
            pli_tx,
            prefer_hardware,
        }
    }

    /// Registers a decoder worker for `track_id` and returns its [`VideoFrameSlot`] for rendering.
    ///
    /// Idempotent: calling again for an already-watched track returns its existing slot.
    pub fn watch_track(&mut self, track_id: u32) -> Result<VideoFrameSlot, VideoEngineError> {
        if let Some(existing) = self.handles.get(&track_id) {
            return Ok(existing.shared.frame_slot.clone());
        }

        let frame_slot = VideoFrameSlot::new();
        let (pkt_tx, pkt_rx) = std_mpsc::sync_channel::<IncomingVideoUnit>(64);
        let shared = Arc::new(WatchedTrackShared {
            track_id,
            frame_slot: frame_slot.clone(),
            pkt_tx,
            latest_gop_id: AtomicU64::new(NO_GOP_RECEIVED),
            stop_flag: AtomicBool::new(false),
            frames_decoded: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            last_pli_ms: AtomicU64::new(0),
            started_at: Instant::now(),
            pli_tx: self.pli_tx.clone(),
            meta: RwLock::new((None, String::new(), 0, 0)),
        });

        let dec_shared = Arc::clone(&shared);
        let prefer_hardware = self.prefer_hardware;
        let decode_thread = thread::Builder::new()
            .name(format!("entmoot-video-dec-{track_id}"))
            .spawn(move || {
                run_video_decode_loop(pkt_rx, dec_shared, prefer_hardware);
            })?;

        if let Ok(mut guard) = self.watched_map.write() {
            guard.insert(track_id, Arc::clone(&shared));
        }
        self.handles.insert(
            track_id,
            WatchedTrackHandle {
                shared,
                decode_thread: Some(decode_thread),
            },
        );
        info!(track_id, "started video stream viewer decoder");
        Ok(frame_slot)
    }

    /// Stops decoding `track_id` and frees its decoder worker thread.
    pub fn unwatch_track(&mut self, track_id: u32) {
        if let Ok(mut guard) = self.watched_map.write() {
            guard.remove(&track_id);
        }
        if let Some(handle) = self.handles.remove(&track_id) {
            handle.stop();
            info!(track_id, "stopped video stream viewer decoder");
        }
    }

    /// Returns true if `track_id` is currently being watched and decoded.
    pub fn is_watching(&self, track_id: u32) -> bool {
        self.handles.contains_key(&track_id)
    }

    /// Collects live telemetry snapshots for every watched video track.
    pub fn telemetry_snapshot(&self) -> HashMap<u32, VideoViewerTelemetry> {
        self.handles
            .iter()
            .map(|(&track_id, handle)| (track_id, handle.shared.telemetry()))
            .collect()
    }

    /// Stops the accept loop and all active viewer decoder threads.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.accept_task.abort();
        if let Ok(mut guard) = self.watched_map.write() {
            guard.clear();
        }
        for (_, handle) in self.handles.drain() {
            handle.stop();
        }
    }
}

impl Drop for VideoViewerManager {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Accepts incoming GOP uni-streams until the connection closes.
///
/// Each stream's header is read in its own task, so a stream the SFU resets (or a malformed
/// header) is skipped without ending the loop for the rest of the voice session.
async fn run_video_accept_loop(
    transport: VideoStreamTransport,
    watched_map: Arc<RwLock<HashMap<u32, Arc<WatchedTrackShared>>>>,
) {
    loop {
        let pending = match transport.accept_pending_gop_stream().await {
            Ok(pending) => pending,
            Err(e) => {
                debug!(error = %e, "video GOP accept loop ended");
                return;
            }
        };
        let watched_map = Arc::clone(&watched_map);
        tokio::spawn(async move {
            let gop_rx = match tokio::time::timeout(GOP_HEADER_TIMEOUT, pending.read_header()).await
            {
                Ok(Ok(gop_rx)) => gop_rx,
                Ok(Err(e)) => {
                    debug!(error = %e, "skipped incoming video GOP stream with unreadable header");
                    return;
                }
                Err(_) => {
                    debug!("skipped incoming video GOP stream whose header timed out");
                    return;
                }
            };
            receive_gop_stream(gop_rx, &watched_map).await;
        });
    }
}

/// Forwards one GOP stream's frames to its watched track's decode thread.
async fn receive_gop_stream(
    mut gop_rx: VideoGopReceiver,
    watched_map: &RwLock<HashMap<u32, Arc<WatchedTrackShared>>>,
) {
    let header = gop_rx.header();
    let target = watched_map
        .read()
        .ok()
        .and_then(|map| map.get(&header.track_id).cloned());
    let Some(track) = target else {
        debug!(
            track_id = header.track_id,
            gop_id = header.gop_id,
            "ignored incoming GOP for unwatched track"
        );
        return;
    };

    if !track.try_advance_gop(header.gop_id) {
        debug!(
            track_id = header.track_id,
            gop_id = header.gop_id,
            "dropped stale incoming GOP stream"
        );
        return;
    }

    loop {
        if track.stop_flag.load(Ordering::Acquire) || !track.is_current_gop(header.gop_id) {
            break;
        }
        match gop_rx.recv_frame().await {
            Ok(Some((frame_header, payload))) => {
                if track.stop_flag.load(Ordering::Acquire) || !track.is_current_gop(header.gop_id) {
                    break;
                }
                let unit = IncomingVideoUnit {
                    gop_header: header,
                    frame_header,
                    payload,
                };
                match track.pkt_tx.try_send(unit) {
                    Ok(()) => {}
                    Err(std_mpsc::TrySendError::Full(_)) => {
                        track.frames_dropped.fetch_add(1, Ordering::Relaxed);
                        track.request_recovery_pli();
                        break;
                    }
                    Err(std_mpsc::TrySendError::Disconnected(_)) => break,
                }
            }
            Ok(None) => break,
            Err(e) => {
                if !track.stop_flag.load(Ordering::Acquire) && track.is_current_gop(header.gop_id) {
                    debug!(
                        track_id = header.track_id,
                        gop_id = header.gop_id,
                        error = %e,
                        "incoming video GOP stream interrupted; requesting recovery PLI"
                    );
                    track.request_recovery_pli();
                }
                break;
            }
        }
    }
}

fn run_video_decode_loop(
    pkt_rx: std_mpsc::Receiver<IncomingVideoUnit>,
    shared: Arc<WatchedTrackShared>,
    prefer_hardware: bool,
) {
    let mut decoder: Option<FfmpegVideoDecoder> = None;
    let mut synced_gop_id: Option<u32> = None;
    let mut decoded_out: Vec<VideoFrame> = Vec::with_capacity(2);

    while !shared.stop_flag.load(Ordering::Acquire) {
        let unit = match pkt_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(u) => u,
            Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        };

        let gop_hdr = unit.gop_header;
        let frame_hdr = unit.frame_header;

        if !shared.is_current_gop(gop_hdr.gop_id) {
            shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let is_keyframe = (frame_hdr.flags & VideoFrameHeader::FLAG_KEYFRAME) != 0;
        let gop_w = u32::from(gop_hdr.width);
        let gop_h = u32::from(gop_hdr.height);

        if is_keyframe {
            let needs_open = decoder
                .as_ref()
                .is_none_or(|dec| dec.codec() != gop_hdr.codec);
            if needs_open {
                match FfmpegVideoDecoder::open(gop_hdr.codec, prefer_hardware) {
                    Ok(dec) => {
                        let label = dec.backend_label();
                        info!(
                            track_id = shared.track_id,
                            codec = ?gop_hdr.codec,
                            backend = %label,
                            width = gop_w,
                            height = gop_h,
                            "opened video decoder for watched stream"
                        );
                        if let Ok(mut meta) = shared.meta.write() {
                            *meta = (Some(gop_hdr.codec), label, gop_w, gop_h);
                        }
                        decoder = Some(dec);
                    }
                    Err(e) => {
                        warn!(
                            track_id = shared.track_id,
                            codec = ?gop_hdr.codec,
                            error = %e,
                            "failed to open video decoder for watched stream"
                        );
                        shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                }
            }
            if let Some(dec) = decoder.as_mut() {
                dec.set_display_dimensions(gop_w, gop_h);
            }
            if let Ok(mut meta) = shared.meta.write() {
                meta.2 = gop_w;
                meta.3 = gop_h;
            }
            synced_gop_id = Some(gop_hdr.gop_id);
        } else if synced_gop_id != Some(gop_hdr.gop_id) {
            shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let Some(dec) = decoder.as_mut() else {
            shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        };

        decoded_out.clear();
        match dec.decode(&unit.payload, frame_hdr.pts_us, &mut decoded_out) {
            Ok(()) => {
                for frame in decoded_out.drain(..) {
                    shared.frame_slot.publish(frame);
                    shared.frames_decoded.fetch_add(1, Ordering::Relaxed);
                }
            }
            Err(e) => {
                debug!(
                    track_id = shared.track_id,
                    gop_id = gop_hdr.gop_id,
                    frame_idx = frame_hdr.frame_idx,
                    error = %e,
                    "video decode error; discarding rest of GOP and requesting PLI"
                );
                synced_gop_id = None;
                shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
                shared.request_recovery_pli();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use entmoot_video::{CaptureSessionInfo, CaptureStopHandle, LatestCaptureSlot};

    use super::*;

    struct NoopCaptureStop;
    impl CaptureStopHandle for NoopCaptureStop {}

    /// Records `(pts_us, forced_keyframe)` for every frame it is asked to encode, and every size
    /// it is switched to.
    struct RecordingEncoder {
        seen: Arc<Mutex<Vec<(u64, bool)>>>,
        resized_to: Arc<Mutex<Vec<(u32, u32)>>>,
        force_keyframe: bool,
    }

    fn test_shared_state(width: u32, height: u32, max: (u32, u32)) -> Arc<SharedPublishState> {
        Arc::new(SharedPublishState {
            track_id: 7,
            codec: VideoCodecId::H264,
            backend_label: "recording".into(),
            width: AtomicU32::new(width),
            height: AtomicU32::new(height),
            max_width: max.0,
            max_height: max.1,
            target_fps: 10,
            stop_flag: AtomicBool::new(false),
            pli_requested: AtomicBool::new(false),
            bitrate_kbps: AtomicU32::new(1_000),
            frames_sent: AtomicU64::new(0),
            keyframes_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            capture_dropped_frames: AtomicU64::new(0),
            audio_packets_sent: AtomicU64::new(0),
        })
    }

    fn synthetic_capture(slot: &LatestCaptureSlot, width: u32, height: u32) -> VideoCaptureStream {
        VideoCaptureStream::from_slot(
            CaptureSessionInfo {
                width,
                height,
                source_label: "Synthetic".into(),
                process_id: None,
                restore_token: None,
            },
            slot.clone(),
            Box::new(NoopCaptureStop),
        )
    }

    impl VideoEncoder for RecordingEncoder {
        fn codec(&self) -> VideoCodecId {
            VideoCodecId::H264
        }
        fn backend_label(&self) -> String {
            "recording".into()
        }
        fn is_hardware(&self) -> bool {
            false
        }
        fn request_keyframe(&mut self) {
            self.force_keyframe = true;
        }
        fn set_bitrate_kbps(&mut self, _bitrate_kbps: u32) -> Result<(), VideoError> {
            Ok(())
        }
        fn set_dimensions(&mut self, width: u32, height: u32) -> Result<(), VideoError> {
            self.resized_to.lock().unwrap().push((width, height));
            self.force_keyframe = true;
            Ok(())
        }
        fn encode(
            &mut self,
            frame: &VideoFrame,
            out: &mut Vec<EncodedVideoPacket>,
        ) -> Result<(), VideoError> {
            let is_keyframe = std::mem::take(&mut self.force_keyframe);
            self.seen.lock().unwrap().push((frame.pts_us, is_keyframe));
            out.push(EncodedVideoPacket {
                data: Bytes::from_static(b"au"),
                pts_us: frame.pts_us,
                is_keyframe,
            });
            Ok(())
        }
        fn flush(&mut self, _out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError> {
            Ok(())
        }
    }

    fn wait_for_len(seen: &Mutex<Vec<(u64, bool)>>, len: usize) -> Vec<(u64, bool)> {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let snapshot = seen.lock().unwrap().clone();
            if snapshot.len() >= len || Instant::now() >= deadline {
                return snapshot;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn encode_loop_encodes_held_back_frame_and_reencodes_static_screen_on_pli() {
        let slot = LatestCaptureSlot::new();
        let capture = synthetic_capture(&slot, 16, 16);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let encoder = Box::new(RecordingEncoder {
            seen: Arc::clone(&seen),
            resized_to: Arc::default(),
            force_keyframe: false,
        });
        let shared = test_shared_state(16, 16, (0, 0));
        let (_cmd_tx, cmd_rx) = std_mpsc::channel();
        let (pkt_tx, _pkt_rx) = tokio_mpsc::channel(64);
        let loop_shared = Arc::clone(&shared);
        // 10 fps: encodes must be at least 75 ms apart.
        let handle = thread::spawn(move || {
            run_video_encode_loop(capture, encoder, 10, cmd_rx, pkt_tx, loop_shared, None);
        });

        slot.push(VideoFrame::new_bgra(16, 16, 1_000));
        assert_eq!(wait_for_len(&seen, 1).len(), 1);

        // Arrives inside the 75 ms spacing and nothing follows (screen goes static): it must
        // still be encoded once it is due.
        slot.push(VideoFrame::new_bgra(16, 16, 2_000));
        let after_burst = wait_for_len(&seen, 2);
        assert_eq!(
            after_burst.len(),
            2,
            "held-back final frame was never encoded"
        );
        assert_eq!(after_burst[1].0, 2_000);

        // Static screen: a PLI re-encodes the last frame as a keyframe with an advanced pts.
        shared.pli_requested.store(true, Ordering::Release);
        let after_pli = wait_for_len(&seen, 3);
        assert_eq!(
            after_pli.len(),
            3,
            "PLI on a static screen produced no frame"
        );
        assert!(after_pli[2].1, "static re-encode must be a keyframe");
        assert!(after_pli[2].0 > 2_000, "static re-encode pts must advance");

        shared.stop_flag.store(true, Ordering::Release);
        handle.join().unwrap();
    }

    #[test]
    fn resize_debouncer_waits_for_size_to_settle() {
        let t0 = Instant::now();
        let mut resize = ResizeDebouncer::new((1280, 720));

        // Dragging: the wanted size keeps changing, so nothing is due.
        resize.observe((1300, 720), t0);
        resize.observe((1320, 720), t0 + Duration::from_millis(100));
        resize.observe((1340, 720), t0 + Duration::from_millis(200));
        assert_eq!(resize.due(t0 + Duration::from_millis(300)), None);

        // Released: due once the last size has held for `RESIZE_SETTLE`.
        assert_eq!(
            resize.due(t0 + Duration::from_millis(200) + RESIZE_SETTLE),
            Some((1340, 720))
        );
        resize.applied((1340, 720));
        assert_eq!(resize.due(t0 + Duration::from_secs(10)), None);

        // Dragged back to the current size before settling: nothing to do.
        resize.observe((1400, 720), t0);
        resize.observe((1340, 720), t0 + Duration::from_millis(50));
        assert_eq!(resize.due(t0 + Duration::from_secs(10)), None);

        // A refused size isn't retried, but a different one is.
        resize.observe((5000, 720), t0);
        resize.rejected((5000, 720));
        resize.observe((5000, 720), t0 + Duration::from_millis(10));
        assert_eq!(resize.due(t0 + Duration::from_secs(10)), None);
        resize.observe((1500, 720), t0);
        assert_eq!(resize.due(t0 + RESIZE_SETTLE), Some((1500, 720)));
    }

    #[test]
    fn encode_loop_switches_encoder_size_after_capture_resize() {
        let slot = LatestCaptureSlot::new();
        let capture = synthetic_capture(&slot, 64, 32);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let resized_to = Arc::new(Mutex::new(Vec::new()));
        let encoder = Box::new(RecordingEncoder {
            seen: Arc::clone(&seen),
            resized_to: Arc::clone(&resized_to),
            force_keyframe: false,
        });
        // Capped at 64x64: a 128x32 window must encode at 64x16 to keep its aspect ratio.
        let shared = test_shared_state(64, 32, (64, 64));
        let (_cmd_tx, cmd_rx) = std_mpsc::channel();
        let (pkt_tx, mut pkt_rx) = tokio_mpsc::channel(64);
        let loop_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            run_video_encode_loop(capture, encoder, 10, cmd_rx, pkt_tx, loop_shared, None);
        });

        slot.push(VideoFrame::new_bgra(64, 32, 1_000));
        assert_eq!(wait_for_len(&seen, 1).len(), 1);

        // The window is resized, then the screen goes static.
        slot.push(VideoFrame::new_bgra(128, 32, 2_000));
        let deadline = Instant::now() + Duration::from_secs(2);
        while resized_to.lock().unwrap().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*resized_to.lock().unwrap(), vec![(64, 16)]);
        assert_eq!(shared.width.load(Ordering::Acquire), 64);
        assert_eq!(shared.height.load(Ordering::Acquire), 16);

        // The static frame is re-encoded at the new size as a keyframe.
        let after = wait_for_len(&seen, 3);
        assert!(
            after.len() >= 3,
            "resized static screen was never re-encoded"
        );
        shared.stop_flag.store(true, Ordering::Release);
        handle.join().unwrap();

        let mut packets = Vec::new();
        while let Ok(p) = pkt_rx.try_recv() {
            packets.push(p);
        }
        let first_after_resize = packets
            .iter()
            .position(|p| p.packet.is_keyframe && (p.width, p.height) == (64, 16))
            .expect("no keyframe was published at the new size");
        assert!(
            packets[first_after_resize..]
                .iter()
                .all(|p| (p.width, p.height) == (64, 16)),
            "packets after the resize must carry the new size"
        );
        assert!(
            packets[..first_after_resize]
                .iter()
                .all(|p| (p.width, p.height) == (64, 32)),
            "packets before the resize must keep the old size"
        );
    }

    #[test]
    fn preview_worker_publishes_downscaled_nv12_only_while_read() {
        let slot = VideoFrameSlot::new();
        let (tx, rx) = std_mpsc::sync_channel(1);
        let worker_slot = slot.clone();
        let worker = thread::spawn(move || run_preview_loop(rx, worker_slot, 7));
        let mut feed = PreviewFeed::new(tx);
        let wait_for_generation = |generation: u64| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while slot.generation() < generation && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            slot.generation()
        };
        let capture = |pts| Arc::new(VideoFrame::new_bgra(2560, 1440, pts));

        assert!(feed.offer(&capture(1)));
        assert_eq!(wait_for_generation(1), 1);
        // Throttled: too soon after the previous frame.
        assert!(!feed.offer(&capture(2)));
        let first = slot.latest().expect("preview frame");
        assert_eq!((first.width, first.height, first.pts_us), (1280, 720, 1));
        assert_eq!(first.frame.planes.len(), 2);

        // The slot was read since the last frame, so the next one is converted.
        thread::sleep(PREVIEW_MIN_INTERVAL + Duration::from_millis(5));
        assert!(feed.offer(&capture(3)));
        assert_eq!(wait_for_generation(2), 2);

        // Nothing read the slot since, so this one is skipped.
        thread::sleep(PREVIEW_MIN_INTERVAL + Duration::from_millis(5));
        assert!(feed.offer(&capture(4)));
        drop(feed);
        worker.join().unwrap();
        assert_eq!(slot.generation(), 2);
    }

    #[test]
    fn compute_encode_dimensions_preserves_aspect_and_avoids_upscaling() {
        // 4K -> 1080p bounding box
        assert_eq!(
            compute_encode_dimensions(3840, 2160, 1920, 1080),
            (1920, 1080)
        );
        // 1440p -> 1080p bounding box
        assert_eq!(
            compute_encode_dimensions(2560, 1440, 1920, 1080),
            (1920, 1080)
        );
        // 21:9 ultrawide -> fits within 1920x1080 without distortion
        assert_eq!(
            compute_encode_dimensions(3440, 1440, 1920, 1080),
            (1920, 802)
        );
        // Small window never upscales, odd dims truncated to even
        assert_eq!(
            compute_encode_dimensions(1201, 799, 1920, 1080),
            (1200, 798)
        );
        // Native mode (`0 x 0`) preserves source dims
        assert_eq!(compute_encode_dimensions(2560, 1440, 0, 0), (2560, 1440));
    }

    #[test]
    fn video_frame_slot_tracks_generation_and_latest_frame() {
        let slot = VideoFrameSlot::new();
        assert_eq!(slot.generation(), 0);
        assert!(slot.latest().is_none());

        let g1 = slot.publish(VideoFrame::new_nv12(320, 180, 1_000));
        assert_eq!(g1, 1);
        assert_eq!(slot.generation(), 1);
        let latest = slot.latest().expect("frame should be published");
        assert_eq!(latest.width, 320);
        assert_eq!(latest.height, 180);
        assert_eq!(latest.pts_us, 1_000);

        let g2 = slot.publish(VideoFrame::new_nv12(640, 360, 2_000));
        assert_eq!(g2, 2);
        let latest = slot.latest().expect("second frame should replace first");
        assert_eq!(latest.width, 640);
        assert_eq!(latest.generation, 2);
    }
}
