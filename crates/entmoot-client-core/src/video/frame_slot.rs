//! Latest-frame handoff from video decode (or preview) threads to the UI renderer.

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use entmoot_video::VideoFrame;

use super::timing::WorstGap;

/// Decoded NV12 video frame snapshot shared between the viewer decode thread and the UI GPU shader.
#[derive(Clone)]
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

impl fmt::Debug for DecodedVideoFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let bytes: usize = self.frame.planes.iter().map(Vec::len).sum();
        f.debug_struct("DecodedVideoFrame")
            .field("generation", &self.generation)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("pts_us", &self.pts_us)
            .field("format", &self.frame.format)
            .field("planes", &self.frame.planes.len())
            .field("bytes", &bytes)
            .finish()
    }
}

#[derive(Default)]
struct VideoFrameSlotInner {
    frame: RwLock<Option<Arc<DecodedVideoFrame>>>,
    generation: AtomicU64,
    last_shown_gen: AtomicU64,
    reads: AtomicU64,
    shown: Mutex<ShownFrames>,
}

/// Thread-safe latest-frame slot handed to the UI layer (`entmoot-app`) when watching a stream.
///
/// Decoded NV12 frames are published directly by the viewer decode thread without copying raw
/// pixel planes through Elm message channels; the `wgpu` shader widget polls [`Self::generation`]
/// and reads [`Self::latest`] on redraw.
#[derive(Clone, Default)]
pub struct VideoFrameSlot {
    inner: Arc<VideoFrameSlotInner>,
}

impl fmt::Debug for VideoFrameSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VideoFrameSlot")
            .field("generation", &self.inner.generation.load(Ordering::Acquire))
            .field("reads", &self.inner.reads.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// What the renderer has drawn from a [`VideoFrameSlot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ShownFrameStats {
    /// Frames drawn at least once.
    pub(crate) frames: u64,
    /// Largest gap between drawn frames over the last second of frames; `None` until a second
    /// has passed.
    pub(crate) worst_gap: Option<Duration>,
}

/// Running record of the frames the renderer has drawn.
#[derive(Debug, Default)]
struct ShownFrames {
    /// Generation of the newest frame drawn.
    generation: u64,
    stats: ShownFrameStats,
    /// When the first frame was drawn: the clock `gaps` measures on.
    epoch: Option<Instant>,
    gaps: WorstGap,
}

impl ShownFrames {
    /// Notes that the renderer read frame `generation` at `now`; only its first read counts.
    fn record(&mut self, generation: u64, now: Instant) {
        if generation <= self.generation {
            return;
        }
        self.generation = generation;
        self.stats.frames += 1;
        let epoch = *self.epoch.get_or_insert(now);
        let at_us = u64::try_from(now.duration_since(epoch).as_micros()).unwrap_or(u64::MAX);
        if let Some(worst) = self.gaps.record(at_us) {
            self.stats.worst_gap = Some(worst);
        }
    }
}

impl VideoFrameSlot {
    /// Creates an empty [`VideoFrameSlot`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes a newly decoded NV12 frame and returns its new generation number.
    pub(crate) fn publish(&self, frame: VideoFrame) -> u64 {
        let (next_gen, displaced) = match self.inner.frame.write() {
            Ok(mut guard) => {
                let next_gen = guard.as_ref().map_or(1, |f| f.generation + 1);
                let wrapped = Arc::new(DecodedVideoFrame {
                    generation: next_gen,
                    width: frame.width,
                    height: frame.height,
                    pts_us: frame.pts_us,
                    frame,
                });
                let displaced = guard.replace(wrapped);
                (next_gen, displaced)
            }
            Err(_) => return self.inner.generation.load(Ordering::Acquire),
        };
        drop(displaced);
        // Publish `generation` only after the frame is visible in `inner.frame`.
        self.inner.generation.fetch_max(next_gen, Ordering::Release);
        next_gen
    }

    /// Returns the most recently decoded frame (cheap `Arc::clone`), or `None` before the first IDR.
    ///
    /// The renderer calls this on every redraw, so the first read of each frame counts it as
    /// shown in the stream's telemetry. A frame replaced before any read was never on screen.
    pub fn latest(&self) -> Option<Arc<DecodedVideoFrame>> {
        self.inner.reads.fetch_add(1, Ordering::Relaxed);
        let frame = self.inner.frame.read().ok().and_then(|g| g.clone())?;
        if frame.generation > self.inner.last_shown_gen.load(Ordering::Acquire)
            && let Ok(mut shown) = self.inner.shown.lock()
        {
            shown.record(frame.generation, Instant::now());
            self.inner
                .last_shown_gen
                .fetch_max(frame.generation, Ordering::Release);
        }
        Some(frame)
    }

    /// How many frames the renderer has drawn, and the worst gap between them lately.
    pub(crate) fn shown_stats(&self) -> ShownFrameStats {
        self.inner
            .shown
            .lock()
            .map(|shown| shown.stats)
            .unwrap_or_default()
    }

    /// Number of [`Self::latest`] calls so far. A producer can skip work while this stops
    /// changing, because nothing is displaying the slot.
    pub(crate) fn read_count(&self) -> u64 {
        self.inner.reads.load(Ordering::Relaxed)
    }

    /// Lock-free generation counter incremented on every newly decoded frame.
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn frames_count_as_shown_once_and_only_if_read() {
        let slot = VideoFrameSlot::new();
        slot.publish(VideoFrame::new_nv12(64, 32, 0));
        slot.latest();
        slot.latest();
        assert_eq!(
            slot.shown_stats().frames,
            1,
            "a frame read twice is shown once"
        );

        // Two frames published between reads: the first is replaced unseen.
        slot.publish(VideoFrame::new_nv12(64, 32, 1));
        slot.publish(VideoFrame::new_nv12(64, 32, 2));
        slot.latest();
        assert_eq!(slot.shown_stats().frames, 2);
    }

    #[test]
    fn shown_frames_report_the_worst_gap_each_second() {
        let t0 = Instant::now();
        let mut shown = ShownFrames::default();
        let mut at = t0;
        for generation in 1..=62 {
            at += if generation == 20 {
                Duration::from_millis(100)
            } else {
                Duration::from_millis(16)
            };
            shown.record(generation, at);
        }
        assert_eq!(shown.stats.frames, 62);
        assert_eq!(shown.stats.worst_gap, Some(Duration::from_millis(100)));

        // A frame read again doesn't count.
        shown.record(62, at + Duration::from_secs(5));
        assert_eq!(shown.stats.frames, 62);
    }

    #[test]
    fn observed_generation_never_precedes_latest_frame() {
        let slot = VideoFrameSlot::new();
        let writer_slot = slot.clone();
        let writer = std::thread::spawn(move || {
            for i in 1..=2_000u64 {
                writer_slot.publish(VideoFrame::new_nv12(32, 32, i));
            }
        });

        loop {
            let observed = slot.generation();
            if observed > 0 {
                let latest = slot
                    .latest()
                    .expect("frame must be visible once generation is published");
                assert!(
                    latest.generation >= observed,
                    "observed generation {observed}, but latest() returned {}",
                    latest.generation
                );
            }
            if observed >= 2_000 {
                break;
            }
        }

        writer.join().unwrap();
    }
}
