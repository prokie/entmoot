//! Per-second rates derived from the core's cumulative telemetry counters, for the stats lines.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// How long each rate is averaged over. Telemetry arrives at 20 Hz, which is too noisy to read.
const WINDOW: Duration = Duration::from_secs(1);

/// Cumulative counters the UI shows as rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Counter {
    /// QUIC packets sent to the server.
    PathSentPackets,
    /// Sent QUIC packets declared lost.
    PathLostPackets,
    /// Server-reported QUIC packets sent to this client on the primary connection.
    PathDownlinkSentPackets,
    /// Server-reported QUIC packets declared lost on the downlink.
    PathDownlinkLostPackets,
    /// UDP bytes sent to the server.
    PathTxBytes,
    /// UDP bytes received from the server.
    PathRxBytes,
    /// Encoded Opus payload bytes sent for our local voice track.
    VoiceTxBytes,
    /// Encoded Opus payload bytes received for a remote audio track.
    VoiceTrackBytes(u32),
    /// Video frames of our own share sent.
    PublishFrames,
    /// Video bytes of our own share sent.
    PublishBytes,
    /// Encoded Opus payload bytes sent for our own screen share's audio track.
    PublishAudioBytes,
    /// Frames our screen capture delivered.
    PublishCaptured,
    /// Video frames of our own webcam sent.
    WebcamFrames,
    /// Video bytes of our own webcam sent.
    WebcamBytes,
    /// Frames our webcam delivered.
    WebcamCaptured,
    /// Frames decoded for a watched video track.
    WatchFrames(u32),
    /// Frames of a watched video track drawn on screen.
    WatchShown(u32),
    /// Encoded bytes received for a watched video track.
    WatchBytes(u32),
    /// Frames dropped for a watched video track.
    WatchDropped(u32),
}

impl Counter {
    /// The counters kept for watched video track `track_id`.
    pub fn watching(track_id: u32) -> [Self; 4] {
        [
            Self::WatchFrames(track_id),
            Self::WatchShown(track_id),
            Self::WatchBytes(track_id),
            Self::WatchDropped(track_id),
        ]
    }
}

/// Turns cumulative counters into per-second rates, each averaged over about [`WINDOW`].
#[derive(Debug, Default)]
pub struct RateMeter {
    /// Start of each counter's current window and its value then.
    windows: HashMap<Counter, (Instant, u64)>,
    /// Rate over each counter's last complete window.
    rates: HashMap<Counter, f64>,
}

impl RateMeter {
    /// Records `value` of `counter` at `now`; its rate updates once a full window has passed.
    pub fn sample(&mut self, counter: Counter, value: u64, now: Instant) {
        let Some(&(start, start_value)) = self.windows.get(&counter) else {
            self.windows.insert(counter, (now, value));
            return;
        };
        let elapsed = now.saturating_duration_since(start);
        if elapsed < WINDOW {
            return;
        }
        if value >= start_value {
            let rate = (value - start_value) as f64 / elapsed.as_secs_f64();
            self.rates.insert(counter, rate);
        } else {
            // The counter went backwards, so its source restarted: no rate for this window.
            self.rates.remove(&counter);
        }
        self.windows.insert(counter, (now, value));
    }

    /// Per-second rate over the last complete window, or `None` before one has passed.
    pub fn rate(&self, counter: Counter) -> Option<f64> {
        self.rates.get(&counter).copied()
    }

    /// Forgets `counter`, e.g. when the stream it belongs to stops.
    pub fn forget(&mut self, counter: Counter) {
        self.windows.remove(&counter);
        self.rates.remove(&counter);
    }

    /// Forgets every counter, e.g. on leaving voice or disconnecting.
    pub fn clear(&mut self) {
        self.windows.clear();
        self.rates.clear();
    }
}

/// Formats a byte count as `850 B`, `4.2 KB`, `182 KB` or `1.4 MB`, in decimal units like the
/// bit rates.
pub fn format_bytes(bytes: f64) -> String {
    if bytes >= 1_000_000.0 {
        format!("{:.1} MB", bytes / 1_000_000.0)
    } else if bytes >= 10_000.0 {
        format!("{:.0} KB", bytes / 1_000.0)
    } else if bytes >= 1_000.0 {
        format!("{:.1} KB", bytes / 1_000.0)
    } else {
        format!("{bytes:.0} B")
    }
}

/// Formats a bit rate as `850 kbps` or `12.3 Mbps`.
pub fn format_bitrate(bits_per_sec: f64) -> String {
    if bits_per_sec >= 1_000_000.0 {
        format!("{:.1} Mbps", bits_per_sec / 1_000_000.0)
    } else {
        format!("{:.0} kbps", bits_per_sec / 1_000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_appears_after_a_full_window_and_restarts_on_reset() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut meter = RateMeter::default();

        meter.sample(Counter::PublishFrames, 100, ms(0));
        meter.sample(Counter::PublishFrames, 130, ms(500));
        assert_eq!(meter.rate(Counter::PublishFrames), None);

        meter.sample(Counter::PublishFrames, 160, ms(1_000));
        assert_eq!(meter.rate(Counter::PublishFrames), Some(60.0));

        // Mid-window samples keep the last complete rate.
        meter.sample(Counter::PublishFrames, 170, ms(1_200));
        assert_eq!(meter.rate(Counter::PublishFrames), Some(60.0));

        // A counter that went backwards restarted: no rate until the next full window.
        meter.sample(Counter::PublishFrames, 5, ms(2_000));
        assert_eq!(meter.rate(Counter::PublishFrames), None);
        meter.sample(Counter::PublishFrames, 35, ms(3_000));
        assert_eq!(meter.rate(Counter::PublishFrames), Some(30.0));

        meter.forget(Counter::PublishFrames);
        assert_eq!(meter.rate(Counter::PublishFrames), None);
    }

    #[test]
    fn counters_are_tracked_independently() {
        let t0 = Instant::now();
        let mut meter = RateMeter::default();
        meter.sample(Counter::WatchFrames(1), 0, t0);
        meter.sample(Counter::WatchFrames(2), 0, t0);
        let t1 = t0 + Duration::from_secs(2);
        meter.sample(Counter::WatchFrames(1), 120, t1);
        meter.sample(Counter::WatchFrames(2), 60, t1);
        assert_eq!(meter.rate(Counter::WatchFrames(1)), Some(60.0));
        assert_eq!(meter.rate(Counter::WatchFrames(2)), Some(30.0));
        meter.clear();
        assert_eq!(meter.rate(Counter::WatchFrames(1)), None);
    }

    #[test]
    fn formats_byte_counts() {
        assert_eq!(format_bytes(850.0), "850 B");
        assert_eq!(format_bytes(4_200.0), "4.2 KB");
        assert_eq!(format_bytes(182_400.0), "182 KB");
        assert_eq!(format_bytes(1_400_000.0), "1.4 MB");
    }

    #[test]
    fn formats_bitrates() {
        assert_eq!(format_bitrate(850_000.0), "850 kbps");
        assert_eq!(format_bitrate(12_340_000.0), "12.3 Mbps");
    }
}
