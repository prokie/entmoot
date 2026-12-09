//! Local microphone loopback tester exercising the exact sender DSP, VAD/PTT gate, and
//! 48 kHz Opus encode -> decode chain so users hear what their friends will hear.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use thiserror::Error;
use tracing::{info, warn};

use crate::codec::{
    AudioError, AudioProfile, FrameDurationMode, MAX_OPUS_PACKET_BYTES, OpusVoiceDecoder,
    OpusVoiceEncoder,
};
use crate::dsp::{VoiceDspChain, VoiceDspConfig};
use crate::io::{AudioBackend, AudioIoError, StreamConfig};
use crate::vad::{InputMode, VoiceActivityGate};

/// Errors returned while starting a [`LocalMicTest`].
#[derive(Debug, Error)]
pub enum MicTestError {
    /// Failed to initialize Opus codec or DSP pipeline.
    #[error("audio codec/DSP error: {0}")]
    Codec(#[from] AudioError),
    /// Failed to open OS capture or playback stream.
    #[error("audio I/O error: {0}")]
    Io(#[from] AudioIoError),
    /// Failed to spawn loopback worker thread.
    #[error("thread spawn error: {0}")]
    ThreadSpawn(#[from] std::io::Error),
}

/// Live meter snapshot produced by [`LocalMicTestHandle::snapshot`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MicTestSnapshot {
    /// Instantaneous post-DSP linear RMS amplitude (`0.0..=1.0+`).
    pub rms_level: f32,
    /// Instantaneous post-DSP level in dBFS (`-120.0..=0.0+`).
    pub dbfs: f32,
    /// True if the active VAD/PTT gate is open and passing audio through Opus loopback.
    pub gate_open: bool,
}

enum MicTestCommand {
    DspConfig(VoiceDspConfig),
    InputMode(InputMode),
    BitrateKbps(u32),
}

struct SharedMicTestState {
    stop_flag: AtomicBool,
    ptt_pressed: AtomicBool,
    snapshot: RwLock<MicTestSnapshot>,
}

/// Cloneable control & telemetry handle for a running [`LocalMicTest`].
#[derive(Clone)]
pub struct LocalMicTestHandle {
    shared: Arc<SharedMicTestState>,
    cmd_tx: mpsc::Sender<MicTestCommand>,
}

impl LocalMicTestHandle {
    /// Updates live DSP toggles (noise suppression mode, AEC3, AGC2, HPF) while testing.
    pub fn set_dsp_config(&self, cfg: VoiceDspConfig) {
        let _ = self.cmd_tx.send(MicTestCommand::DspConfig(cfg));
    }

    /// Updates live VAD threshold or switches between VAD / Push-to-Talk / Open Mic.
    pub fn set_input_mode(&self, mode: InputMode) {
        let _ = self.cmd_tx.send(MicTestCommand::InputMode(mode));
    }

    /// Updates live Opus bitrate while testing.
    pub fn set_bitrate_kbps(&self, kbps: u32) {
        let _ = self.cmd_tx.send(MicTestCommand::BitrateKbps(kbps));
    }

    /// Updates Push-to-Talk key state for testing PTT in Settings.
    pub fn set_ptt_pressed(&self, pressed: bool) {
        self.shared.ptt_pressed.store(pressed, Ordering::Relaxed);
    }

    /// Reads the latest post-DSP mic level and gate state.
    pub fn snapshot(&self) -> MicTestSnapshot {
        self.shared.snapshot.read().map(|g| *g).unwrap_or_default()
    }
}

/// Active local microphone loopback test; dropping cleanly stops the thread and closes streams.
pub struct LocalMicTest {
    handle: LocalMicTestHandle,
    thread: Option<JoinHandle<()>>,
}

impl LocalMicTest {
    /// Starts a live mic -> DSP -> Gate -> 48 kHz Opus encode -> Opus decode -> speaker loopback.
    pub fn start(
        backend: &dyn AudioBackend,
        capture_device_id: Option<String>,
        playback_device_id: Option<String>,
        profile: AudioProfile,
        dsp_config: VoiceDspConfig,
        input_mode: InputMode,
    ) -> Result<Self, MicTestError> {
        let frame_mode = FrameDurationMode::Ms20;

        let mut cap_cfg = StreamConfig::new("Entmoot Mic Test Capture", profile.channels() as u16);
        cap_cfg.device_id = capture_device_id;
        let mut play_cfg = StreamConfig::new("Entmoot Mic Test Playback", 2);
        play_cfg.device_id = playback_device_id;

        let mut capture = backend.open_capture(cap_cfg)?;
        let mut playback = backend.open_playback(play_cfg)?;
        let mut encoder = OpusVoiceEncoder::new(1, profile, frame_mode)?;
        let mut decoder = OpusVoiceDecoder::new(frame_mode)?;
        let mut dsp = VoiceDspChain::new(profile.channels(), dsp_config)?;
        let mut gate = VoiceActivityGate::new(input_mode);

        let shared = Arc::new(SharedMicTestState {
            stop_flag: AtomicBool::new(false),
            ptt_pressed: AtomicBool::new(false),
            snapshot: RwLock::new(MicTestSnapshot::default()),
        });
        let (cmd_tx, cmd_rx) = mpsc::channel::<MicTestCommand>();
        let worker_shared = Arc::clone(&shared);

        let thread = thread::Builder::new()
            .name("entmoot-mic-test".to_string())
            .spawn(move || {
                let mut mic_pcm = vec![0.0f32; encoder.expected_pcm_len()];
                let mut opus_buf = [0u8; MAX_OPUS_PACKET_BYTES];
                let mut decoded_stereo = vec![0.0f32; decoder.expected_stereo_pcm_len()];
                let silence = vec![0.0f32; decoder.expected_stereo_pcm_len()];

                while !worker_shared.stop_flag.load(Ordering::Relaxed) {
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            MicTestCommand::DspConfig(cfg) => dsp.update_config(cfg),
                            MicTestCommand::InputMode(mode) => gate.set_mode(mode),
                            MicTestCommand::BitrateKbps(kbps) => {
                                let _ = encoder.set_bitrate_kbps(kbps);
                            }
                        }
                    }

                    if !capture.try_read_frame(&mut mic_pcm) {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }

                    // A silent far end, as in a call where nobody else talks. The loopback
                    // playback is the user's own voice, so as AEC3's reference it would make
                    // their next words look like echo and get suppressed.
                    dsp.feed_render_reference(&silence);
                    if let Err(e) = dsp.process_capture_in_place(&mut mic_pcm) {
                        warn!(error = %e, "mic test DSP failed");
                    }

                    let ptt = worker_shared.ptt_pressed.load(Ordering::Relaxed);
                    let decision = gate.process(&mic_pcm, ptt);

                    if let Ok(mut guard) = worker_shared.snapshot.write() {
                        *guard = MicTestSnapshot {
                            rms_level: decision.rms_level,
                            dbfs: decision.dbfs,
                            gate_open: decision.should_transmit,
                        };
                    }

                    if decision.should_transmit {
                        match encoder.encode_frame(&mic_pcm, &mut opus_buf) {
                            Ok(info) => {
                                if decoder
                                    .decode(&opus_buf[..info.payload_len], &mut decoded_stereo)
                                    .is_ok()
                                {
                                    playback.write_samples(&decoded_stereo);
                                }
                            }
                            Err(e) => warn!(error = %e, "mic test Opus encode failed"),
                        }
                    } else {
                        playback.write_samples(&silence);
                    }
                }
            })?;

        info!("started local microphone loopback test");

        Ok(Self {
            handle: LocalMicTestHandle { shared, cmd_tx },
            thread: Some(thread),
        })
    }

    /// Returns a cloneable control & telemetry handle for this test session.
    pub fn handle(&self) -> LocalMicTestHandle {
        self.handle.clone()
    }

    /// Stops the local loopback test and releases audio streams.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.handle.shared.stop_flag.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        info!("stopped local microphone loopback test");
    }
}

impl Drop for LocalMicTest {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::Mutex;
    use std::time::Instant;

    use crate::codec::SAMPLE_RATE;
    use crate::io::{CaptureStream, PlaybackStream, StopHandle, StreamTelemetry};

    use super::*;

    struct NoopStop;
    impl StopHandle for NoopStop {}

    struct MockBackend {
        cap: Mutex<Option<rtrb::Consumer<f32>>>,
        play: Mutex<Option<rtrb::Producer<f32>>>,
    }

    impl AudioBackend for MockBackend {
        fn open_capture(&self, cfg: StreamConfig) -> Result<CaptureStream, AudioIoError> {
            Ok(CaptureStream::new(
                self.cap.lock().unwrap().take().unwrap(),
                cfg.channels,
                Arc::new(StreamTelemetry::default()),
                Box::new(NoopStop),
            ))
        }

        fn open_playback(&self, cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError> {
            Ok(PlaybackStream::new(
                self.play.lock().unwrap().take().unwrap(),
                cfg.channels,
                Arc::new(StreamTelemetry::default()),
                Box::new(NoopStop),
            ))
        }
    }

    #[test]
    fn local_mic_test_loops_opus_encoded_audio_back_to_playback() {
        let (mut mic_tx, cap_rx) = rtrb::RingBuffer::<f32>::new(960 * 2 * 16);
        let (play_tx, mut spk_rx) = rtrb::RingBuffer::<f32>::new(960 * 2 * 16);
        let backend = MockBackend {
            cap: Mutex::new(Some(cap_rx)),
            play: Mutex::new(Some(play_tx)),
        };

        let test = LocalMicTest::start(
            &backend,
            None,
            None,
            AudioProfile::DEFAULT_VOICE_STEREO,
            VoiceDspConfig::BYPASS,
            InputMode::OpenMic,
        )
        .unwrap();
        let handle = test.handle();

        // Push 6 stereo 440 Hz sine frames into mic.
        for f in 0..6 {
            for i in 0..960 {
                let t = (f * 960 + i) as f32 / SAMPLE_RATE as f32;
                let s = (TAU * 440.0 * t).sin() * 0.5;
                mic_tx.push(s).unwrap();
                mic_tx.push(-s).unwrap();
            }
        }

        let deadline = Instant::now() + Duration::from_secs(2);
        while spk_rx.slots() < 960 * 2 * 5 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for mic test loopback"
            );
            thread::sleep(Duration::from_millis(5));
        }

        let mut samples = Vec::new();
        while let Ok(s) = spk_rx.pop() {
            samples.push(s);
        }
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        assert!(
            rms > 0.2,
            "loopback should deliver decoded audio (rms={rms})"
        );
        assert!(handle.snapshot().gate_open);

        test.stop();
    }

    /// Runs `seconds` of a voice-like stereo signal through a mic test with `dsp_config` and
    /// returns what it played back.
    fn loop_voice_through_mic_test(dsp_config: VoiceDspConfig, seconds: usize) -> Vec<f32> {
        let len = SAMPLE_RATE as usize * 2 * seconds;
        let (mut mic_tx, cap_rx) = rtrb::RingBuffer::<f32>::new(len);
        let (play_tx, mut spk_rx) = rtrb::RingBuffer::<f32>::new(len);
        let backend = MockBackend {
            cap: Mutex::new(Some(cap_rx)),
            play: Mutex::new(Some(play_tx)),
        };

        // A vowel on a gliding pitch in four-syllables-a-second bursts.
        let mut phase = 0.0f32;
        for n in 0..len / 2 {
            let t = n as f32 / SAMPLE_RATE as f32;
            phase += TAU * (140.0 + 20.0 * (TAU * 0.7 * t).sin()) / SAMPLE_RATE as f32;
            let vowel: f32 = (1..=8).map(|k| (k as f32 * phase).sin() / k as f32).sum();
            let s = 0.15 * vowel * (TAU * 2.0 * t).sin().abs();
            mic_tx.push(s).unwrap();
            mic_tx.push(s).unwrap();
        }

        let test = LocalMicTest::start(
            &backend,
            None,
            None,
            AudioProfile::DEFAULT_VOICE_STEREO,
            dsp_config,
            InputMode::OpenMic,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while spk_rx.slots() < len {
            assert!(Instant::now() < deadline, "timed out waiting for loopback");
            thread::sleep(Duration::from_millis(5));
        }
        test.stop();

        let mut samples = Vec::with_capacity(len);
        while let Ok(s) = spk_rx.pop() {
            samples.push(s);
        }
        samples
    }

    #[test]
    fn echo_cancellation_does_not_suppress_the_users_own_voice() {
        let frame_rms =
            |frame: &[f32]| (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
        let config = VoiceDspConfig {
            high_pass_filter: true,
            ..VoiceDspConfig::BYPASS
        };
        let plain = loop_voice_through_mic_test(config, 4);
        let cancelled = loop_voice_through_mic_test(
            VoiceDspConfig {
                echo_cancellation: true,
                ..config
            },
            4,
        );

        // Skip the first second, while AEC3 settles; compare 20 ms frames that carry voice.
        let worst_db = plain
            .as_chunks::<1920>()
            .0
            .iter()
            .zip(cancelled.as_chunks::<1920>().0)
            .skip(50)
            .filter(|(plain, _)| frame_rms(*plain) > 0.03)
            .map(|(plain, cancelled)| 20.0 * (frame_rms(cancelled) / frame_rms(plain)).log10())
            .fold(f32::INFINITY, f32::min);
        assert!(
            worst_db > -6.0,
            "AEC3 cut a voiced frame by {:.1} dB",
            -worst_db
        );
    }
}
