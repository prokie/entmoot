//! Keeps a call's microphone and speakers working when devices come and go.
//!
//! The [`DeviceSupervisor`] reopens a stream that ended (device unplugged, audio server
//! restarted). If the chosen device can't be opened, it uses the system default until the chosen
//! one is back. It also follows default-device changes that the backend doesn't follow by
//! itself (WASAPI; PipeWire moves streams on its own).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use entmoot_audio::{AudioBackend, AudioDeviceKind, AudioIoError, StreamConfig};
use tracing::{debug, info, warn};

use super::{RxCommand, SharedVoiceState, TxCommand};

/// How often the streams are checked.
const CHECK_INTERVAL: Duration = Duration::from_millis(250);
/// How often the default devices are looked up, which is a system call on Windows.
const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(1);
/// How long to wait after a failed reopen, and between tries of the chosen device after falling
/// back to the default one.
const RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Watches the call's audio streams from its own thread and hands replacements to the TX and RX
/// threads, which install them and clear the `*_lost` flags.
pub(super) struct DeviceSupervisor {
    backend: Arc<dyn AudioBackend>,
    shared: Arc<SharedVoiceState>,
    tx_cmd: mpsc::Sender<TxCommand>,
    rx_cmd: mpsc::Sender<RxCommand>,
    capture: DeviceSlot,
    playback: DeviceSlot,
    next_default_check: Instant,
}

impl DeviceSupervisor {
    /// `capture` and `playback` are the configs the current streams were opened with.
    pub(super) fn new(
        backend: Arc<dyn AudioBackend>,
        shared: Arc<SharedVoiceState>,
        tx_cmd: mpsc::Sender<TxCommand>,
        rx_cmd: mpsc::Sender<RxCommand>,
        capture: StreamConfig,
        playback: StreamConfig,
    ) -> Self {
        let now = Instant::now();
        Self {
            capture: DeviceSlot::new(AudioDeviceKind::Input, capture, &*backend, now),
            playback: DeviceSlot::new(AudioDeviceKind::Output, playback, &*backend, now),
            backend,
            shared,
            tx_cmd,
            rx_cmd,
            next_default_check: now + DEFAULT_CHECK_INTERVAL,
        }
    }

    /// Checks the streams until the engine stops; the engine unparks the thread to stop it.
    pub(super) fn run(mut self) {
        while !self.shared.stop_flag.load(Ordering::Relaxed) {
            self.tick(Instant::now());
            thread::park_timeout(CHECK_INTERVAL);
        }
    }

    fn tick(&mut self, now: Instant) {
        let check_default = now >= self.next_default_check;
        if check_default {
            self.next_default_check = now + DEFAULT_CHECK_INTERVAL;
        }
        let backend = &*self.backend;

        let lost = &self.shared.capture_lost;
        if let Some(stream) = self.capture.poll(now, lost, check_default, backend, |cfg| {
            backend.open_capture(cfg)
        }) {
            if let Ok(mut telemetry) = self.shared.capture_telemetry.write() {
                *telemetry = Arc::clone(stream.telemetry());
            }
            let _ = self.tx_cmd.send(TxCommand::ReplaceCapture(stream));
        }

        let lost = &self.shared.playback_lost;
        if let Some(stream) = self
            .playback
            .poll(now, lost, check_default, backend, |cfg| {
                backend.open_playback(cfg)
            })
        {
            if let Ok(mut telemetry) = self.shared.playback_telemetry.write() {
                *telemetry = Arc::clone(stream.telemetry());
            }
            let _ = self.rx_cmd.send(RxCommand::ReplacePlayback(stream));
        }
    }
}

/// Recovery state of the microphone or the speakers.
struct DeviceSlot {
    kind: AudioDeviceKind,
    /// Config with the chosen device (`device_id: None` for the system default).
    config: StreamConfig,
    /// The default device's ID when the current stream was opened on it, as far as the backend
    /// reports it.
    opened_default: Option<String>,
    /// Whether the stream runs on the default device because the chosen one didn't open.
    on_fallback: bool,
    /// No reopen is tried before this.
    next_attempt: Instant,
    /// Whether the current outage was logged, so it is logged once.
    outage_logged: bool,
}

impl DeviceSlot {
    fn new(
        kind: AudioDeviceKind,
        config: StreamConfig,
        backend: &dyn AudioBackend,
        now: Instant,
    ) -> Self {
        let opened_default = match config.device_id {
            None => backend.default_device_id(kind),
            Some(_) => None,
        };
        Self {
            kind,
            config,
            opened_default,
            on_fallback: false,
            next_attempt: now,
            outage_logged: false,
        }
    }

    /// "microphone" or "speakers", for logs.
    fn noun(&self) -> &'static str {
        match self.kind {
            AudioDeviceKind::Input => "microphone",
            AudioDeviceKind::Output => "speakers",
        }
    }

    /// Returns a newly opened stream when the current one should be replaced: it ended, the
    /// default device it follows changed, or the chosen device is back after a fallback.
    fn poll<S>(
        &mut self,
        now: Instant,
        lost: &AtomicBool,
        check_default: bool,
        backend: &dyn AudioBackend,
        open: impl Fn(StreamConfig) -> Result<S, AudioIoError>,
    ) -> Option<S> {
        let lost = lost.load(Ordering::Relaxed);
        if lost && !self.outage_logged {
            self.outage_logged = true;
            warn!(
                device = self.noun(),
                "audio device stream ended; reopening it"
            );
        }
        let follows_default = self.config.device_id.is_none() || self.on_fallback;
        let default_changed = check_default
            && follows_default
            && backend
                .default_device_id(self.kind)
                .is_some_and(|id| self.opened_default.as_ref() != Some(&id));

        if (lost || default_changed) && now >= self.next_attempt {
            self.next_attempt = now + RETRY_INTERVAL;
            return self.reopen(lost, backend, &open);
        }
        if self.on_fallback && now >= self.next_attempt {
            self.next_attempt = now + RETRY_INTERVAL;
            let stream = open(self.config.clone()).ok()?;
            info!(
                device = self.noun(),
                "chosen audio device is back; switched to it"
            );
            self.on_fallback = false;
            self.opened_default = None;
            return Some(stream);
        }
        None
    }

    /// Opens the chosen device, or the default one if that fails.
    fn reopen<S>(
        &mut self,
        lost: bool,
        backend: &dyn AudioBackend,
        open: &impl Fn(StreamConfig) -> Result<S, AudioIoError>,
    ) -> Option<S> {
        let result = open(self.config.clone()).map(|s| (s, false)).or_else(|e| {
            if self.config.device_id.is_none() {
                return Err(e);
            }
            let default = StreamConfig {
                device_id: None,
                ..self.config.clone()
            };
            open(default).map(|s| (s, true))
        });
        match result {
            Ok((stream, on_fallback)) => {
                let reason = if lost {
                    "stream ended"
                } else {
                    "default changed"
                };
                if on_fallback {
                    info!(
                        device = self.noun(),
                        reason, "reopened audio device on the system default"
                    );
                } else {
                    info!(device = self.noun(), reason, "reopened audio device");
                }
                self.on_fallback = on_fallback;
                self.opened_default = if on_fallback || self.config.device_id.is_none() {
                    backend.default_device_id(self.kind)
                } else {
                    None
                };
                self.outage_logged = false;
                Some(stream)
            }
            Err(e) if lost => {
                debug!(device = self.noun(), error = %e, "audio device did not reopen; retrying");
                None
            }
            Err(e) => {
                warn!(device = self.noun(), error = %e, "could not switch to the new default audio device");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::sync::Mutex;

    use entmoot_audio::{CaptureStream, PlaybackStream, StopHandle, StreamTelemetry};

    use super::*;

    struct NoopStop;
    impl StopHandle for NoopStop {}

    /// A backend whose devices can be unplugged and whose default device can change.
    #[derive(Default)]
    struct FakeBackend {
        /// IDs of the devices that are plugged in. The default device always opens.
        present: Mutex<Vec<String>>,
        default: Mutex<Option<String>>,
        /// Fails every open, like an audio server that is down.
        down: AtomicBool,
        /// Successful opens, by device ID.
        opened: Mutex<Vec<Option<String>>>,
        /// The other ends of opened streams, kept so the streams stay connected.
        ends: Mutex<Vec<Box<dyn Any + Send>>>,
    }

    impl FakeBackend {
        fn check(&self, cfg: &StreamConfig) -> Result<(), AudioIoError> {
            let unplugged = cfg
                .device_id
                .as_ref()
                .is_some_and(|id| !self.present.lock().unwrap().contains(id));
            if self.down.load(Ordering::Relaxed) || unplugged {
                return Err(AudioIoError::Backend("no such device".into()));
            }
            self.opened.lock().unwrap().push(cfg.device_id.clone());
            Ok(())
        }
    }

    impl AudioBackend for FakeBackend {
        fn open_capture(&self, cfg: StreamConfig) -> Result<CaptureStream, AudioIoError> {
            self.check(&cfg)?;
            let (tx, rx) = rtrb::RingBuffer::new(16);
            self.ends.lock().unwrap().push(Box::new(tx));
            let telemetry = Arc::new(StreamTelemetry::default());
            Ok(CaptureStream::new(
                rx,
                cfg.channels,
                telemetry,
                Box::new(NoopStop),
            ))
        }

        fn open_playback(&self, cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError> {
            self.check(&cfg)?;
            let (tx, rx) = rtrb::RingBuffer::new(16);
            self.ends.lock().unwrap().push(Box::new(rx));
            let telemetry = Arc::new(StreamTelemetry::default());
            Ok(PlaybackStream::new(
                tx,
                cfg.channels,
                telemetry,
                Box::new(NoopStop),
            ))
        }

        fn default_device_id(&self, _kind: AudioDeviceKind) -> Option<String> {
            self.default.lock().unwrap().clone()
        }
    }

    struct Harness {
        backend: Arc<FakeBackend>,
        shared: Arc<SharedVoiceState>,
        supervisor: DeviceSupervisor,
        tx_rx: mpsc::Receiver<TxCommand>,
        rx_rx: mpsc::Receiver<RxCommand>,
        t0: Instant,
    }

    impl Harness {
        fn new(mic: Option<&str>, speakers: Option<&str>, backend: FakeBackend) -> Self {
            let backend = Arc::new(backend);
            let telemetry = Arc::new(StreamTelemetry::default());
            let shared = Arc::new(SharedVoiceState::new(
                false,
                false,
                entmoot_audio::AudioTrackCodecInfo {
                    codec: entmoot_proto::media::AudioCodecId::Opus,
                    bandwidth: entmoot_audio::OpusBandwidth::Fullband,
                    channels: 2,
                    frame_duration_us: 10_000,
                    opus_mode: None,
                    target_bitrate_kbps: Some(192),
                    inband_fec: Some(true),
                    dtx: Some(true),
                },
                Arc::clone(&telemetry),
                telemetry,
            ));
            let (tx_cmd, tx_rx) = mpsc::channel();
            let (rx_cmd, rx_rx) = mpsc::channel();
            let config = |device: Option<&str>| StreamConfig {
                device_id: device.map(str::to_string),
                ..StreamConfig::new("test", 2)
            };
            let supervisor = DeviceSupervisor::new(
                backend.clone(),
                Arc::clone(&shared),
                tx_cmd,
                rx_cmd,
                config(mic),
                config(speakers),
            );
            Self {
                backend,
                shared,
                supervisor,
                tx_rx,
                rx_rx,
                t0: Instant::now(),
            }
        }

        fn tick(&mut self, ms: u64) {
            self.supervisor.tick(self.t0 + Duration::from_millis(ms));
        }

        /// Takes a replacement microphone stream, installing it like the TX thread does.
        fn took_new_mic(&self) -> bool {
            match self.tx_rx.try_recv() {
                Ok(TxCommand::ReplaceCapture(_)) => {
                    self.shared.capture_lost.store(false, Ordering::Relaxed);
                    true
                }
                _ => false,
            }
        }

        fn took_new_speakers(&self) -> bool {
            match self.rx_rx.try_recv() {
                Ok(RxCommand::ReplacePlayback(_)) => {
                    self.shared.playback_lost.store(false, Ordering::Relaxed);
                    true
                }
                _ => false,
            }
        }

        fn last_open(&self) -> Option<String> {
            self.backend
                .opened
                .lock()
                .unwrap()
                .last()
                .cloned()
                .flatten()
        }
    }

    fn with_devices(ids: &[&str]) -> FakeBackend {
        FakeBackend {
            present: Mutex::new(ids.iter().map(|s| s.to_string()).collect()),
            ..FakeBackend::default()
        }
    }

    #[test]
    fn healthy_streams_are_left_alone() {
        let mut h = Harness::new(Some("headset"), None, with_devices(&["headset"]));
        for ms in [0, 250, 1_000, 5_000] {
            h.tick(ms);
        }
        assert!(!h.took_new_mic() && !h.took_new_speakers());
        assert!(h.backend.opened.lock().unwrap().is_empty());
    }

    #[test]
    fn reopens_an_ended_stream_on_the_chosen_device() {
        let mut h = Harness::new(
            Some("headset"),
            Some("dac"),
            with_devices(&["headset", "dac"]),
        );
        h.shared.capture_lost.store(true, Ordering::Relaxed);
        h.tick(0);
        assert!(h.took_new_mic());
        assert_eq!(h.last_open().as_deref(), Some("headset"));

        h.shared.playback_lost.store(true, Ordering::Relaxed);
        h.tick(250);
        assert!(h.took_new_speakers());
        assert_eq!(h.last_open().as_deref(), Some("dac"));
    }

    #[test]
    fn falls_back_to_the_default_device_and_returns_to_the_chosen_one() {
        let mut h = Harness::new(Some("headset"), None, with_devices(&[]));
        h.shared.capture_lost.store(true, Ordering::Relaxed);
        h.tick(0);
        assert!(h.took_new_mic(), "the default device takes over");
        assert_eq!(h.last_open(), None);

        h.tick(1_000);
        assert!(!h.took_new_mic(), "the chosen device is retried every 2 s");
        h.tick(2_000);
        assert!(!h.took_new_mic(), "it is still unplugged");

        h.backend.present.lock().unwrap().push("headset".into());
        h.tick(4_000);
        assert!(h.took_new_mic());
        assert_eq!(h.last_open().as_deref(), Some("headset"));
        h.tick(10_000);
        assert!(!h.took_new_mic(), "back on the chosen device for good");
    }

    #[test]
    fn retries_while_no_device_opens() {
        let backend = FakeBackend::default();
        backend.down.store(true, Ordering::Relaxed);
        let mut h = Harness::new(None, None, backend);
        h.shared.playback_lost.store(true, Ordering::Relaxed);
        h.tick(0);
        h.tick(1_000);
        assert!(!h.took_new_speakers());

        h.backend.down.store(false, Ordering::Relaxed);
        h.tick(1_500);
        assert!(!h.took_new_speakers(), "waits out the retry interval");
        h.tick(2_000);
        assert!(h.took_new_speakers());
        assert!(!h.shared.playback_lost.load(Ordering::Relaxed));
    }

    #[test]
    fn follows_the_default_device_only_when_no_device_was_chosen() {
        let backend = with_devices(&["usb-mic"]);
        *backend.default.lock().unwrap() = Some("speakers-a".into());
        let mut h = Harness::new(Some("usb-mic"), None, backend);
        h.tick(1_000);
        assert!(!h.took_new_speakers() && !h.took_new_mic());

        *h.backend.default.lock().unwrap() = Some("speakers-b".into());
        h.tick(1_500);
        assert!(
            !h.took_new_speakers(),
            "the default is looked up once a second"
        );
        h.tick(2_000);
        assert!(h.took_new_speakers(), "speakers follow the new default");
        assert!(!h.took_new_mic(), "the chosen microphone stays");
        h.tick(3_000);
        assert!(!h.took_new_speakers(), "only once per change");
    }
}
