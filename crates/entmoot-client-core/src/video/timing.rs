//! Frame timing measurements for the stats popovers: running averages of stage times, the worst
//! gap between frames per second, and network arrival jitter.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// How long each [`WorstGap`] window lasts, in µs.
const GAP_WINDOW_US: u64 = 1_000_000;

/// How long each [`RecentLargest`] window lasts, in µs: long enough that the two windows it
/// keeps always hold a keyframe at the default 2 s keyframe interval.
const LARGEST_WINDOW_US: u64 = 5_000_000;

/// Folds `sample` into the running average in `avg_us` (about the last 16 frames). Only one
/// thread writes it.
pub(super) fn update_average_us(avg_us: &AtomicU32, sample: Duration) {
    let sample = u32::try_from(sample.as_micros()).unwrap_or(u32::MAX);
    let old = avg_us.load(Ordering::Relaxed);
    let new = if old == 0 {
        sample
    } else {
        old - old / 16 + sample / 16
    };
    avg_us.store(new, Ordering::Relaxed);
}

/// Reads a µs value written by [`update_average_us`] (or any µs atomic) as milliseconds.
pub(super) fn average_ms(avg_us: &AtomicU32) -> f32 {
    avg_us.load(Ordering::Relaxed) as f32 / 1000.0
}

/// The largest gap between consecutive frames within each window of about a second, on any
/// microsecond clock. A frame rate can average 60 fps while frames come in clumps; the worst gap
/// shows the stalls.
#[derive(Debug, Default)]
pub(crate) struct WorstGap {
    last_us: Option<u64>,
    window_start_us: u64,
    window_worst_us: u64,
}

impl WorstGap {
    /// Records a frame at `at_us`. Returns the worst gap of the window this frame closed, if it
    /// closed one. A clock that goes backwards (a restarted source) starts over.
    pub(crate) fn record(&mut self, at_us: u64) -> Option<Duration> {
        let last = self.last_us.replace(at_us);
        let Some(last) = last.filter(|&last| at_us >= last) else {
            self.window_start_us = at_us;
            self.window_worst_us = 0;
            return None;
        };
        self.window_worst_us = self.window_worst_us.max(at_us - last);
        if at_us - self.window_start_us < GAP_WINDOW_US {
            return None;
        }
        self.window_start_us = at_us;
        Some(Duration::from_micros(std::mem::take(
            &mut self.window_worst_us,
        )))
    }
}

/// RFC 3550 interarrival jitter: how far the spacing of frames' arrivals strays from the spacing
/// of their capture timestamps, smoothed over about 16 frames. Steady delivery keeps it near zero
/// whatever the frame rate; frames held up and then delivered in a burst raise it.
#[derive(Debug, Default)]
pub(crate) struct ArrivalJitter {
    /// Arrival time and capture timestamp of the previous frame, in µs.
    last: Option<(u64, u64)>,
    jitter_us: f64,
}

impl ArrivalJitter {
    /// Records a frame that arrived at `arrival_us` (local clock) with capture timestamp
    /// `pts_us` (the sender's clock), and returns the updated jitter.
    pub(crate) fn record(&mut self, arrival_us: u64, pts_us: u64) -> Duration {
        if let Some((last_arrival, last_pts)) = self.last.replace((arrival_us, pts_us))
            && pts_us >= last_pts
            && arrival_us >= last_arrival
        {
            let arrival_gap = (arrival_us - last_arrival) as f64;
            let capture_gap = (pts_us - last_pts) as f64;
            let deviation = (arrival_gap - capture_gap).abs();
            self.jitter_us += (deviation - self.jitter_us) / 16.0;
        }
        Duration::from_secs_f64(self.jitter_us / 1_000_000.0)
    }
}

/// An encoded frame's size, and whether it was a keyframe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct FrameSize {
    pub(crate) bytes: u32,
    pub(crate) keyframe: bool,
}

impl FrameSize {
    /// Packs the size into one `u64`, to share it through an atomic.
    pub(crate) fn to_bits(self) -> u64 {
        u64::from(self.bytes) | (u64::from(self.keyframe) << 32)
    }

    /// Unpacks a size packed by [`Self::to_bits`].
    pub(crate) fn from_bits(bits: u64) -> Self {
        Self {
            bytes: bits as u32,
            keyframe: (bits >> 32) & 1 == 1,
        }
    }
}

/// The largest frame over the last 5 to 10 seconds. It keeps the previous window too, so a
/// keyframe, which comes only every few seconds, doesn't vanish whenever a window starts.
#[derive(Debug, Default)]
pub(crate) struct RecentLargest {
    window_start_us: Option<u64>,
    current: FrameSize,
    previous: FrameSize,
}

impl RecentLargest {
    /// Records a frame of `size` at `at_us` on a monotonic µs clock, and returns the largest
    /// frame of the current and previous windows.
    pub(crate) fn record(&mut self, at_us: u64, size: FrameSize) -> FrameSize {
        let start = *self.window_start_us.get_or_insert(at_us);
        let elapsed = at_us.saturating_sub(start);
        if elapsed >= LARGEST_WINDOW_US {
            // After a pause of two windows or more, the last window isn't recent either.
            self.previous = if elapsed >= 2 * LARGEST_WINDOW_US {
                FrameSize::default()
            } else {
                self.current
            };
            self.current = FrameSize::default();
            self.window_start_us = Some(at_us);
        }
        if size.bytes > self.current.bytes {
            self.current = size;
        }
        if self.previous.bytes > self.current.bytes {
            self.previous
        } else {
            self.current
        }
    }
}

/// Stores `value` in `atomic` as whole microseconds, saturating.
pub(super) fn store_us(atomic: &AtomicU32, value: Duration) {
    atomic.store(
        u32::try_from(value.as_micros()).unwrap_or(u32::MAX),
        Ordering::Relaxed,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worst_gap_reports_the_largest_gap_once_per_window() {
        let mut gaps = WorstGap::default();
        assert_eq!(gaps.record(0), None);
        // 60 fps with one 50 ms stall, through the end of the first second.
        let mut at = 0;
        let mut closed = None;
        for i in 1..=60 {
            at += if i == 30 { 50_000 } else { 16_667 };
            if let Some(worst) = gaps.record(at) {
                closed = Some((i, worst));
            }
        }
        let (frame, worst) = closed.expect("a full second of frames closes a window");
        assert!(frame >= 58, "closed after about a second, at frame {frame}");
        assert_eq!(worst, Duration::from_micros(50_000));

        // The next window starts over without the stall.
        let mut next = None;
        for _ in 0..61 {
            at += 16_667;
            next = next.or(gaps.record(at));
        }
        assert_eq!(next, Some(Duration::from_micros(16_667)));
    }

    #[test]
    fn worst_gap_starts_over_when_the_clock_goes_back() {
        let mut gaps = WorstGap::default();
        gaps.record(5_000_000);
        gaps.record(5_400_000);
        assert_eq!(gaps.record(1_000), None);
        assert_eq!(gaps.record(1_001_000), Some(Duration::from_secs(1)));
    }

    #[test]
    fn jitter_stays_low_for_steady_frames_and_rises_for_bursts() {
        let mut steady = ArrivalJitter::default();
        let mut bursty = ArrivalJitter::default();
        let (mut steady_jitter, mut bursty_jitter) = (Duration::ZERO, Duration::ZERO);
        for i in 0..120u64 {
            let pts = 1_000_000 + i * 16_667;
            // A constant network delay doesn't count as jitter.
            steady_jitter = steady.record(pts + 40_000, pts);
            // Frames held back and delivered in pairs, 33 ms apart.
            let arrival = 5_000 + (i / 2) * 33_334 + (i % 2) * 100;
            bursty_jitter = bursty.record(arrival, pts);
        }
        assert_eq!(steady_jitter, Duration::ZERO);
        assert!(
            bursty_jitter > Duration::from_millis(10),
            "bursty jitter {bursty_jitter:?}"
        );
    }

    #[test]
    fn largest_frame_outlives_one_window_but_not_two() {
        let key = FrameSize {
            bytes: 180_000,
            keyframe: true,
        };
        let small = |bytes| FrameSize {
            bytes,
            keyframe: false,
        };
        let mut largest = RecentLargest::default();
        assert_eq!(largest.record(0, key), key);
        assert_eq!(largest.record(1_000_000, small(12_000)), key);
        // A new window keeps the keyframe from the last one.
        assert_eq!(largest.record(5_000_000, small(10_000)), key);
        assert_eq!(largest.record(6_000_000, small(40_000)), key);
        // The window after that no longer has it.
        assert_eq!(largest.record(10_000_000, small(11_000)), small(40_000));
        // A pause of two windows forgets everything before it.
        assert_eq!(largest.record(30_000_000, small(9_000)), small(9_000));
    }

    #[test]
    fn frame_sizes_round_trip_through_bits() {
        for size in [
            FrameSize::default(),
            FrameSize {
                bytes: u32::MAX,
                keyframe: true,
            },
            FrameSize {
                bytes: 12_345,
                keyframe: false,
            },
        ] {
            assert_eq!(FrameSize::from_bits(size.to_bits()), size);
        }
    }

    #[test]
    fn averages_settle_on_the_samples() {
        let avg = AtomicU32::new(0);
        update_average_us(&avg, Duration::from_millis(4));
        assert_eq!(average_ms(&avg), 4.0);
        for _ in 0..200 {
            update_average_us(&avg, Duration::from_millis(2));
        }
        assert!((average_ms(&avg) - 2.0).abs() < 0.05);
    }
}
