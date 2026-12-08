//! Latest-frame handoff from video decode (or preview) threads to the UI renderer.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use entmoot_video::VideoFrame;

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
}
