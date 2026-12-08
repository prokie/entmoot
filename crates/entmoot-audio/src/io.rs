//! OS-agnostic lock-free audio I/O abstraction built on `rtrb` SPSC ring buffers.
//!
//! Real-time OS audio callbacks push/pop `f32` PCM samples exclusively through wait-free
//! single-producer single-consumer ring buffers — zero heap allocations and zero mutexes
//! on the audio callback thread.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use thiserror::Error;

/// Reserved [`AudioAppSource::id`] capturing the system desktop playback mix, excluding Entmoot's
/// own voice playback.
///
/// Only offered on Windows (WASAPI process-tree loopback exclusion). Linux refuses it until
/// Entmoot's playback can be excluded from the PipeWire mix.
pub const SYSTEM_AUDIO_SOURCE_ID: &str = "__system_audio__";

/// Metadata describing a running application or system loopback target for stream audio capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioAppSource {
    /// Backend-specific identifier passed to [`AudioBackend::open_app_audio_capture`]:
    /// - [`SYSTEM_AUDIO_SOURCE_ID`] for system/desktop audio (Windows only)
    /// - PipeWire `object.serial` (or `node.name`) on Linux
    /// - `"pid:<u32>"` on Windows WASAPI Process Loopback
    pub id: String,
    /// Human-readable label shown in the Stream Audio picker (e.g. `"System Audio"`, `"Firefox"`).
    pub name: String,
    /// Optional OS process ID associated with this application audio stream.
    pub process_id: Option<u32>,
}

/// Direction of an enumerated OS audio device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AudioDeviceKind {
    /// Microphone / audio input source.
    Input,
    /// Speaker / headphones audio output sink.
    Output,
}

/// Metadata describing an available OS audio input or output device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceInfo {
    /// Stable OS identifier passed via [`StreamConfig::device_id`] (`node.name` on PipeWire,
    /// endpoint GUID on WASAPI).
    pub id: String,
    /// Human-readable device label for Settings dropdowns.
    pub name: String,
    /// Input or output direction.
    pub kind: AudioDeviceKind,
}

/// Default lock-free ring buffer depth in frames per channel (`4800` = 100 ms at 48 kHz).
pub const DEFAULT_RING_CAPACITY_FRAMES: usize = 4_800;

/// Errors returned while opening or configuring an OS audio capture/playback stream.
#[derive(Debug, Error)]
pub enum AudioIoError {
    /// Requested channel count is unsupported (must be `1` or `2`).
    #[error("unsupported channel count {0}: expected 1 (mono) or 2 (stereo)")]
    UnsupportedChannels(u16),
    /// Operating system audio backend failed to initialize or open the stream.
    #[error("audio backend error: {0}")]
    Backend(String),
    /// Current target OS does not have a native audio backend implemented.
    #[error("no native audio backend is available on this platform")]
    UnsupportedPlatform,
}

/// Configuration for opening a 48 kHz `f32` audio capture or playback stream.
#[derive(Debug, Clone)]
pub struct StreamConfig {
    /// Human-readable stream name shown in OS audio mixers (e.g. `"Entmoot Voice"`).
    pub stream_name: String,
    /// Interleaved channel count (`1` = mono, `2` = stereo).
    pub channels: u16,
    /// Optional OS device/node identifier (`None` opens the system default device).
    pub device_id: Option<String>,
    /// SPSC ring buffer capacity in frames per channel.
    pub ring_capacity_frames: usize,
}

impl StreamConfig {
    /// Creates a standard capture or playback config using the system default device.
    pub fn new(stream_name: impl Into<String>, channels: u16) -> Self {
        Self {
            stream_name: stream_name.into(),
            channels,
            device_id: None,
            ring_capacity_frames: DEFAULT_RING_CAPACITY_FRAMES,
        }
    }

    /// Validates stream configuration before opening a backend stream.
    pub fn validate(&self) -> Result<(), AudioIoError> {
        if self.channels != 1 && self.channels != 2 {
            return Err(AudioIoError::UnsupportedChannels(self.channels));
        }
        Ok(())
    }

    /// Total interleaved `f32` ring buffer capacity in samples.
    pub fn ring_capacity_samples(&self) -> usize {
        self.ring_capacity_frames.max(960) * usize::from(self.channels)
    }
}

/// Lock-free atomic telemetry updated on the real-time OS audio thread.
#[derive(Debug, Default)]
pub struct StreamTelemetry {
    /// Number of audio callback invocations that encountered a ring-buffer overrun or underrun.
    pub xruns: AtomicU64,
}

impl StreamTelemetry {
    /// Records an overrun (capture) or underrun (playback) without blocking.
    #[inline]
    pub fn record_xrun(&self) {
        self.xruns.fetch_add(1, Ordering::Relaxed);
    }

    /// Reads the cumulative xrun count.
    #[inline]
    pub fn xruns(&self) -> u64 {
        self.xruns.load(Ordering::Relaxed)
    }
}

/// Internal lifecycle hook that stops the OS audio thread when dropped.
pub trait StopHandle: Send {}

/// Active 48 kHz `f32` audio capture stream backed by a wait-free SPSC ring buffer.
///
/// Dropping [`CaptureStream`] cleanly stops the OS capture thread.
pub struct CaptureStream {
    consumer: rtrb::Consumer<f32>,
    channels: u16,
    telemetry: Arc<StreamTelemetry>,
    _stop: Box<dyn StopHandle>,
}

impl CaptureStream {
    /// Constructs a [`CaptureStream`] from its ring buffer consumer, telemetry, and stop guard.
    pub fn new(
        consumer: rtrb::Consumer<f32>,
        channels: u16,
        telemetry: Arc<StreamTelemetry>,
        stop: Box<dyn StopHandle>,
    ) -> Self {
        Self {
            consumer,
            channels,
            telemetry,
            _stop: stop,
        }
    }

    /// Interleaved channel count (`1` or `2`).
    pub const fn channels(&self) -> u16 {
        self.channels
    }

    /// Number of interleaved `f32` samples currently buffered and ready to read.
    pub fn available_samples(&self) -> usize {
        self.consumer.slots()
    }

    /// Reads exactly `dst.len()` interleaved `f32` samples if available, returning `false`
    /// without consuming partial samples if fewer than `dst.len()` are ready.
    pub fn try_read_frame(&mut self, dst: &mut [f32]) -> bool {
        if self.consumer.slots() < dst.len() {
            return false;
        }
        let Ok(chunk) = self.consumer.read_chunk(dst.len()) else {
            return false;
        };
        let (first, second) = chunk.as_slices();
        let n1 = first.len();
        dst[..n1].copy_from_slice(first);
        if !second.is_empty() {
            dst[n1..].copy_from_slice(second);
        }
        chunk.commit_all();
        true
    }

    /// Returns shared lock-free xrun telemetry for this stream.
    pub fn telemetry(&self) -> &Arc<StreamTelemetry> {
        &self.telemetry
    }

    /// Whether the OS stream has ended on its own (device unplugged, audio server restarted), so
    /// no more samples will arrive. Reopen it to recover.
    pub fn is_disconnected(&self) -> bool {
        self.consumer.is_abandoned()
    }
}

/// Active 48 kHz `f32` audio playback stream backed by a wait-free SPSC ring buffer.
///
/// Dropping [`PlaybackStream`] cleanly stops the OS playback thread.
pub struct PlaybackStream {
    producer: rtrb::Producer<f32>,
    channels: u16,
    telemetry: Arc<StreamTelemetry>,
    _stop: Box<dyn StopHandle>,
}

impl PlaybackStream {
    /// Constructs a [`PlaybackStream`] from its ring buffer producer, telemetry, and stop guard.
    pub fn new(
        producer: rtrb::Producer<f32>,
        channels: u16,
        telemetry: Arc<StreamTelemetry>,
        stop: Box<dyn StopHandle>,
    ) -> Self {
        Self {
            producer,
            channels,
            telemetry,
            _stop: stop,
        }
    }

    /// Interleaved channel count (`1` or `2`).
    pub const fn channels(&self) -> u16 {
        self.channels
    }

    /// Free sample slots available in the playback ring buffer.
    pub fn free_samples(&self) -> usize {
        self.producer.slots()
    }

    /// Total interleaved `f32` capacity of the playback ring buffer.
    pub fn capacity_samples(&self) -> usize {
        self.producer.buffer().capacity()
    }

    /// Approximate number of interleaved `f32` samples currently queued for hardware playback.
    pub fn queued_samples(&self) -> usize {
        self.capacity_samples().saturating_sub(self.free_samples())
    }

    /// Writes as many interleaved `f32` samples from `src` as fit without blocking, returning
    /// the number of samples written.
    pub fn write_samples(&mut self, src: &[f32]) -> usize {
        let count = src.len().min(self.producer.slots());
        if count == 0 {
            return 0;
        }
        let Ok(mut chunk) = self.producer.write_chunk_uninit(count) else {
            return 0;
        };
        let (first, second) = chunk.as_mut_slices();
        let n1 = first.len();
        for (dst, &val) in first.iter_mut().zip(&src[..n1]) {
            dst.write(val);
        }
        for (dst, &val) in second.iter_mut().zip(&src[n1..count]) {
            dst.write(val);
        }
        // SAFETY: Both `first` and `second` slices (total `count`) were completely initialized above.
        unsafe { chunk.commit_all() };
        count
    }

    /// Returns shared lock-free xrun telemetry for this stream.
    pub fn telemetry(&self) -> &Arc<StreamTelemetry> {
        &self.telemetry
    }

    /// Whether the OS stream has ended on its own (device unplugged, audio server restarted), so
    /// nothing written is played any more. Reopen it to recover.
    pub fn is_disconnected(&self) -> bool {
        self.producer.is_abandoned()
    }
}

/// Trait implemented by OS-native (PipeWire, WASAPI) and in-memory mock audio backends.
pub trait AudioBackend: Send + Sync {
    /// Enumerates currently available audio input and output devices.
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>, AudioIoError> {
        Ok(Vec::new())
    }
    /// Enumerates currently available application and system loopback audio sources for streaming.
    fn list_app_audio_sources(&self) -> Result<Vec<AudioAppSource>, AudioIoError> {
        Ok(Vec::new())
    }
    /// Opens a 48 kHz `f32` audio input (microphone) stream.
    fn open_capture(&self, cfg: StreamConfig) -> Result<CaptureStream, AudioIoError>;
    /// Opens a 48 kHz `f32` per-application or system loopback audio capture stream for streaming.
    fn open_app_audio_capture(
        &self,
        source_id: &str,
        cfg: StreamConfig,
    ) -> Result<CaptureStream, AudioIoError> {
        let _ = (source_id, cfg);
        Err(AudioIoError::UnsupportedPlatform)
    }
    /// Opens a 48 kHz `f32` audio output (speaker/headset) stream.
    fn open_playback(&self, cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError>;
    /// ID of the current default device of `kind`, for callers that reopen streams opened on the
    /// default device when it changes. `None` if the backend moves such streams to the new
    /// default by itself (PipeWire) or can't tell.
    fn default_device_id(&self, kind: AudioDeviceKind) -> Option<String> {
        let _ = kind;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoopStop;
    impl StopHandle for NoopStop {}

    #[test]
    fn ring_buffer_streams_transfer_exact_frames_lock_free() {
        let (mut tx, rx) = rtrb::RingBuffer::<f32>::new(16);
        let tel = Arc::new(StreamTelemetry::default());
        let mut capture = CaptureStream::new(rx, 1, Arc::clone(&tel), Box::new(NoopStop));

        let mut out = [0.0f32; 4];
        assert!(!capture.try_read_frame(&mut out));

        for v in [1.0, 2.0, 3.0, 4.0, 5.0] {
            tx.push(v).unwrap();
        }
        assert!(capture.try_read_frame(&mut out));
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(capture.available_samples(), 1);

        let (ptx, mut prx) = rtrb::RingBuffer::<f32>::new(8);
        let mut playback = PlaybackStream::new(ptx, 2, tel, Box::new(NoopStop));
        assert_eq!(playback.write_samples(&[0.25, -0.25, 0.5, -0.5]), 4);
        assert_eq!(prx.pop().unwrap(), 0.25);
        assert_eq!(prx.pop().unwrap(), -0.25);
        assert_eq!(prx.pop().unwrap(), 0.5);
        assert_eq!(prx.pop().unwrap(), -0.5);
    }

    #[test]
    fn streams_report_when_the_os_side_ended() {
        let (tx, rx) = rtrb::RingBuffer::<f32>::new(16);
        let tel = Arc::new(StreamTelemetry::default());
        let capture = CaptureStream::new(rx, 1, Arc::clone(&tel), Box::new(NoopStop));
        assert!(!capture.is_disconnected());
        drop(tx);
        assert!(capture.is_disconnected());

        let (ptx, prx) = rtrb::RingBuffer::<f32>::new(16);
        let playback = PlaybackStream::new(ptx, 2, tel, Box::new(NoopStop));
        assert!(!playback.is_disconnected());
        drop(prx);
        assert!(playback.is_disconnected());
    }

    #[test]
    fn stream_config_rejects_invalid_channel_counts() {
        assert!(StreamConfig::new("test", 0).validate().is_err());
        assert!(StreamConfig::new("test", 1).validate().is_ok());
        assert!(StreamConfig::new("test", 2).validate().is_ok());
        assert!(StreamConfig::new("test", 6).validate().is_err());
    }
}
