//! Synthesized UI & notification sound cues and an on-demand stereo playback engine.
//!
//! All cues are rendered natively at 48 kHz interleaved stereo `f32` PCM (matching
//! [`crate::SAMPLE_RATE`]) with smooth cosine attacks, warm harmonic overtones, and soft limiting
//! so they never clip or pop. [`SoundPlayer`] opens an OS playback stream on demand through
//! [`AudioBackend::open_playback`], mixes overlapping cues polyphonically, and closes the stream
//! automatically after a brief idle period so the audio device can sleep.

use std::collections::HashMap;
use std::f32::consts::TAU;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use crate::codec::SAMPLE_RATE;
use crate::io::{AudioBackend, DEFAULT_RING_CAPACITY_FRAMES, PlaybackStream, StreamConfig};
use crate::mixer::SoftLimiter;

/// Interleaved stereo samples in one 10 ms mix chunk (`480` frames × `2` channels).
const CHUNK_STEREO_SAMPLES: usize = (SAMPLE_RATE as usize / 100) * 2;
/// Brief silence lead-in (`10 ms`) written when opening a fresh OS stream so hardware wake-up
/// never clips the attack of the first cue.
const LEAD_IN_STEREO_SAMPLES: usize = CHUNK_STEREO_SAMPLES;
/// Target playback buffer fill (`30 ms`) while a stream is active.
const TARGET_QUEUED_SAMPLES: usize = CHUNK_STEREO_SAMPLES * 3;
/// How long an open sound stream stays warm after the last cue finishes before closing.
///
/// Long enough that the hardware buffer fully drains the cue tail and back-to-back cues play
/// without reopening, short enough to release OS audio / Bluetooth promptly.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Maximum number of simultaneously overlapping cues to mix at once.
const MAX_ACTIVE_VOICES: usize = 8;

/// Short local audio cues played for voice call and chat events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SoundEffect {
    /// Local user joined (or switched to) a voice channel.
    VoiceJoin,
    /// Local user left or lost connection to a voice channel.
    VoiceLeave,
    /// Another participant joined the local user's active voice channel.
    PeerJoin,
    /// Another participant left the local user's active voice channel.
    PeerLeave,
    /// Local microphone muted.
    Mute,
    /// Local microphone unmuted.
    Unmute,
    /// Local audio deafened.
    Deafen,
    /// Local audio undeafened.
    Undeafen,
    /// Local user sent a chat message.
    MessageSent,
    /// Another user posted a chat message.
    MessageReceived,
    /// Another user posted a chat message mentioning the local user.
    Mention,
    /// A screen share or webcam stream started in the active voice channel.
    StreamStart,
    /// A screen share or webcam stream stopped in the active voice channel.
    StreamStop,
}

impl SoundEffect {
    /// All defined sound effects (useful for diagnostics, previews, and tests).
    pub const ALL: [Self; 13] = [
        Self::VoiceJoin,
        Self::VoiceLeave,
        Self::PeerJoin,
        Self::PeerLeave,
        Self::Mute,
        Self::Unmute,
        Self::Deafen,
        Self::Undeafen,
        Self::MessageSent,
        Self::MessageReceived,
        Self::Mention,
        Self::StreamStart,
        Self::StreamStop,
    ];

    /// Synthesizes this cue as 48 kHz interleaved stereo `f32` PCM samples.
    pub fn render_stereo_pcm(self) -> Vec<f32> {
        let mut pcm = match self {
            Self::VoiceJoin => render_notes(&[
                Note::chime(0.0, 0.19, 587.33, 0.30, -0.10),  // D5
                Note::chime(0.075, 0.24, 880.00, 0.32, 0.10), // A5
            ]),
            Self::VoiceLeave => render_notes(&[
                Note::chime(0.0, 0.17, 659.25, 0.28, 0.10),    // E5
                Note::chime(0.080, 0.22, 440.00, 0.26, -0.10), // A4
            ]),
            Self::PeerJoin => render_notes(&[
                Note::chime(0.0, 0.12, 659.25, 0.20, -0.08),  // E5
                Note::chime(0.055, 0.16, 987.77, 0.22, 0.08), // B5
            ]),
            Self::PeerLeave => render_notes(&[
                Note::chime(0.0, 0.12, 783.99, 0.20, 0.08),    // G5
                Note::chime(0.055, 0.16, 523.25, 0.19, -0.08), // C5
            ]),
            Self::Mute => render_notes(&[Note::glide(0.0, 0.068, 520.0, 330.0, 0.22, 0.0)]),
            Self::Unmute => render_notes(&[Note::glide(0.0, 0.068, 350.0, 560.0, 0.22, 0.0)]),
            Self::Deafen => render_notes(&[
                Note::glide(0.0, 0.060, 540.0, 380.0, 0.22, 0.06),
                Note::glide(0.068, 0.075, 380.0, 250.0, 0.24, -0.06),
            ]),
            Self::Undeafen => render_notes(&[
                Note::glide(0.0, 0.060, 290.0, 440.0, 0.22, -0.06),
                Note::glide(0.068, 0.075, 440.0, 620.0, 0.24, 0.06),
            ]),
            Self::MessageSent => render_notes(&[Note::glide(0.0, 0.052, 430.0, 690.0, 0.16, 0.0)]),
            Self::MessageReceived => render_notes(&[
                Note::chime(0.0, 0.13, 659.25, 0.22, -0.08),  // E5
                Note::chime(0.068, 0.19, 880.00, 0.25, 0.08), // A5
            ]),
            // A higher rising fourth than the message cue, played twice, so it stands out.
            Self::Mention => render_notes(&[
                Note::chime(0.0, 0.11, 880.00, 0.22, -0.10),   // A5
                Note::chime(0.060, 0.13, 1174.66, 0.24, 0.10), // D6
                Note::chime(0.150, 0.11, 880.00, 0.20, -0.10), // A5
                Note::chime(0.210, 0.22, 1174.66, 0.26, 0.10), // D6
            ]),
            Self::StreamStart => render_notes(&[
                Note::chime(0.0, 0.14, 587.33, 0.20, -0.12),  // D5
                Note::chime(0.050, 0.15, 739.99, 0.21, 0.0),  // F#5
                Note::chime(0.100, 0.21, 880.00, 0.24, 0.12), // A5
            ]),
            Self::StreamStop => render_notes(&[
                Note::chime(0.0, 0.14, 739.99, 0.21, 0.08),    // F#5
                Note::chime(0.065, 0.19, 587.33, 0.20, -0.08), // D5
            ]),
        };

        SoftLimiter::default().process_in_place(&mut pcm);
        pcm
    }
}

/// Synthesis parameters for a single acoustic note or pitch-gliding blip.
struct Note {
    start_sec: f32,
    duration_sec: f32,
    freq_start_hz: f32,
    freq_end_hz: f32,
    amplitude: f32,
    /// Stereo pan in `-1.0..=1.0` (`-1.0` = left, `0.0` = center, `1.0` = right).
    pan: f32,
    /// Attack ramp duration in seconds.
    attack_sec: f32,
    /// Exponential decay rate (higher decays faster).
    decay_rate: f32,
    /// Whether to add gentle warm harmonic overtones (marimba/bell character).
    warm_harmonics: bool,
}

impl Note {
    const fn chime(
        start_sec: f32,
        duration_sec: f32,
        freq_hz: f32,
        amplitude: f32,
        pan: f32,
    ) -> Self {
        Self {
            start_sec,
            duration_sec,
            freq_start_hz: freq_hz,
            freq_end_hz: freq_hz,
            amplitude,
            pan,
            attack_sec: 0.006,
            decay_rate: 16.0,
            warm_harmonics: true,
        }
    }

    const fn glide(
        start_sec: f32,
        duration_sec: f32,
        freq_start_hz: f32,
        freq_end_hz: f32,
        amplitude: f32,
        pan: f32,
    ) -> Self {
        Self {
            start_sec,
            duration_sec,
            freq_start_hz,
            freq_end_hz,
            amplitude,
            pan,
            attack_sec: 0.004,
            decay_rate: 24.0,
            warm_harmonics: false,
        }
    }
}

/// Renders one or more overlapping [`Note`]s into a 48 kHz interleaved stereo `f32` buffer.
fn render_notes(notes: &[Note]) -> Vec<f32> {
    let sr = SAMPLE_RATE as f32;
    let total_sec = notes
        .iter()
        .map(|n| n.start_sec + n.duration_sec)
        .fold(0.0f32, f32::max);
    let total_frames = (total_sec * sr).ceil() as usize;
    let mut pcm = vec![0.0f32; total_frames * 2];

    for note in notes {
        let start_frame = (note.start_sec * sr).round() as usize;
        let len_frames = (note.duration_sec * sr).round() as usize;
        if len_frames == 0 {
            continue;
        }
        // Equal-power stereo panning.
        let pan_angle = (note.pan.clamp(-1.0, 1.0) + 1.0) * std::f32::consts::FRAC_PI_4;
        let gain_l = pan_angle.cos();
        let gain_r = pan_angle.sin();

        let tail_sec = (note.duration_sec * 0.25).min(0.020);
        let mut phase = 0.0f32;
        let mut phase_h2 = 0.0f32;
        let mut phase_h3 = 0.0f32;

        for i in 0..len_frames {
            let frame = start_frame + i;
            if frame >= total_frames {
                break;
            }
            let t = i as f32 / sr;
            let progress = i as f32 / len_frames as f32;

            // Smooth cosine attack and tail fade-out so waveforms always start/end at exact 0.0.
            let attack = if t < note.attack_sec {
                0.5 - 0.5 * (std::f32::consts::PI * (t / note.attack_sec)).cos()
            } else {
                1.0
            };
            let remaining = note.duration_sec - t;
            let release = if remaining < tail_sec {
                0.5 - 0.5 * (std::f32::consts::PI * (remaining / tail_sec).clamp(0.0, 1.0)).cos()
            } else {
                1.0
            };
            let env = attack * release * (-note.decay_rate * t).exp();

            // Exponential frequency interpolation sounds musically linear in pitch.
            let freq = if (note.freq_start_hz - note.freq_end_hz).abs() < 0.01 {
                note.freq_start_hz
            } else {
                note.freq_start_hz * (note.freq_end_hz / note.freq_start_hz).powf(progress)
            };

            let d_phase = TAU * freq / sr;
            phase = (phase + d_phase) % TAU;

            let sample = if note.warm_harmonics {
                // Higher overtones decay faster than the fundamental for a warm woody/bell tone.
                phase_h2 = (phase_h2 + d_phase * 2.0) % TAU;
                phase_h3 = (phase_h3 + d_phase * 3.0) % TAU;
                let h2_env = (-note.decay_rate * 2.0 * t).exp();
                let h3_env = (-note.decay_rate * 3.5 * t).exp();
                let raw =
                    phase.sin() + 0.22 * h2_env * phase_h2.sin() + 0.06 * h3_env * phase_h3.sin();
                raw * (1.0 / 1.28)
            } else {
                phase_h2 = (phase_h2 + d_phase * 2.0) % TAU;
                let h2_env = (-note.decay_rate * 1.8 * t).exp();
                (phase.sin() + 0.14 * h2_env * phase_h2.sin()) * (1.0 / 1.14)
            };

            let val = sample * env * note.amplitude;
            pcm[frame * 2] += val * gain_l;
            pcm[frame * 2 + 1] += val * gain_r;
        }
    }

    pcm
}

enum PlayerCmd {
    Play { effect: SoundEffect, volume: f32 },
    PlaySoundboard { samples: Arc<[f32]>, volume: f32 },
    StopSoundboard,
    SetDevice(Option<String>),
    Shutdown,
}

struct ActiveVoice {
    samples: Arc<[f32]>,
    cursor: usize,
    gain: f32,
    is_soundboard: bool,
}

/// On-demand polyphonic player for [`SoundEffect`] notification cues.
///
/// Spawns a single background worker thread that sleeps with zero CPU usage while idle, opens a
/// 48 kHz stereo [`PlaybackStream`] when a cue is played, mixes overlapping cues cleanly, and
/// closes the stream after a short idle timeout.
///
/// Dropping [`SoundPlayer`] stops the worker thread and closes any active playback stream.
pub struct SoundPlayer {
    cmd_tx: mpsc::Sender<PlayerCmd>,
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SoundPlayer {
    /// Creates a new [`SoundPlayer`] backed by `backend`, targeting `playback_device_id` (`None`
    /// = system default output device).
    pub fn new(backend: Arc<dyn AudioBackend>, playback_device_id: Option<String>) -> Self {
        Self::with_idle_timeout(backend, playback_device_id, DEFAULT_IDLE_TIMEOUT)
    }

    /// Creates a [`SoundPlayer`] with a custom stream idle timeout (primarily for tests).
    pub fn with_idle_timeout(
        backend: Arc<dyn AudioBackend>,
        playback_device_id: Option<String>,
        idle_timeout: Duration,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop_flag);

        let thread = thread::Builder::new()
            .name("entmoot-sounds".to_string())
            .spawn(move || {
                run_sound_worker(
                    backend,
                    playback_device_id,
                    idle_timeout,
                    cmd_rx,
                    worker_stop,
                );
            })
            .ok();

        if thread.is_none() {
            warn!("failed to spawn entmoot-sounds worker thread; notification sounds disabled");
        }

        Self {
            cmd_tx,
            stop_flag,
            thread,
        }
    }

    /// Plays `effect` at `volume` (`0.0..=1.0`, silently ignored when `<= 0.0`).
    ///
    /// Never blocks the caller.
    pub fn play(&self, effect: SoundEffect, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        if clamped <= 0.001 {
            return;
        }
        let _ = self.cmd_tx.send(PlayerCmd::Play {
            effect,
            volume: clamped,
        });
    }

    /// Plays a decoded 48 kHz interleaved stereo soundboard clip at `volume` (`0.0..=1.0`,
    /// silently ignored when empty or `<= 0.001`).
    ///
    /// Never blocks the caller.
    pub fn play_soundboard(&self, samples: Arc<[f32]>, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        if samples.is_empty() || clamped <= 0.001 {
            return;
        }
        let _ = self.cmd_tx.send(PlayerCmd::PlaySoundboard {
            samples,
            volume: clamped,
        });
    }

    /// Immediately silences all currently playing soundboard clips while leaving UI notification
    /// cues untouched.
    pub fn stop_soundboard(&self) {
        let _ = self.cmd_tx.send(PlayerCmd::StopSoundboard);
    }

    /// Updates the OS output device used for subsequent cues (`None` = system default).
    pub fn set_device(&self, device_id: Option<String>) {
        let _ = self.cmd_tx.send(PlayerCmd::SetDevice(device_id));
    }

    /// Stops the worker thread and closes any open OS playback stream.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(PlayerCmd::Shutdown);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SoundPlayer {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

struct SoundWorker {
    backend: Arc<dyn AudioBackend>,
    device_id: Option<String>,
    idle_timeout: Duration,
    cache: HashMap<SoundEffect, Arc<[f32]>>,
    stream: Option<PlaybackStream>,
    active: Vec<ActiveVoice>,
    limiter: SoftLimiter,
    mix_buf: Vec<f32>,
    idle_since: Option<Instant>,
}

impl SoundWorker {
    fn new(
        backend: Arc<dyn AudioBackend>,
        device_id: Option<String>,
        idle_timeout: Duration,
    ) -> Self {
        Self {
            backend,
            device_id,
            idle_timeout,
            cache: HashMap::new(),
            stream: None,
            active: Vec::new(),
            limiter: SoftLimiter::default(),
            mix_buf: vec![0.0f32; CHUNK_STEREO_SAMPLES],
            idle_since: None,
        }
    }

    fn clip(&mut self, effect: SoundEffect) -> Arc<[f32]> {
        Arc::clone(
            self.cache
                .entry(effect)
                .or_insert_with(|| Arc::from(effect.render_stereo_pcm())),
        )
    }

    fn open_stream(&mut self) -> bool {
        let mut cfg = StreamConfig {
            stream_name: "Entmoot Sounds".to_string(),
            channels: 2,
            device_id: self.device_id.clone(),
            ring_capacity_frames: DEFAULT_RING_CAPACITY_FRAMES,
        };
        let opened = match self.backend.open_playback(cfg.clone()) {
            Ok(stream) => Ok(stream),
            Err(err) if cfg.device_id.is_some() => {
                debug!(
                    device = cfg.device_id.as_deref().unwrap_or(""),
                    error = %err,
                    "preferred playback device unavailable for sound cue; falling back to default"
                );
                cfg.device_id = None;
                self.backend.open_playback(cfg)
            }
            Err(err) => Err(err),
        };
        match opened {
            Ok(mut playback) => {
                // Prime with a short silence pad so DAC wake-up doesn't clip the cue attack.
                let pad = [0.0f32; LEAD_IN_STEREO_SAMPLES];
                playback.write_samples(&pad);
                self.stream = Some(playback);
                self.idle_since = None;
                true
            }
            Err(err) => {
                debug!(error = %err, "could not open playback stream for notification sound");
                false
            }
        }
    }

    fn enqueue(&mut self, effect: SoundEffect, volume: f32) {
        let samples = self.clip(effect);
        self.enqueue_pcm(samples, volume, false);
    }

    fn enqueue_pcm(&mut self, samples: Arc<[f32]>, volume: f32, is_soundboard: bool) {
        if samples.is_empty() {
            return;
        }
        if self.stream.is_none() && !self.open_stream() {
            return;
        }
        if self.active.len() >= MAX_ACTIVE_VOICES {
            self.active.remove(0);
        }
        self.active.push(ActiveVoice {
            samples,
            cursor: 0,
            gain: volume,
            is_soundboard,
        });
        self.idle_since = None;
    }

    fn stop_soundboard(&mut self) {
        self.active.retain(|v| !v.is_soundboard);
    }

    fn set_device(&mut self, device_id: Option<String>) {
        if self.device_id == device_id {
            return;
        }
        self.device_id = device_id;
        // Close any warm stream so the next cue opens on the newly selected device.
        self.stream = None;
        self.active.clear();
        self.idle_since = None;
    }

    /// Mixes pending audio into the open playback stream, closing it once idle past
    /// `self.idle_timeout`.
    fn pump(&mut self) {
        let Some(playback) = self.stream.as_mut() else {
            return;
        };
        if playback.is_disconnected() {
            debug!("notification sound playback stream disconnected");
            self.stream = None;
            self.active.clear();
            self.idle_since = None;
            return;
        }

        let target_queued = TARGET_QUEUED_SAMPLES.min(playback.capacity_samples());
        while playback.queued_samples() < target_queued
            && playback.free_samples() >= CHUNK_STEREO_SAMPLES
        {
            self.mix_buf.fill(0.0);
            if !self.active.is_empty() {
                for voice in &mut self.active {
                    let remaining = voice.samples.len().saturating_sub(voice.cursor);
                    let n = remaining.min(CHUNK_STEREO_SAMPLES);
                    let src = &voice.samples[voice.cursor..voice.cursor + n];
                    for (dst, &s) in self.mix_buf[..n].iter_mut().zip(src) {
                        *dst += s * voice.gain;
                    }
                    voice.cursor += n;
                }
                self.active.retain(|v| v.cursor < v.samples.len());
                self.limiter.process_in_place(&mut self.mix_buf);
            }
            playback.write_samples(&self.mix_buf);
        }

        if self.active.is_empty() {
            let idle_start = *self.idle_since.get_or_insert_with(Instant::now);
            if idle_start.elapsed() >= self.idle_timeout {
                self.stream = None;
                self.idle_since = None;
            }
        }
    }
}

fn run_sound_worker(
    backend: Arc<dyn AudioBackend>,
    device_id: Option<String>,
    idle_timeout: Duration,
    cmd_rx: mpsc::Receiver<PlayerCmd>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut worker = SoundWorker::new(backend, device_id, idle_timeout);

    while !stop_flag.load(Ordering::Relaxed) {
        if worker.stream.is_none() {
            // Sleep with zero CPU usage until a cue arrives or shutdown is requested.
            match cmd_rx.recv() {
                Ok(PlayerCmd::Play { effect, volume }) => worker.enqueue(effect, volume),
                Ok(PlayerCmd::PlaySoundboard { samples, volume }) => {
                    worker.enqueue_pcm(samples, volume, true);
                }
                Ok(PlayerCmd::StopSoundboard) => worker.stop_soundboard(),
                Ok(PlayerCmd::SetDevice(dev)) => worker.set_device(dev),
                Ok(PlayerCmd::Shutdown) | Err(_) => break,
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                PlayerCmd::Play { effect, volume } => worker.enqueue(effect, volume),
                PlayerCmd::PlaySoundboard { samples, volume } => {
                    worker.enqueue_pcm(samples, volume, true);
                }
                PlayerCmd::StopSoundboard => worker.stop_soundboard(),
                PlayerCmd::SetDevice(dev) => worker.set_device(dev),
                PlayerCmd::Shutdown => {
                    worker.stream = None;
                    return;
                }
            }
        }

        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        worker.pump();

        if worker.stream.is_some() {
            thread::sleep(Duration::from_millis(3));
        }
    }

    worker.stream = None;
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::io::{AudioIoError, CaptureStream, StopHandle, StreamTelemetry};

    struct NoopStop;
    impl StopHandle for NoopStop {}

    #[derive(Default)]
    struct MockPlaybackBackend {
        opened: Mutex<Vec<Option<String>>>,
        consumers: Mutex<Vec<rtrb::Consumer<f32>>>,
    }

    impl AudioBackend for MockPlaybackBackend {
        fn open_capture(&self, _cfg: StreamConfig) -> Result<CaptureStream, AudioIoError> {
            Err(AudioIoError::UnsupportedPlatform)
        }

        fn open_playback(&self, cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError> {
            self.opened.lock().unwrap().push(cfg.device_id.clone());
            let (tx, rx) = rtrb::RingBuffer::<f32>::new(cfg.ring_capacity_samples());
            self.consumers.lock().unwrap().push(rx);
            Ok(PlaybackStream::new(
                tx,
                cfg.channels,
                Arc::new(StreamTelemetry::default()),
                Box::new(NoopStop),
            ))
        }
    }

    #[test]
    fn all_sound_effects_render_valid_non_clipping_stereo_pcm() {
        for effect in SoundEffect::ALL {
            let pcm = effect.render_stereo_pcm();
            assert!(!pcm.is_empty(), "{effect:?} rendered empty PCM");
            assert_eq!(pcm.len() % 2, 0, "{effect:?} must be interleaved stereo");
            let peak = pcm.iter().fold(0.0f32, |acc, &s| {
                assert!(s.is_finite(), "{effect:?} produced non-finite sample");
                acc.max(s.abs())
            });
            assert!(
                peak > 0.05 && peak < 0.99,
                "{effect:?} peak {peak} outside pleasant range"
            );
            // Must begin and end smoothly near zero (no DC pop/click).
            assert!(pcm[0].abs() < 1e-4 && pcm[1].abs() < 1e-4);
            assert!(pcm[pcm.len() - 2].abs() < 1e-2 && pcm[pcm.len() - 1].abs() < 1e-2);
        }
    }

    #[test]
    fn sound_player_plays_cue_and_closes_stream_after_idle() {
        let backend = Arc::new(MockPlaybackBackend::default());
        let player = SoundPlayer::with_idle_timeout(
            Arc::clone(&backend) as Arc<dyn AudioBackend>,
            Some("headset-1".into()),
            Duration::from_millis(40),
        );

        player.play(SoundEffect::MessageSent, 0.8);

        // Drain the mock playback consumer as the worker writes samples.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut drained = Vec::new();
        while Instant::now() < deadline {
            let mut guard = backend.consumers.lock().unwrap();
            if let Some(rx) = guard.first_mut() {
                while let Ok(s) = rx.pop() {
                    drained.push(s);
                }
                if rx.is_abandoned() {
                    break;
                }
            }
            drop(guard);
            thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(
            backend.opened.lock().unwrap().as_slice(),
            &[Some("headset-1".into())]
        );
        let peak = drained.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(peak > 0.05, "expected non-silent cue playback, peak={peak}");
        assert!(
            backend.consumers.lock().unwrap()[0].is_abandoned(),
            "stream should close after idle timeout"
        );

        player.stop();
    }

    #[test]
    fn zero_volume_does_not_open_audio_stream() {
        let backend = Arc::new(MockPlaybackBackend::default());
        let player = SoundPlayer::with_idle_timeout(
            Arc::clone(&backend) as Arc<dyn AudioBackend>,
            None,
            Duration::from_millis(20),
        );

        player.play(SoundEffect::VoiceJoin, 0.0);
        thread::sleep(Duration::from_millis(30));
        assert!(backend.opened.lock().unwrap().is_empty());
        player.stop();
    }

    #[test]
    fn soundboard_playback_plays_and_stops_cleanly() {
        let backend = Arc::new(MockPlaybackBackend::default());
        let player = SoundPlayer::with_idle_timeout(
            Arc::clone(&backend) as Arc<dyn AudioBackend>,
            None,
            Duration::from_millis(40),
        );

        // 0.2 s stereo DC-safe pulse at 48 kHz.
        let clip: Arc<[f32]> = Arc::from(vec![0.4f32; 48_000 / 5 * 2]);
        player.play_soundboard(Arc::clone(&clip), 0.75);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut peak = 0.0f32;
        while Instant::now() < deadline {
            let mut guard = backend.consumers.lock().unwrap();
            if let Some(rx) = guard.first_mut() {
                while let Ok(s) = rx.pop() {
                    peak = peak.max(s.abs());
                }
                if peak > 0.2 {
                    break;
                }
            }
            drop(guard);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            peak > 0.2,
            "expected non-silent soundboard playback, peak={peak}"
        );

        // Stopping soundboard should silence active soundboard voices promptly and let the stream
        // close after idle_timeout.
        player.stop_soundboard();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let mut guard = backend.consumers.lock().unwrap();
            if let Some(rx) = guard.first_mut() {
                while rx.pop().is_ok() {}
                if rx.is_abandoned() {
                    break;
                }
            }
            drop(guard);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            backend.consumers.lock().unwrap()[0].is_abandoned(),
            "stream should close after stop_soundboard + idle timeout"
        );
        player.stop();
    }
}
