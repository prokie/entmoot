//! Opt-in viewing of remote video streams: GOP stream receive → decode → [`VideoFrameSlot`].

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use entmoot_proto::media::{VideoCodecId, VideoFrameFlags, VideoFrameHeader, VideoGopHeader};
use entmoot_video::{VideoDecoder, VideoFrame, open_decoder};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinHandle as TokioJoinHandle;
use tracing::{debug, info, warn};

use crate::client::{VideoGopReceiver, VideoStreamTransport};

use super::timing::{
    ArrivalJitter, FrameSize, RecentLargest, WorstGap, average_ms, store_us, update_average_us,
};
use super::{VideoEngineError, VideoFrameSlot, VideoViewerTelemetry};

/// Minimum delay between consecutive automatic recovery PLI requests per watched track.
const CLIENT_PLI_MIN_INTERVAL_MS: u64 = 400;

/// Upper bound for reading an incoming GOP stream's header after the stream is accepted.
const GOP_HEADER_TIMEOUT: Duration = Duration::from_secs(2);

/// How long an interrupted GOP stream waits for a newer GOP before asking for a keyframe. The
/// SFU resets a GOP stream as soon as a newer one starts, and the reset can arrive before the
/// newer stream's header has been read.
const SUPERSEDED_GOP_GRACE: Duration = Duration::from_millis(250);

/// Sentinel value indicating no GOP has been received yet on a watched track.
const NO_GOP_RECEIVED: u64 = u64::MAX;

/// Maximum queued incoming video units waiting for decode per watched track.
const DECODE_QUEUE_CAPACITY: usize = 64;

fn is_newer_gop(candidate: u32, current: u32) -> bool {
    let diff = candidate.wrapping_sub(current);
    diff != 0 && diff < 0x8000_0000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueuePushResult {
    Pushed { evicted: usize },
    Full,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueRecvError {
    Timeout,
    Closed,
}

struct GopFrameQueueState {
    frames: VecDeque<IncomingVideoUnit>,
    closed: bool,
}

/// Bounded decode queue that evicts stale frames from older GOPs so a newer GOP's recovery
/// keyframe is never dropped behind a full queue of obsolete frames.
struct GopFrameQueue {
    state: Mutex<GopFrameQueueState>,
    ready: Condvar,
    capacity: usize,
}

impl GopFrameQueue {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(GopFrameQueueState {
                frames: VecDeque::with_capacity(capacity),
                closed: false,
            }),
            ready: Condvar::new(),
            capacity,
        }
    }

    fn push(&self, unit: IncomingVideoUnit) -> QueuePushResult {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return QueuePushResult::Closed;
        }
        let gop_id = unit.gop_header.gop_id;
        let before = state.frames.len();
        state
            .frames
            .retain(|queued| !is_newer_gop(gop_id, queued.gop_header.gop_id));
        let evicted = before - state.frames.len();
        if state.frames.len() >= self.capacity {
            return QueuePushResult::Full;
        }
        state.frames.push_back(unit);
        self.ready.notify_one();
        QueuePushResult::Pushed { evicted }
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<IncomingVideoUnit, QueueRecvError> {
        let deadline = Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(unit) = state.frames.pop_front() {
                return Ok(unit);
            }
            if state.closed {
                return Err(QueueRecvError::Closed);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(QueueRecvError::Timeout);
            }
            let (guard, timeout_result) = self
                .ready
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
            if timeout_result.timed_out() && state.frames.is_empty() && !state.closed {
                return Err(QueueRecvError::Timeout);
            }
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        drop(state);
        self.ready.notify_all();
    }
}

struct IncomingVideoUnit {
    gop_header: VideoGopHeader,
    frame_header: VideoFrameHeader,
    payload: Bytes,
    /// When the frame was read off its GOP stream.
    received_at: Instant,
}

struct WatchedTrackShared {
    track_id: u32,
    frame_slot: VideoFrameSlot,
    queue: Arc<GopFrameQueue>,
    latest_gop_id: AtomicU64,
    stop_flag: AtomicBool,
    frames_decoded: AtomicU64,
    frames_dropped: AtomicU64,
    bytes_received: AtomicU64,
    keyframes_received: AtomicU64,
    recovery_requests: AtomicU64,
    /// Running averages of the decode thread's stage times, in µs.
    queue_avg_us: AtomicU32,
    decode_avg_us: AtomicU32,
    /// See [`VideoViewerTelemetry::jitter_ms`]; in µs.
    jitter_us: AtomicU32,
    /// See [`VideoViewerTelemetry::sender_worst_gap_ms`]; in µs, `0` until measured.
    sender_worst_gap_us: AtomicU32,
    /// The largest recent frame, packed by [`FrameSize::to_bits`].
    largest_frame: AtomicU64,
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
                if self.pli_tx.send(self.track_id).is_ok() {
                    self.recovery_requests.fetch_add(1, Ordering::Relaxed);
                }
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
                if !is_newer_gop(gop_id, prev) {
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
        let shown = self.frame_slot.shown_stats();
        let sender_worst_gap_us = self.sender_worst_gap_us.load(Ordering::Relaxed);
        let largest_frame = FrameSize::from_bits(self.largest_frame.load(Ordering::Relaxed));
        VideoViewerTelemetry {
            track_id: self.track_id,
            codec,
            backend_label,
            width,
            height,
            frames_decoded: self.frames_decoded.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            frames_shown: shown.frames,
            bytes_received: self.bytes_received.load(Ordering::Relaxed),
            keyframes_received: self.keyframes_received.load(Ordering::Relaxed),
            recovery_requests: self.recovery_requests.load(Ordering::Relaxed),
            queue_ms: average_ms(&self.queue_avg_us),
            decode_ms: average_ms(&self.decode_avg_us),
            jitter_ms: average_ms(&self.jitter_us),
            sender_worst_gap_ms: (sender_worst_gap_us != 0)
                .then(|| sender_worst_gap_us as f32 / 1000.0),
            shown_worst_gap_ms: shown.worst_gap.map(|gap| gap.as_secs_f32() * 1000.0),
            largest_frame_bytes: largest_frame.bytes,
            largest_frame_keyframe: largest_frame.keyframe,
            latest_gop_id: (raw_gop != NO_GOP_RECEIVED).then_some(raw_gop as u32),
        }
    }
}

pub(crate) struct WatchedTrackHandle {
    shared: Arc<WatchedTrackShared>,
    decode_thread: Option<JoinHandle<()>>,
}

impl WatchedTrackHandle {
    pub(crate) fn stop(mut self) {
        self.shared.stop_flag.store(true, Ordering::Release);
        self.shared.queue.close();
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
        let queue = Arc::new(GopFrameQueue::new(DECODE_QUEUE_CAPACITY));
        let shared = Arc::new(WatchedTrackShared {
            track_id,
            frame_slot: frame_slot.clone(),
            queue: Arc::clone(&queue),
            latest_gop_id: AtomicU64::new(NO_GOP_RECEIVED),
            stop_flag: AtomicBool::new(false),
            frames_decoded: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            keyframes_received: AtomicU64::new(0),
            recovery_requests: AtomicU64::new(0),
            queue_avg_us: AtomicU32::new(0),
            decode_avg_us: AtomicU32::new(0),
            jitter_us: AtomicU32::new(0),
            sender_worst_gap_us: AtomicU32::new(0),
            largest_frame: AtomicU64::new(0),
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
                run_video_decode_loop(queue, dec_shared, prefer_hardware);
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

    /// Removes `track_id` from the watched map and returns its handle so callers on async
    /// executors can call [`WatchedTrackHandle::stop`] inside `spawn_blocking`.
    pub(crate) fn take_track(&mut self, track_id: u32) -> Option<WatchedTrackHandle> {
        if let Ok(mut guard) = self.watched_map.write() {
            guard.remove(&track_id);
        }
        self.handles.remove(&track_id)
    }

    /// Stops decoding `track_id` and frees its decoder worker thread.
    pub fn unwatch_track(&mut self, track_id: u32) {
        if let Some(handle) = self.take_track(track_id) {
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
                track
                    .bytes_received
                    .fetch_add(payload.len() as u64, Ordering::Relaxed);
                if frame_header.flags.contains(VideoFrameFlags::KEYFRAME) {
                    track.keyframes_received.fetch_add(1, Ordering::Relaxed);
                }
                let unit = IncomingVideoUnit {
                    gop_header: header,
                    frame_header,
                    payload,
                    received_at: Instant::now(),
                };
                match track.queue.push(unit) {
                    QueuePushResult::Pushed { evicted } => {
                        if evicted > 0 {
                            track
                                .frames_dropped
                                .fetch_add(evicted as u64, Ordering::Relaxed);
                        }
                    }
                    QueuePushResult::Full => {
                        track.frames_dropped.fetch_add(1, Ordering::Relaxed);
                        track.request_recovery_pli();
                        break;
                    }
                    QueuePushResult::Closed => break,
                }
            }
            Ok(None) => break,
            Err(e) => {
                // A newer GOP superseding this one needs no keyframe: it starts with one.
                tokio::time::sleep(SUPERSEDED_GOP_GRACE).await;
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
    queue: Arc<GopFrameQueue>,
    shared: Arc<WatchedTrackShared>,
    prefer_hardware: bool,
) {
    let mut decoder: Option<Box<dyn VideoDecoder>> = None;
    let mut synced_gop_id: Option<u32> = None;
    let mut decoded_out: Vec<VideoFrame> = Vec::with_capacity(2);
    let mut jitter = ArrivalJitter::default();
    let mut sender_gaps = WorstGap::default();
    let mut largest = RecentLargest::default();

    while !shared.stop_flag.load(Ordering::Acquire) {
        let unit = match queue.recv_timeout(Duration::from_millis(25)) {
            Ok(u) => u,
            Err(QueueRecvError::Timeout) => continue,
            Err(QueueRecvError::Closed) => break,
        };

        let gop_hdr = unit.gop_header;
        let frame_hdr = unit.frame_header;

        if !shared.is_current_gop(gop_hdr.gop_id) {
            shared.frames_dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let arrival_us = u64::try_from(
            unit.received_at
                .saturating_duration_since(shared.started_at)
                .as_micros(),
        )
        .unwrap_or(u64::MAX);
        store_us(
            &shared.jitter_us,
            jitter.record(arrival_us, frame_hdr.pts_us),
        );
        if let Some(worst) = sender_gaps.record(frame_hdr.pts_us) {
            store_us(&shared.sender_worst_gap_us, worst);
        }

        let is_keyframe = frame_hdr.flags.contains(VideoFrameFlags::KEYFRAME);
        let size = FrameSize {
            bytes: u32::try_from(unit.payload.len()).unwrap_or(u32::MAX),
            keyframe: is_keyframe,
        };
        shared.largest_frame.store(
            largest.record(arrival_us, size).to_bits(),
            Ordering::Relaxed,
        );
        let gop_w = u32::from(gop_hdr.width);
        let gop_h = u32::from(gop_hdr.height);

        if is_keyframe {
            let needs_open = decoder
                .as_ref()
                .is_none_or(|dec| dec.codec() != gop_hdr.codec);
            if needs_open {
                // Closed first: some GPUs can't decode every combination of codecs at once.
                decoder = None;
                match open_decoder(gop_hdr.codec, prefer_hardware) {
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
        let decode_start = Instant::now();
        update_average_us(
            &shared.queue_avg_us,
            decode_start.saturating_duration_since(unit.received_at),
        );
        let decoded = dec.decode(&unit.payload, frame_hdr.pts_us, &mut decoded_out);
        update_average_us(&shared.decode_avg_us, decode_start.elapsed());
        match decoded {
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
                // Another decoder may take over after an error.
                if let Ok(mut meta) = shared.meta.write() {
                    meta.1 = dec.backend_label();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use entmoot_proto::media::VideoGopFlags;

    use super::*;

    fn unit(gop_id: u32, frame_idx: u16, keyframe: bool) -> IncomingVideoUnit {
        IncomingVideoUnit {
            gop_header: VideoGopHeader {
                codec: VideoCodecId::H264,
                layer_id: 0,
                flags: VideoGopFlags::EMPTY,
                track_id: 1,
                gop_id,
                width: 64,
                height: 64,
                fps_num: 30,
            },
            frame_header: VideoFrameHeader {
                frame_idx,
                flags: if keyframe {
                    VideoFrameFlags::KEYFRAME
                } else {
                    VideoFrameFlags::EMPTY
                },
                pts_us: u64::from(frame_idx) * 33_333,
                payload_len: 0,
            },
            payload: Bytes::new(),
            received_at: Instant::now(),
        }
    }

    #[test]
    fn newer_gop_keyframe_evicts_stale_frames_from_full_queue() {
        let queue = GopFrameQueue::new(3);
        assert_eq!(
            queue.push(unit(1, 0, true)),
            QueuePushResult::Pushed { evicted: 0 }
        );
        assert_eq!(
            queue.push(unit(1, 1, false)),
            QueuePushResult::Pushed { evicted: 0 }
        );
        assert_eq!(
            queue.push(unit(1, 2, false)),
            QueuePushResult::Pushed { evicted: 0 }
        );

        // Same-GOP overflow drops instead of evicting existing frames.
        assert_eq!(queue.push(unit(1, 3, false)), QueuePushResult::Full);

        // A newer GOP evicts all stale frames so its keyframe is accepted.
        assert_eq!(
            queue.push(unit(2, 0, true)),
            QueuePushResult::Pushed { evicted: 3 }
        );
        let received = queue.recv_timeout(Duration::from_millis(50)).unwrap();
        assert_eq!(received.gop_header.gop_id, 2);
        assert_eq!(received.frame_header.frame_idx, 0);
    }

    #[test]
    fn gop_queue_handles_wraparound_and_close_wakeup() {
        let queue = Arc::new(GopFrameQueue::new(2));
        assert_eq!(
            queue.push(unit(u32::MAX, 0, true)),
            QueuePushResult::Pushed { evicted: 0 }
        );
        assert_eq!(
            queue.push(unit(u32::MAX, 1, false)),
            QueuePushResult::Pushed { evicted: 0 }
        );
        assert_eq!(
            queue.push(unit(0, 0, true)),
            QueuePushResult::Pushed { evicted: 2 }
        );
        let received = queue.recv_timeout(Duration::from_millis(50)).unwrap();
        assert_eq!(received.gop_header.gop_id, 0);

        let closer = Arc::clone(&queue);
        let handle = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            closer.close();
        });
        assert_eq!(
            queue.recv_timeout(Duration::from_secs(2)).err(),
            Some(QueueRecvError::Closed)
        );
        assert_eq!(queue.push(unit(1, 0, true)), QueuePushResult::Closed);
        handle.join().unwrap();
    }

    #[test]
    fn try_advance_gop_rejects_stale_and_duplicate_ids() {
        let (pli_tx, _pli_rx) = tokio_mpsc::unbounded_channel();
        let shared = WatchedTrackShared {
            track_id: 1,
            frame_slot: VideoFrameSlot::new(),
            queue: Arc::new(GopFrameQueue::new(4)),
            latest_gop_id: AtomicU64::new(NO_GOP_RECEIVED),
            stop_flag: AtomicBool::new(false),
            frames_decoded: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            bytes_received: AtomicU64::new(0),
            keyframes_received: AtomicU64::new(0),
            recovery_requests: AtomicU64::new(0),
            queue_avg_us: AtomicU32::new(0),
            decode_avg_us: AtomicU32::new(0),
            jitter_us: AtomicU32::new(0),
            sender_worst_gap_us: AtomicU32::new(0),
            largest_frame: AtomicU64::new(0),
            last_pli_ms: AtomicU64::new(0),
            started_at: Instant::now(),
            pli_tx,
            meta: RwLock::new((None, String::new(), 0, 0)),
        };
        assert!(shared.try_advance_gop(10));
        assert!(!shared.try_advance_gop(10));
        assert!(!shared.try_advance_gop(9));
        assert!(shared.try_advance_gop(11));
        assert!(!shared.try_advance_gop(u32::MAX));
        shared
            .latest_gop_id
            .store(u64::from(u32::MAX - 1), Ordering::Release);
        assert!(shared.try_advance_gop(0));
    }
}
