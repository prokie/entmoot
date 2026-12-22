//! Local video publishing: capture → encode → MoQ-style GOP streams, with paired screen audio
//! and a downscaled self-preview.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use entmoot_audio::{
    AudioProfile, AudioTrackCodecInfo, CaptureStream, FrameDurationMode, MAX_OPUS_PACKET_BYTES,
    OpusVoiceEncoder,
};
use entmoot_proto::media::{
    VideoCodecId, VideoFrameFlags, VideoFrameHeader, VideoGopFlags, VideoGopHeader,
};
use entmoot_proto::wire::VideoStreamKind;
use entmoot_video::{
    CaptureRecv, CapturedFrame, EncodedVideoPacket, Nv12Scaler, VideoCaptureStream, VideoEncoder,
};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinHandle as TokioJoinHandle;
use tracing::{debug, info, warn};

use crate::client::{VideoGopSender, VideoStreamTransport, VoiceDatagramTransport};

use super::timing::{average_ms, update_average_us};
use super::{VideoEngineError, VideoFrameSlot, VideoPublishTelemetry, compute_encode_dimensions};

/// Bounding box for local screen-share preview frames (downscaled to fit, keeping the aspect).
const PREVIEW_MAX_WIDTH: u32 = 1280;
/// See [`PREVIEW_MAX_WIDTH`].
const PREVIEW_MAX_HEIGHT: u32 = 720;
/// Minimum spacing between frames handed to the preview worker (caps the preview at ~30 fps).
const PREVIEW_MIN_INTERVAL: Duration = Duration::from_millis(33);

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
    /// Changes if the encoder has to switch how it takes frames.
    backend_label: std::sync::Mutex<String>,
    /// Current encoded size; changes when the captured window is resized.
    width: AtomicU32,
    height: AtomicU32,
    /// Bounding box for the encoded size (`0` × `0`: the capture size).
    max_width: u32,
    max_height: u32,
    target_fps: u32,
    stop_flag: AtomicBool,
    pli_requested: AtomicBool,
    congestion_keyframe: AtomicBool,
    bitrate_kbps: AtomicU32,
    frames_sent: AtomicU64,
    keyframes_sent: AtomicU64,
    bytes_sent: AtomicU64,
    capture_dropped_frames: AtomicU64,
    frames_captured: AtomicU64,
    /// Running averages of the encoder's stage times, in microseconds.
    convert_avg_us: AtomicU32,
    upload_avg_us: AtomicU32,
    encode_avg_us: AtomicU32,
    audio_packets_sent: AtomicU64,
    audio_bytes_sent: AtomicU64,
    audio_codec: Option<std::sync::Mutex<AudioTrackCodecInfo>>,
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
            backend_label: self
                .shared
                .backend_label
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            width: self.shared.width.load(Ordering::Relaxed),
            height: self.shared.height.load(Ordering::Relaxed),
            target_fps: self.shared.target_fps,
            bitrate_kbps: self.shared.bitrate_kbps.load(Ordering::Relaxed),
            frames_sent: self.shared.frames_sent.load(Ordering::Relaxed),
            keyframes_sent: self.shared.keyframes_sent.load(Ordering::Relaxed),
            bytes_sent: self.shared.bytes_sent.load(Ordering::Relaxed),
            capture_dropped_frames: self.shared.capture_dropped_frames.load(Ordering::Relaxed),
            frames_captured: self.shared.frames_captured.load(Ordering::Relaxed),
            convert_ms: average_ms(&self.shared.convert_avg_us),
            upload_ms: average_ms(&self.shared.upload_avg_us),
            encode_ms: average_ms(&self.shared.encode_avg_us),
            audio_packets_sent: self.shared.audio_packets_sent.load(Ordering::Relaxed),
            audio_bytes_sent: self.shared.audio_bytes_sent.load(Ordering::Relaxed),
            audio_codec: self
                .shared
                .audio_codec
                .as_ref()
                .map(|m| *m.lock().unwrap_or_else(|e| e.into_inner())),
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
    stopped: bool,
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

        let attached_encoder = match params.attached_audio {
            Some(attached) => {
                let audio_enc = OpusVoiceEncoder::new(
                    attached.audio_track_id,
                    AudioProfile::ScreenAudio {
                        bitrate_kbps: attached.bitrate_kbps,
                    },
                    FrameDurationMode::Ms10,
                )?;
                Some((attached, audio_enc))
            }
            None => None,
        };
        let audio_codec = attached_encoder
            .as_ref()
            .map(|(_, enc)| std::sync::Mutex::new(enc.codec_info()));

        let shared = Arc::new(SharedPublishState {
            track_id: params.video_track_id,
            codec,
            backend_label: std::sync::Mutex::new(backend_label.clone()),
            width: AtomicU32::new(params.width),
            height: AtomicU32::new(params.height),
            max_width: params.max_width,
            max_height: params.max_height,
            target_fps: fps_num,
            stop_flag: AtomicBool::new(false),
            pli_requested: AtomicBool::new(true),
            congestion_keyframe: AtomicBool::new(false),
            bitrate_kbps: AtomicU32::new(params.bitrate_kbps),
            frames_sent: AtomicU64::new(0),
            keyframes_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            capture_dropped_frames: AtomicU64::new(0),
            frames_captured: AtomicU64::new(0),
            convert_avg_us: AtomicU32::new(0),
            upload_avg_us: AtomicU32::new(0),
            encode_avg_us: AtomicU32::new(0),
            audio_packets_sent: AtomicU64::new(0),
            audio_bytes_sent: AtomicU64::new(0),
            audio_codec,
        });

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<PublishCmd>();
        let (pkt_tx, pkt_rx) = tokio_mpsc::channel::<PublishedPacket>(64);

        // 1. Async QUIC GOP-per-uni-stream sender task.
        let net_shared = Arc::clone(&shared);
        let net_task = tokio::spawn(run_video_publish_net(
            params.video_transport,
            pkt_rx,
            params.kind,
            params.chroma_444,
            net_shared,
        ));

        let preview_slot = VideoFrameSlot::new();
        // Construct the engine before spawning OS threads so any spawn failure drops `engine`
        // and stops/joins everything already started.
        let mut engine = Self {
            control: VideoPublishControl {
                shared: Arc::clone(&shared),
                cmd_tx,
            },
            preview_slot: preview_slot.clone(),
            net_task,
            video_thread: None,
            preview_thread: None,
            audio_thread: None,
            stopped: false,
        };

        // 2. Optional paired 48 kHz stereo Opus screen/game audio thread (bypasses voice DSP).
        if let Some((attached, audio_enc)) = attached_encoder {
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
            engine.audio_thread = Some(handle);
        }

        // 3. Local preview worker: downscales captured frames to NV12 off the encode thread.
        // Declared after `engine` so `preview` / `preview_tx` drops before `engine` joins
        // `preview_thread` if spawning `video_thread` fails.
        let (preview_tx, preview_rx) = std_mpsc::sync_channel::<Arc<CapturedFrame>>(1);
        let worker_slot = preview_slot;
        let track_id = params.video_track_id;
        engine.preview_thread = Some(
            thread::Builder::new()
                .name("entmoot-video-preview".to_string())
                .spawn(move || run_preview_loop(preview_rx, worker_slot, track_id))?,
        );

        // 4. Dedicated capture + video encode thread.
        let enc_shared = Arc::clone(&shared);
        let preview = PreviewFeed::new(preview_tx);
        engine.video_thread = Some(
            thread::Builder::new()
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
                })?,
        );

        info!(
            track_id = params.video_track_id,
            kind = ?params.kind,
            ?codec,
            backend = %backend_label,
            width = params.width,
            height = params.height,
            fps = fps_num,
            bitrate_kbps = params.bitrate_kbps,
            has_audio = engine.audio_thread.is_some(),
            "started VideoPublishEngine"
        );

        Ok(engine)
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

    /// Whether the stream ended by itself because its capture source went away (the shared window
    /// was closed, the camera was unplugged). The engine still has to be stopped.
    pub fn has_ended(&self) -> bool {
        // Nothing else ends the encode thread while the engine runs.
        self.video_thread.as_ref().is_none_or(|t| t.is_finished())
    }

    /// Stops all capture, encode, and transmit tasks cleanly.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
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

/// Paces encodes to the target frame rate on a fixed grid of `interval`-spaced slots.
///
/// A frame may be encoded up to a quarter interval early, so capture jitter doesn't skip frames,
/// and a capture faster than the target (a 144 Hz monitor) is thinned out to it. The grid doesn't
/// move when an encode is slow, so an encode that takes most of the interval doesn't delay every
/// later frame.
struct FramePacer {
    interval: Duration,
    early: Duration,
    /// Slot of the next frame to encode; `None` until the first encode.
    next_due: Option<Instant>,
}

impl FramePacer {
    fn new(interval: Duration) -> Self {
        Self {
            interval,
            early: interval / 4,
            next_due: None,
        }
    }

    /// How long until a frame may be encoded (zero if it may be now).
    fn wait(&self, now: Instant) -> Duration {
        self.next_due.map_or(Duration::ZERO, |due| {
            due.saturating_duration_since(now + self.early)
        })
    }

    /// Records a frame whose encode started at `at`.
    fn encoded(&mut self, at: Instant) {
        let next_slot = self.next_due.unwrap_or(at) + self.interval;
        // After a pause (a static screen) the grid is far behind: restart it from `at`.
        self.next_due = Some(next_slot.max(at + self.interval - self.early));
    }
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
    tx: std_mpsc::SyncSender<Arc<CapturedFrame>>,
    last_sent: Option<Instant>,
}

impl PreviewFeed {
    fn new(tx: std_mpsc::SyncSender<Arc<CapturedFrame>>) -> Self {
        Self {
            tx,
            last_sent: None,
        }
    }

    /// Returns whether `frame` was handed over.
    fn offer(&mut self, frame: &Arc<CapturedFrame>) -> bool {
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
fn run_preview_loop(
    rx: std_mpsc::Receiver<Arc<CapturedFrame>>,
    slot: VideoFrameSlot,
    track_id: u32,
) {
    let mut scaler = Nv12Scaler::new();
    let mut seen_reads = None;
    while let Ok(frame) = rx.recv() {
        let reads = slot.read_count();
        if seen_reads == Some(reads) {
            continue;
        }
        seen_reads = Some(reads);

        let (width, height) = compute_encode_dimensions(
            frame.width(),
            frame.height(),
            PREVIEW_MAX_WIDTH,
            PREVIEW_MAX_HEIGHT,
        );
        match scaler.captured_to_nv12(&frame, width, height) {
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
    let idle_wait = frame_interval.min(Duration::from_millis(20));
    let mut pacer = FramePacer::new(frame_interval);
    // Frames taken from the capture; the capture's own drop count adds the ones it overwrote.
    let mut frames_received: u64 = 0;
    // Newest captured frame not encoded yet (held back by `pacer`), with the instant
    // it arrived. A newer capture replaces it.
    let mut pending: Option<(CapturedFrame, Instant)> = None;
    // Last encoded frame, kept (not cloned) so a static screen can be re-encoded as an IDR.
    // Shared with the preview worker, which may still hold it briefly.
    let mut last_encoded: Option<(Arc<CapturedFrame>, Instant)> = None;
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
        let wait = if pending.is_some() {
            pacer.wait(Instant::now()).min(idle_wait)
        } else {
            idle_wait
        };
        match capture.recv_frame_timeout(wait) {
            CaptureRecv::Frame(frame) => {
                let dropped = capture.dropped_frames();
                frames_received += 1;
                shared
                    .capture_dropped_frames
                    .store(dropped, Ordering::Relaxed);
                shared
                    .frames_captured
                    .store(frames_received + dropped, Ordering::Relaxed);
                resize.observe(
                    compute_encode_dimensions(
                        frame.width(),
                        frame.height(),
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
                    "capture source closed; stopping video encode loop"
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

        let has_queue_space = pkt_tx.capacity() > 0;
        let pli = has_queue_space && shared.pli_requested.load(Ordering::Acquire);
        let spacing_ok = pacer.wait(Instant::now()).is_zero();
        let next = if pending.is_some() && (spacing_ok || pli) {
            pending.take()
        } else if pending.is_none() && pli {
            // Damage-driven compositors (Wayland, WGC) send nothing while the screen is static:
            // re-encode the last frame so a newly joined viewer gets an IDR. Its timestamp
            // advances from the capture clock by the time since that frame arrived.
            last_encoded.take().map(|(frame, arrived_at)| {
                let elapsed_us = u64::try_from(arrived_at.elapsed().as_micros()).unwrap_or(0);
                let pts_us = frame.pts_us().saturating_add(elapsed_us);
                // Copies a frame in CPU memory only if the preview worker still holds it.
                let frame = Arc::unwrap_or_clone(frame).with_pts_us(pts_us);
                (frame, Instant::now())
            })
        } else {
            None
        };
        let Some((frame, arrived_at)) = next else {
            encoded_out.clear();
            match encoder.poll(&mut encoded_out) {
                Ok(()) => {
                    if !forward_packets(&mut encoded_out, resize.current, &pkt_tx, &shared) {
                        return;
                    }
                }
                Err(e) => {
                    warn!(track_id = shared.track_id, error = %e, "video encoder poll failed");
                }
            }
            continue;
        };

        if has_queue_space
            && (shared.pli_requested.swap(false, Ordering::AcqRel)
                | shared.congestion_keyframe.swap(false, Ordering::AcqRel))
        {
            encoder.request_keyframe();
        }

        encoded_out.clear();
        let encode_started = Instant::now();
        let encode_result = encoder.encode_captured(&frame, &mut encoded_out);
        let frame = Arc::new(frame);
        if let Some(feed) = preview.as_mut() {
            let _ = feed.offer(&frame);
        }
        last_encoded = Some((frame, arrived_at));
        match encode_result {
            Ok(()) => {
                pacer.encoded(encode_started);
                let times = encoder.last_stage_times();
                update_average_us(&shared.convert_avg_us, times.convert);
                update_average_us(&shared.upload_avg_us, times.upload);
                update_average_us(&shared.encode_avg_us, times.encode);
                // An encoder that was reopened, perhaps without GPU input, starts over with one.
                if encoded_out.iter().any(|packet| packet.is_keyframe) {
                    *shared
                        .backend_label
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = encoder.backend_label();
                }
                if !forward_packets(&mut encoded_out, resize.current, &pkt_tx, &shared) {
                    return;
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

/// Hands `packets` (encoded at `size`) to the network task. Returns `false` once that task is
/// gone.
fn forward_packets(
    packets: &mut Vec<EncodedVideoPacket>,
    (width, height): (u32, u32),
    pkt_tx: &tokio_mpsc::Sender<PublishedPacket>,
    shared: &SharedPublishState,
) -> bool {
    for packet in packets.drain(..) {
        match pkt_tx.try_send(PublishedPacket {
            packet,
            width,
            height,
        }) {
            Ok(()) => {}
            Err(tokio_mpsc::error::TrySendError::Full(_)) => {
                // Uplink queue backed up: drop delta and ask for a fresh IDR once space opens
                // so latency never builds up without spinning keyframes while full.
                shared.congestion_keyframe.store(true, Ordering::Release);
                debug!(
                    track_id = shared.track_id,
                    "video publish queue full; dropped encoded packet and queued IDR"
                );
            }
            Err(tokio_mpsc::error::TrySendError::Closed(_)) => return false,
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GopAction {
    Open,
    Reuse,
    Drop,
}

fn decide_gop_action(is_keyframe: bool, has_active_gop: bool) -> GopAction {
    if is_keyframe {
        GopAction::Open
    } else if has_active_gop {
        GopAction::Reuse
    } else {
        GopAction::Drop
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
        VideoStreamKind::VideoStreamWebcam => VideoGopFlags::WEBCAM,
        VideoStreamKind::VideoStreamScreen => VideoGopFlags::SCREEN_SHARE,
    };
    let gop_flags = kind_flag
        | if chroma_444 {
            VideoGopFlags::CHROMA_444
        } else {
            VideoGopFlags::EMPTY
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

        match decide_gop_action(pkt.is_keyframe, active_gop.is_some()) {
            GopAction::Drop => {
                shared.pli_requested.store(true, Ordering::Release);
                debug!(
                    track_id = shared.track_id,
                    "dropped delta frame with no active GOP stream; requesting keyframe"
                );
                continue;
            }
            GopAction::Reuse => {}
            GopAction::Open => {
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
        }

        let Some(sender) = active_gop.as_mut() else {
            continue;
        };
        let frame_hdr = VideoFrameHeader {
            frame_idx,
            flags: if pkt.is_keyframe {
                VideoFrameFlags::KEYFRAME
            } else {
                VideoFrameFlags::EMPTY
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
    let mut last_reported_codec = encoder.codec_info();

    while !shared.stop_flag.load(Ordering::Acquire) {
        if !capture.try_read_frame(&mut pcm) {
            if capture.is_disconnected() {
                debug!(
                    track_id = shared.track_id,
                    "screen audio capture disconnected; stopping worker"
                );
                break;
            }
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
                    shared
                        .audio_bytes_sent
                        .fetch_add(info.payload_len as u64, Ordering::Relaxed);
                    let codec = encoder.codec_info();
                    if codec != last_reported_codec {
                        last_reported_codec = codec;
                        if let Some(slot) = &shared.audio_codec {
                            *slot.lock().unwrap_or_else(|e| e.into_inner()) = codec;
                        }
                    }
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use bytes::Bytes;
    use entmoot_video::{
        CaptureSessionInfo, CaptureStopHandle, EncoderBackendKind, LatestCaptureSlot, VideoError,
        VideoFrame,
    };

    use super::*;

    struct NoopCaptureStop;
    impl CaptureStopHandle for NoopCaptureStop {}

    /// Records `(pts_us, forced_keyframe)` for every frame it is asked to encode, and every size
    /// it is switched to. Each encode takes `delay`, like a busy GPU encoder. With `finished`,
    /// packets are held until the next [`VideoEncoder::poll`], like SVT-AV1's worker threads.
    struct RecordingEncoder {
        seen: Arc<Mutex<Vec<(u64, bool)>>>,
        resized_to: Arc<Mutex<Vec<(u32, u32)>>>,
        force_keyframe: bool,
        delay: Duration,
        finished: Option<Vec<EncodedVideoPacket>>,
    }

    fn test_shared_state(width: u32, height: u32, max: (u32, u32)) -> Arc<SharedPublishState> {
        Arc::new(SharedPublishState {
            track_id: 7,
            codec: VideoCodecId::H264,
            backend_label: Mutex::new("recording".into()),
            width: AtomicU32::new(width),
            height: AtomicU32::new(height),
            max_width: max.0,
            max_height: max.1,
            target_fps: 10,
            stop_flag: AtomicBool::new(false),
            pli_requested: AtomicBool::new(false),
            congestion_keyframe: AtomicBool::new(false),
            bitrate_kbps: AtomicU32::new(1_000),
            frames_sent: AtomicU64::new(0),
            keyframes_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            capture_dropped_frames: AtomicU64::new(0),
            frames_captured: AtomicU64::new(0),
            convert_avg_us: AtomicU32::new(0),
            upload_avg_us: AtomicU32::new(0),
            encode_avg_us: AtomicU32::new(0),
            audio_packets_sent: AtomicU64::new(0),
            audio_bytes_sent: AtomicU64::new(0),
            audio_codec: None,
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
        fn name(&self) -> &str {
            "recording"
        }
        fn backend_kind(&self) -> EncoderBackendKind {
            EncoderBackendKind::Software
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
            thread::sleep(self.delay);
            let is_keyframe = std::mem::take(&mut self.force_keyframe);
            self.seen.lock().unwrap().push((frame.pts_us, is_keyframe));
            let packet = EncodedVideoPacket {
                data: Bytes::from_static(b"au"),
                pts_us: frame.pts_us,
                is_keyframe,
            };
            match self.finished.as_mut() {
                Some(finished) => finished.push(packet),
                None => out.push(packet),
            }
            Ok(())
        }
        fn poll(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError> {
            out.extend(self.finished.iter_mut().flat_map(|f| f.drain(..)));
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
            delay: Duration::ZERO,
            finished: None,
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
    fn encode_loop_keeps_full_frame_rate_when_encoding_takes_half_the_interval() {
        let slot = LatestCaptureSlot::new();
        let capture = synthetic_capture(&slot, 16, 16);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let encoder = Box::new(RecordingEncoder {
            seen: Arc::clone(&seen),
            resized_to: Arc::default(),
            force_keyframe: false,
            delay: Duration::from_millis(25),
            finished: None,
        });
        let shared = test_shared_state(16, 16, (0, 0));
        let (_cmd_tx, cmd_rx) = std_mpsc::channel();
        let (pkt_tx, _pkt_rx) = tokio_mpsc::channel(64);
        let loop_shared = Arc::clone(&shared);
        // 20 fps: a frame every 50 ms, each taking 25 ms to encode.
        let handle = thread::spawn(move || {
            run_video_encode_loop(capture, encoder, 20, cmd_rx, pkt_tx, loop_shared, None);
        });

        let frames = 30u64;
        let interval = Duration::from_millis(50);
        let t0 = Instant::now();
        for i in 0..frames {
            // Absolute deadlines, so sleep overshoot doesn't add up.
            let due = t0 + interval * u32::try_from(i).unwrap();
            thread::sleep(due.saturating_duration_since(Instant::now()));
            slot.push(VideoFrame::new_bgra(16, 16, i * 50_000));
        }
        thread::sleep(interval * 2);
        shared.stop_flag.store(true, Ordering::Release);
        handle.join().unwrap();

        let encoded = seen.lock().unwrap().len() as u64;
        // Spacing measured from the end of the previous encode allowed only one frame per
        // 37.5 + 25 ms, i.e. 24 of these 30.
        assert!(
            encoded >= frames - 2,
            "encoded {encoded} of {frames} frames delivered at the target rate"
        );
        assert_eq!(slot.dropped_frames(), 0);
    }

    #[test]
    fn encode_loop_sends_packets_an_asynchronous_encoder_finishes_later() {
        let slot = LatestCaptureSlot::new();
        let capture = synthetic_capture(&slot, 16, 16);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let encoder = Box::new(RecordingEncoder {
            seen: Arc::clone(&seen),
            resized_to: Arc::default(),
            force_keyframe: false,
            delay: Duration::ZERO,
            finished: Some(Vec::new()),
        });
        let shared = test_shared_state(16, 16, (0, 0));
        let (_cmd_tx, cmd_rx) = std_mpsc::channel();
        let (pkt_tx, mut pkt_rx) = tokio_mpsc::channel(64);
        let loop_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            run_video_encode_loop(capture, encoder, 10, cmd_rx, pkt_tx, loop_shared, None);
        });

        // One frame, then a static screen: no later encode call would carry its packet out.
        slot.push(VideoFrame::new_bgra(16, 16, 1_000));
        let deadline = Instant::now() + Duration::from_secs(2);
        let packet = loop {
            if let Ok(p) = pkt_rx.try_recv() {
                break Some(p);
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(5));
        };
        shared.stop_flag.store(true, Ordering::Release);
        handle.join().unwrap();
        assert_eq!(
            packet
                .expect("finished packet was never sent")
                .packet
                .pts_us,
            1_000
        );
    }

    #[test]
    fn frame_pacer_holds_the_target_rate() {
        let interval = Duration::from_micros(16_667);
        let t0 = Instant::now();
        // Encodes of a capture delivering a frame every `period`, with `jitter` on alternate
        // frames, over one second.
        let encodes = |period: Duration, jitter: Duration| {
            let mut pacer = FramePacer::new(interval);
            let mut count = 0;
            let mut t = t0;
            while t < t0 + Duration::from_secs(1) {
                let arrival = if count % 2 == 1 { t + jitter } else { t };
                if pacer.wait(arrival).is_zero() {
                    pacer.encoded(arrival);
                    count += 1;
                }
                t += period;
            }
            count
        };
        assert_eq!(
            encodes(interval, Duration::from_millis(3)),
            60,
            "60 Hz with jitter"
        );
        let at_144 = encodes(Duration::from_micros(6_944), Duration::ZERO);
        // 60 slots, plus the one at 1 s taken a little early.
        assert!((58..=61).contains(&at_144), "144 Hz thinned to {at_144}");

        // After a static screen, the full rate resumes on a fresh grid.
        let mut pacer = FramePacer::new(interval);
        pacer.encoded(t0);
        let resume = t0 + Duration::from_secs(5);
        for k in 0..10 {
            let at = resume + interval * k;
            assert!(pacer.wait(at).is_zero(), "frame {k} after the pause");
            pacer.encoded(at);
        }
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
            delay: Duration::ZERO,
            finished: None,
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
    fn encode_loop_does_not_spin_keyframes_while_queue_is_full() {
        let slot = LatestCaptureSlot::new();
        let capture = synthetic_capture(&slot, 16, 16);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let encoder = Box::new(RecordingEncoder {
            seen: Arc::clone(&seen),
            resized_to: Arc::new(Mutex::new(Vec::new())),
            force_keyframe: false,
            delay: Duration::ZERO,
            finished: None,
        });
        let shared = test_shared_state(16, 16, (16, 16));
        let (_cmd_tx, cmd_rx) = std_mpsc::channel();
        // Capacity 1: the first encoded frame fills it immediately.
        let (pkt_tx, mut pkt_rx) = tokio_mpsc::channel(1);
        let loop_shared = Arc::clone(&shared);
        let handle = thread::spawn(move || {
            run_video_encode_loop(capture, encoder, 20, cmd_rx, pkt_tx, loop_shared, None);
        });

        slot.push(VideoFrame::new_bgra(16, 16, 1_000));
        wait_for_len(&seen, 1);

        // Push a second frame while the queue is full to trigger congestion_keyframe.
        slot.push(VideoFrame::new_bgra(16, 16, 2_000));
        wait_for_len(&seen, 2);
        assert!(shared.congestion_keyframe.load(Ordering::Acquire));

        // Even with a PLI pending while full, static re-encodes must stay paused.
        shared.pli_requested.store(true, Ordering::Release);
        thread::sleep(Duration::from_millis(80));
        assert_eq!(seen.lock().unwrap().len(), 2);

        // Drain the queue so space opens; the pending PLI/congestion triggers a keyframe.
        let _ = pkt_rx.try_recv().unwrap();
        let after = wait_for_len(&seen, 3);
        assert!(after[2].1, "expected keyframe once queue space opened");
        assert!(!shared.pli_requested.load(Ordering::Acquire));
        assert!(!shared.congestion_keyframe.load(Ordering::Acquire));

        shared.stop_flag.store(true, Ordering::Release);
        handle.join().unwrap();
    }

    #[test]
    fn delta_frames_without_active_gop_are_dropped() {
        assert_eq!(decide_gop_action(false, false), GopAction::Drop);
        assert_eq!(decide_gop_action(true, false), GopAction::Open);
        assert_eq!(decide_gop_action(true, true), GopAction::Open);
        assert_eq!(decide_gop_action(false, true), GopAction::Reuse);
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
        let capture = |pts| Arc::new(CapturedFrame::from(VideoFrame::new_bgra(2560, 1440, pts)));

        let first_frame = capture(1);
        let throttled_frame = capture(2);
        assert!(feed.offer(&first_frame));
        // Throttled: too soon after the previous frame (check before waiting on the worker,
        // whose 1440p conversion + sleep can exceed `PREVIEW_MIN_INTERVAL` in debug builds).
        assert!(!feed.offer(&throttled_frame));
        assert_eq!(wait_for_generation(1), 1);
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
}
