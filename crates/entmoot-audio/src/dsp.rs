//! Full-band 48 kHz sender voice DSP chain:
//! High-Pass Filter -> WebRTC AEC3 Echo Cancellation -> Noise Suppression (WebRTC, RNNoise or
//! DeepFilterNet3) -> AGC2 -> `-1 dBFS` Soft Limiter.
//!
//! Linear echo cancellation (Sonora AEC3) runs *before* nonlinear neural denoising so the
//! adaptive echo filter tracks the acoustic room path without neural distortion. Gain control
//! runs *after* denoising, so it measures and raises clean speech instead of pumping up the
//! background noise. Sonora runs its stages in a fixed order, so AGC2 is a second
//! [`AudioProcessing`] instance after the denoiser.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::Instant;

use deep_filter_rt::tract::{DfParams, DfTract, RuntimeParams};
use ndarray::{ArrayView2, ArrayViewMut2};
use nnnoiseless::DenoiseState;
use serde::{Deserialize, Serialize};
use sonora::config::{
    AdaptiveDigital, EchoCanceller, GainController2, HighPassFilter, MaxProcessingRate,
    NoiseSuppression, NoiseSuppressionLevel, Pipeline,
};
use sonora::{AudioProcessing, Config as SonoraConfig, StreamConfig as SonoraStreamConfig};

use tracing::{debug, error};

use crate::codec::{AudioError, SAMPLE_RATE};
use crate::mixer::SoftLimiter;

/// Number of samples per channel in one 10 ms DSP subframe at 48 kHz.
pub const DSP_SUBFRAME_SAMPLES: usize = 480;

/// Scale factor converting normalized `[-1.0, 1.0]` floats to `nnnoiseless`'s `[-32768, 32767]` scale.
const RNNOISE_SCALE: f32 = 32_768.0;
const RNNOISE_INV_SCALE: f32 = 1.0 / RNNOISE_SCALE;

/// Background noise suppression algorithm applied to microphone capture.
///
/// The variant names are saved in client configs, so they must not be renamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NoiseSuppressionMode {
    /// Bypass noise suppression completely (best for treated rooms / studio mics). The default.
    #[default]
    Off,
    /// Lightweight classical WebRTC Wiener noise suppressor (`sonora`).
    Classic,
    /// Full-band 48 kHz RNNoise (`nnnoiseless`): the low-CPU neural fallback. Removes fans and
    /// keyboard clicks, but lets more noise through than [`Self::DeepFilter`].
    Neural,
    /// Full-band 48 kHz DeepFilterNet3 (`deep-filter-rt`): the cleanest voice, for about 2–4 % of
    /// a CPU core and 30 ms of delay (RNNoise adds 10 ms).
    DeepFilter,
}

/// Live-configurable sender voice DSP settings.
///
/// The default only runs the high-pass filter: noise suppression, echo cancellation and gain
/// control change how a voice sounds, so each user opts in to them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceDspConfig {
    /// Remove sub-80 Hz desk rumble and microphone plosives.
    pub high_pass_filter: bool,
    /// Enable WebRTC AEC3 acoustic echo cancellation (recommended unless using closed headsets).
    pub echo_cancellation: bool,
    /// Background noise suppression mode (`Off`, `Classic`, `Neural` or `DeepFilter`).
    pub noise_suppression: NoiseSuppressionMode,
    /// Enable WebRTC AGC2 automatic gain control to keep speaking volume consistent.
    pub auto_gain_control: bool,
}

impl Default for VoiceDspConfig {
    fn default() -> Self {
        Self {
            high_pass_filter: true,
            echo_cancellation: false,
            noise_suppression: NoiseSuppressionMode::Off,
            auto_gain_control: false,
        }
    }
}

impl VoiceDspConfig {
    /// Preset with all DSP stages disabled (bit-transparent studio mic pass-through + safety limiter).
    pub const BYPASS: Self = Self {
        high_pass_filter: false,
        echo_cancellation: false,
        noise_suppression: NoiseSuppressionMode::Off,
        auto_gain_control: false,
    };

    /// The stages before the neural denoiser: high-pass filter, AEC3 and WebRTC noise
    /// suppression.
    fn front_sonora_config(self) -> SonoraConfig {
        SonoraConfig {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                multi_channel_render: true,
                multi_channel_capture: true,
                ..Pipeline::default()
            },
            high_pass_filter: self.high_pass_filter.then(HighPassFilter::default),
            echo_canceller: self.echo_cancellation.then(EchoCanceller::default),
            noise_suppression: match self.noise_suppression {
                NoiseSuppressionMode::Classic => Some(NoiseSuppression {
                    level: NoiseSuppressionLevel::High,
                    ..NoiseSuppression::default()
                }),
                NoiseSuppressionMode::Off
                | NoiseSuppressionMode::Neural
                | NoiseSuppressionMode::DeepFilter => None,
            },
            ..SonoraConfig::default()
        }
    }

    /// The stage after the denoiser: AGC2 with its adaptive digital gain (which
    /// `GainController2::default()` leaves off, keeping only the limiter).
    fn agc_sonora_config(self) -> SonoraConfig {
        SonoraConfig {
            pipeline: Pipeline {
                maximum_internal_processing_rate: MaxProcessingRate::Rate48kHz,
                multi_channel_capture: true,
                ..Pipeline::default()
            },
            gain_controller2: self.auto_gain_control.then(|| GainController2 {
                adaptive_digital: Some(AdaptiveDigital::default()),
                ..GainController2::default()
            }),
            ..SonoraConfig::default()
        }
    }

    fn needs_front_sonora(self) -> bool {
        self.high_pass_filter
            || self.echo_cancellation
            || matches!(self.noise_suppression, NoiseSuppressionMode::Classic)
    }
}

/// Per-frame telemetry produced by [`VoiceDspChain::process_capture_in_place`].
#[derive(Debug, Clone, Copy, Default)]
pub struct DspFrameMetrics {
    /// Neural voice probability (`0.0..=1.0`) when [`NoiseSuppressionMode::Neural`] is active.
    pub neural_speech_probability: Option<f32>,
    /// Estimated echo return loss enhancement (dB) reported by AEC3 when active.
    pub echo_return_loss_enhancement_db: Option<f64>,
}

/// Zero-allocation per-frame 48 kHz sender voice DSP processor.
///
/// Handles mono or stereo capture frames whose per-channel sample count is any multiple of
/// [`DSP_SUBFRAME_SAMPLES`] (e.g. 480 for 10 ms or 960 for 20 ms).
pub struct VoiceDspChain {
    capture_channels: usize,
    config: VoiceDspConfig,
    /// High-pass filter, AEC3 and WebRTC noise suppression, before the neural denoiser.
    apm: AudioProcessing,
    /// AGC2, after the neural denoiser.
    agc: AudioProcessing,
    denoisers: Vec<Box<DenoiseState<'static>>>,
    /// Off unless [`NoiseSuppressionMode::DeepFilter`] is selected.
    deep_filter: DeepFilterState,
    /// Whether a Sonora processing error was logged, so a persistent one is logged only once.
    sonora_error_logged: bool,
    // Pre-allocated 10 ms planar scratch buffers (up to 2 channels).
    cap_in: [[f32; DSP_SUBFRAME_SAMPLES]; 2],
    cap_out: [[f32; DSP_SUBFRAME_SAMPLES]; 2],
    ren_in: [[f32; DSP_SUBFRAME_SAMPLES]; 2],
    ren_out: [[f32; DSP_SUBFRAME_SAMPLES]; 2],
    rnn_in: [f32; DSP_SUBFRAME_SAMPLES],
    rnn_out: [f32; DSP_SUBFRAME_SAMPLES],
    limiter: SoftLimiter,
}

impl VoiceDspChain {
    /// Creates a new 48 kHz [`VoiceDspChain`] for `capture_channels` (`1` or `2`) and stereo render
    /// reference (`2` channels).
    ///
    /// With [`NoiseSuppressionMode::DeepFilter`] selected, this loads its model first if no chain
    /// has loaded it yet, which blocks for about 50 ms in release builds.
    pub fn new(capture_channels: usize, config: VoiceDspConfig) -> Result<Self, AudioError> {
        if capture_channels != 1 && capture_channels != 2 {
            return Err(AudioError::InvalidFrameLength {
                expected: 1,
                actual: capture_channels,
            });
        }

        let capture = SonoraStreamConfig::new(SAMPLE_RATE, capture_channels as u16);
        let apm = AudioProcessing::builder()
            .config(config.front_sonora_config())
            .capture_config(capture)
            .render_config(SonoraStreamConfig::new(SAMPLE_RATE, 2))
            .build();
        let agc = AudioProcessing::builder()
            .config(config.agc_sonora_config())
            .capture_config(capture)
            .build();

        let denoisers = (0..capture_channels).map(|_| DenoiseState::new()).collect();
        let deep_filter = match config.noise_suppression {
            NoiseSuppressionMode::DeepFilter => {
                DeepFilterState::Ready(Box::new(DeepFilter::new(capture_channels)?))
            }
            _ => DeepFilterState::Off,
        };

        Ok(Self {
            capture_channels,
            config,
            apm,
            agc,
            denoisers,
            deep_filter,
            sonora_error_logged: false,
            cap_in: [[0.0; DSP_SUBFRAME_SAMPLES]; 2],
            cap_out: [[0.0; DSP_SUBFRAME_SAMPLES]; 2],
            ren_in: [[0.0; DSP_SUBFRAME_SAMPLES]; 2],
            ren_out: [[0.0; DSP_SUBFRAME_SAMPLES]; 2],
            rnn_in: [0.0; DSP_SUBFRAME_SAMPLES],
            rnn_out: [0.0; DSP_SUBFRAME_SAMPLES],
            limiter: SoftLimiter::default(),
        })
    }

    /// Returns the currently active [`VoiceDspConfig`].
    pub const fn config(&self) -> VoiceDspConfig {
        self.config
    }

    /// Updates DSP toggles at runtime without recreating the audio stream.
    ///
    /// Switching to a neural denoiser starts it from a clean state. The first time in the process,
    /// [`NoiseSuppressionMode::DeepFilter`] loads its model on a background thread; the
    /// microphone passes through without noise suppression until it is ready. If it fails to
    /// load, noise suppression stays off and [`Self::config`] reports it as
    /// [`NoiseSuppressionMode::Off`], so selecting it again retries.
    pub fn update_config(&mut self, config: VoiceDspConfig) {
        if self.config == config {
            return;
        }
        let previous_mode = self.config.noise_suppression;
        self.config = config;
        self.apm.apply_config(config.front_sonora_config());
        self.agc.apply_config(config.agc_sonora_config());

        if config.noise_suppression == previous_mode {
            return;
        }
        self.deep_filter = DeepFilterState::Off;
        match config.noise_suppression {
            NoiseSuppressionMode::DeepFilter => {
                match DeepFilterState::start(self.capture_channels) {
                    Ok(state) => self.deep_filter = state,
                    Err(e) => self.deep_filter_failed(&e),
                }
            }
            NoiseSuppressionMode::Neural => {
                // RNNoise would otherwise resume from the audio it saw when it was last on.
                for denoiser in &mut self.denoisers {
                    *denoiser = DenoiseState::new();
                }
            }
            NoiseSuppressionMode::Off | NoiseSuppressionMode::Classic => {}
        }
    }

    /// Takes the DeepFilterNet3 model once its background load finishes.
    fn poll_deep_filter(&mut self) {
        let DeepFilterState::Loading(loaded) = &self.deep_filter else {
            return;
        };
        let result = match loaded.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(AudioError::Denoiser(
                "the model loading thread panicked".into(),
            )),
        };
        match result {
            Ok(filter) => {
                debug!("DeepFilterNet3 noise suppression started");
                self.deep_filter = DeepFilterState::Ready(filter);
            }
            Err(e) => self.deep_filter_failed(&e),
        }
    }

    /// Turns noise suppression off after DeepFilterNet3 failed to load. Off and DeepFilter use the
    /// same Sonora configs, so the APMs need no update.
    fn deep_filter_failed(&mut self, error: &AudioError) {
        error!(%error, "DeepFilterNet3 failed to load; noise suppression is off");
        self.deep_filter = DeepFilterState::Off;
        self.config.noise_suppression = NoiseSuppressionMode::Off;
    }

    /// Feeds interleaved 48 kHz stereo far-end playback audio into AEC3's render reference path.
    ///
    /// `interleaved_stereo_pcm.len()` must be a multiple of a 10 ms stereo subframe (`960`
    /// floats). Debug builds assert that; release builds ignore a trailing partial subframe.
    pub fn feed_render_reference(&mut self, interleaved_stereo_pcm: &[f32]) {
        let subframe_interleaved = DSP_SUBFRAME_SAMPLES * 2;
        debug_assert!(
            interleaved_stereo_pcm
                .len()
                .is_multiple_of(subframe_interleaved),
            "render reference of {} floats is not whole 10 ms stereo subframes",
            interleaved_stereo_pcm.len()
        );
        if !self.config.echo_cancellation {
            return;
        }

        for chunk in interleaved_stereo_pcm.chunks_exact(subframe_interleaved) {
            for (i, &[l, r]) in chunk.as_chunks::<2>().0.iter().enumerate() {
                self.ren_in[0][i] = l;
                self.ren_in[1][i] = r;
            }

            let src: [&[f32]; 2] = [&self.ren_in[0][..], &self.ren_in[1][..]];
            let (out0, out1) = self.ren_out.split_at_mut(1);
            let mut dst: [&mut [f32]; 2] = [&mut out0[0][..], &mut out1[0][..]];
            if let Err(e) = self.apm.process_render_f32(&src, &mut dst) {
                log_sonora_error(&mut self.sonora_error_logged, &e);
            }
        }
    }

    /// Runs the configured DSP pipeline in place across an interleaved 48 kHz capture frame.
    ///
    /// `interleaved_pcm.len()` must be a multiple of `DSP_SUBFRAME_SAMPLES * capture_channels`
    /// (e.g. 480/960 for mono or 960/1920 for stereo).
    pub fn process_capture_in_place(
        &mut self,
        interleaved_pcm: &mut [f32],
    ) -> Result<DspFrameMetrics, AudioError> {
        let ch = self.capture_channels;
        let subframe_len = DSP_SUBFRAME_SAMPLES * ch;
        if interleaved_pcm.is_empty() || !interleaved_pcm.len().is_multiple_of(subframe_len) {
            return Err(AudioError::InvalidFrameLength {
                expected: subframe_len,
                actual: interleaved_pcm.len(),
            });
        }

        self.poll_deep_filter();
        let use_front_sonora = self.config.needs_front_sonora();
        let use_agc = self.config.auto_gain_control;
        let use_neural = matches!(self.config.noise_suppression, NoiseSuppressionMode::Neural);
        let mut deep_filter = match &mut self.deep_filter {
            DeepFilterState::Ready(filter) => Some(filter),
            DeepFilterState::Off | DeepFilterState::Loading(_) => None,
        };
        let mut max_speech_prob: Option<f32> = None;

        for subframe in interleaved_pcm.chunks_exact_mut(subframe_len) {
            // 1. Deinterleave capture subframe into planar buffers.
            if ch == 1 {
                self.cap_in[0].copy_from_slice(subframe);
            } else {
                for (i, &[l, r]) in subframe.as_chunks::<2>().0.iter().enumerate() {
                    self.cap_in[0][i] = l;
                    self.cap_in[1][i] = r;
                }
            }

            // 2. Linear WebRTC APM stage (HPF -> AEC3 -> optional Classic NS).
            if use_front_sonora {
                process_capture(
                    &mut self.apm,
                    ch,
                    &self.cap_in,
                    &mut self.cap_out,
                    &mut self.sonora_error_logged,
                );
            } else {
                for c in 0..ch {
                    self.cap_out[c].copy_from_slice(&self.cap_in[c]);
                }
            }

            // 3. Nonlinear neural denoiser after linear AEC3: DeepFilterNet3 over all channels at
            //    once, or RNNoise per channel.
            if let Some(filter) = deep_filter.as_mut() {
                filter.process_in_place(&mut self.cap_out[..ch]);
            } else if use_neural {
                for c in 0..ch {
                    for i in 0..DSP_SUBFRAME_SAMPLES {
                        self.rnn_in[i] = self.cap_out[c][i] * RNNOISE_SCALE;
                    }
                    let prob = self.denoisers[c].process_frame(&mut self.rnn_out, &self.rnn_in);
                    max_speech_prob = Some(max_speech_prob.map_or(prob, |prev| prev.max(prob)));
                    for i in 0..DSP_SUBFRAME_SAMPLES {
                        self.cap_out[c][i] = self.rnn_out[i] * RNNOISE_INV_SCALE;
                    }
                }
            }

            // 4. AGC2 on the denoised signal, into the (no longer needed) input buffers.
            let processed = if use_agc {
                process_capture(
                    &mut self.agc,
                    ch,
                    &self.cap_out,
                    &mut self.cap_in,
                    &mut self.sonora_error_logged,
                );
                &self.cap_in
            } else {
                &self.cap_out
            };

            // 5. Re-interleave back into caller buffer.
            if ch == 1 {
                subframe.copy_from_slice(&processed[0]);
            } else {
                for (i, [l, r]) in subframe.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    *l = processed[0][i];
                    *r = processed[1][i];
                }
            }
        }

        // 6. Transparent -1 dBFS safety limiter prevents post-AGC clipping into Opus.
        self.limiter.process_in_place(interleaved_pcm);

        let erle_db = self
            .config
            .echo_cancellation
            .then(|| self.apm.statistics().echo_return_loss_enhancement)
            .flatten();

        Ok(DspFrameMetrics {
            neural_speech_probability: max_speech_prob,
            echo_return_loss_enhancement_db: erle_db,
        })
    }
}

/// Runs one planar 10 ms subframe of `channels` (`1` or `2`) through `apm`'s capture path. On an
/// error the subframe passes through unchanged.
fn process_capture(
    apm: &mut AudioProcessing,
    channels: usize,
    src: &[[f32; DSP_SUBFRAME_SAMPLES]; 2],
    dst: &mut [[f32; DSP_SUBFRAME_SAMPLES]; 2],
    error_logged: &mut bool,
) {
    let [dst_left, dst_right] = &mut *dst;
    let result = if channels == 1 {
        apm.process_capture_f32(&[&src[0][..]], &mut [&mut dst_left[..]])
    } else {
        apm.process_capture_f32(
            &[&src[0][..], &src[1][..]],
            &mut [&mut dst_left[..], &mut dst_right[..]],
        )
    };
    if let Err(e) = result {
        dst[..channels].copy_from_slice(&src[..channels]);
        log_sonora_error(error_logged, &e);
    }
}

/// Logs a Sonora processing error the first time one happens. Sonora only fails on stream
/// configs that don't match the audio, which [`VoiceDspChain`] rules out, so this is a bug.
fn log_sonora_error(error_logged: &mut bool, error: &sonora::Error) {
    if !*error_logged {
        *error_logged = true;
        error!(%error, "WebRTC audio processing failed; skipping its stages");
    }
}

/// Loaded DeepFilterNet3 models for mono and stereo capture. Loading one takes tens of
/// milliseconds and a few dozen MB; each [`DeepFilter`] gets a clone, which takes microseconds
/// and shares the model's weights.
static DEEP_FILTER_MODELS: [OnceLock<Mutex<DfTract>>; 2] = [OnceLock::new(), OnceLock::new()];

/// Held while a [`DeepFilter`] of the matching channel count runs its model. The clones also
/// share the buffers that `deep-filter-rt` writes the encoder's input features into, through a
/// raw pointer: two filters running at once would mix up each other's features. Each run
/// writes all of them before reading any, so taking turns is enough.
static DEEP_FILTER_RUNS: [Mutex<()>; 2] = [Mutex::new(()), Mutex::new(())];

/// DeepFilterNet3's output lags its input by this many 10 ms subframes (1440 samples).
const DEEP_FILTER_DELAY_SUBFRAMES: usize = 3;

/// Average speech level, in dBFS, that [`DeepFilter`] raises a quieter voice to. DeepFilterNet3
/// removes more of a voice the quieter it is, and below about -50 dBFS all of it, whatever the
/// noise. Voices at this level or louder pass unchanged.
const DEEP_FILTER_TARGET_DBFS: f32 = -35.0;

/// Most [`DeepFilter`] raises its input by, in dB.
const DEEP_FILTER_MAX_GAIN_DB: f32 = 40.0;

/// DeepFilterNet3 noise suppression in a [`VoiceDspChain`].
enum DeepFilterState {
    /// Another mode is selected, or DeepFilterNet3 failed to load.
    Off,
    /// The model is loading on a background thread; the capture passes through meanwhile.
    Loading(Receiver<Result<Box<DeepFilter>, AudioError>>),
    Ready(Box<DeepFilter>),
}

impl DeepFilterState {
    /// Starts DeepFilterNet3 for `channels`: right away if its model is loaded, otherwise on a
    /// background thread, so the audio thread calling this never blocks on the load.
    fn start(channels: usize) -> Result<Self, AudioError> {
        if DEEP_FILTER_MODELS[channels - 1].get().is_some() {
            return DeepFilter::new(channels).map(|filter| Self::Ready(Box::new(filter)));
        }
        let (loaded_tx, loaded_rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("entmoot-deepfilter-load".into())
            .spawn(move || {
                // The chain may have dropped the receiver by now; the model is cached either way.
                let _ = loaded_tx.send(DeepFilter::new(channels).map(Box::new));
            })
            .map_err(|e| AudioError::Denoiser(e.to_string()))?;
        Ok(Self::Loading(loaded_rx))
    }
}

/// The average level of speech in a microphone signal, leaving out pauses and background noise.
///
/// It moves slowly: DeepFilterNet3 normalizes its input over about a second and keeps recurrent
/// state, so a gain that follows syllables or pauses changes what it removes.
struct SpeechLevel {
    /// Background noise level in dBFS: drops to any quieter subframe and rises 5 dB a second.
    noise_floor_db: f32,
    /// Average level of the speech subframes in dBFS.
    speech_db: f32,
    /// Speech subframes averaged so far, up to [`Self::AVERAGED_SUBFRAMES`].
    speech_subframes: u32,
}

impl SpeechLevel {
    /// The average weighs the last 2 s of speech; until then, all of it evenly, so it settles
    /// within the first words.
    const AVERAGED_SUBFRAMES: u32 = 200;
    /// No gain until this much speech (200 ms) is averaged: the first subframes are mostly soft
    /// word onsets, which would briefly raise a voice that needs no gain.
    const MIN_SPEECH_SUBFRAMES: u32 = 20;
    /// A subframe this much louder than the noise floor is speech.
    const SPEECH_ABOVE_NOISE_DB: f32 = 10.0;
    /// Most one subframe counts as away from the average, so a cough barely moves it.
    const MAX_STEP_DB: f32 = 10.0;
    /// Quieter subframes are digital silence, such as a muted device: neither noise nor speech.
    const SILENCE_DBFS: f32 = -100.0;

    const fn new() -> Self {
        Self {
            noise_floor_db: 0.0,
            speech_db: DEEP_FILTER_TARGET_DBFS,
            speech_subframes: 0,
        }
    }

    /// Takes the next 10 ms subframe's level in dBFS.
    fn update(&mut self, subframe_db: f32) {
        if subframe_db < Self::SILENCE_DBFS {
            return;
        }
        self.noise_floor_db = subframe_db.min(self.noise_floor_db + 0.05);
        if subframe_db > self.noise_floor_db + Self::SPEECH_ABOVE_NOISE_DB {
            self.speech_subframes = (self.speech_subframes + 1).min(Self::AVERAGED_SUBFRAMES);
            if self.speech_subframes == 1 {
                // Only steps are limited, so the gain follows the level exactly: a voice 6 dB
                // quieter gets 6 dB more.
                self.speech_db = subframe_db;
            } else {
                let step =
                    (subframe_db - self.speech_db).clamp(-Self::MAX_STEP_DB, Self::MAX_STEP_DB);
                self.speech_db += step / self.speech_subframes as f32;
            }
        }
    }

    /// Gain in dB that raises the speech to [`DEEP_FILTER_TARGET_DBFS`], or 0 if it is that loud
    /// or there has not been enough speech yet.
    fn gain_db(&self) -> f32 {
        if self.speech_subframes < Self::MIN_SPEECH_SUBFRAMES {
            return 0.0;
        }
        (DEEP_FILTER_TARGET_DBFS - self.speech_db).clamp(0.0, DEEP_FILTER_MAX_GAIN_DB)
    }
}

/// DeepFilterNet3 noise suppression for all capture channels, with a fresh state.
///
/// A quiet voice is raised to [`DEEP_FILTER_TARGET_DBFS`] going into the model and lowered by
/// the same gain coming out, so the model keeps quiet speech and the level stays the same.
struct DeepFilter {
    model: DfTract,
    /// Enhanced output of the current 10 ms subframe, planar.
    output: [[f32; DSP_SUBFRAME_SAMPLES]; 2],
    speech_level: SpeechLevel,
    /// Linear gains applied to the last subframes going in, newest last: the first one is
    /// undone on the subframe coming out now.
    gains: [f32; DEEP_FILTER_DELAY_SUBFRAMES + 1],
    /// Whether a processing error was logged, so a persistent one is logged only once.
    error_logged: bool,
}

impl DeepFilter {
    /// Clones the model for `channels` (`1` or `2`), loading it first if this is its first use.
    fn new(channels: usize) -> Result<Self, AudioError> {
        let slot = &DEEP_FILTER_MODELS[channels - 1];
        let model = match slot.get() {
            Some(model) => model.lock().unwrap_or_else(PoisonError::into_inner).clone(),
            None => {
                let started = Instant::now();
                let model = DfTract::new(
                    DfParams::default(),
                    &RuntimeParams::default_with_ch(channels),
                )
                .map_err(|e| AudioError::Denoiser(e.to_string()))?;
                debug!(
                    channels,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "loaded DeepFilterNet3 model"
                );
                // Another thread may have loaded it meanwhile; either copy is the same model.
                let _ = slot.set(Mutex::new(model.clone()));
                model
            }
        };
        Ok(Self {
            model,
            output: [[0.0; DSP_SUBFRAME_SAMPLES]; 2],
            speech_level: SpeechLevel::new(),
            gains: [1.0; DEEP_FILTER_DELAY_SUBFRAMES + 1],
            error_logged: false,
        })
    }

    /// Denoises one planar 10 ms subframe of every channel in place. The output lags the input
    /// by 30 ms. On an error the subframe passes through unchanged.
    fn process_in_place(&mut self, planar: &mut [[f32; DSP_SUBFRAME_SAMPLES]]) {
        let gain = self.input_gain(planar);
        self.gains.rotate_left(1);
        self.gains[DEEP_FILTER_DELAY_SUBFRAMES] = gain;
        for sample in planar.as_flattened_mut() {
            *sample *= gain;
        }

        // The model's output is the subframe that went in 30 ms ago; on an error, this one.
        let applied = if self.denoise(planar) {
            self.gains[0]
        } else {
            gain
        };
        let undo = 1.0 / applied;
        for sample in planar.as_flattened_mut() {
            *sample *= undo;
        }
    }

    /// Measures `planar` and returns the gain that raises the speech to
    /// [`DEEP_FILTER_TARGET_DBFS`]: at least 1, so voices that loud pass unchanged, and never
    /// more than takes the subframe to full scale, where the model's training audio ended.
    fn input_gain(&mut self, planar: &[[f32; DSP_SUBFRAME_SAMPLES]]) -> f32 {
        let samples = planar.as_flattened();
        let (sum_squares, peak) = samples.iter().fold((0.0f32, 0.0f32), |(sum, peak), s| {
            (sum + s * s, peak.max(s.abs()))
        });
        let mean_square = sum_squares / samples.len() as f32;
        self.speech_level
            .update(10.0 * mean_square.max(1e-12).log10());
        let gain = 10f32.powf(self.speech_level.gain_db() / 20.0);
        if peak > 0.0 {
            gain.min(1.0 / peak).max(1.0)
        } else {
            gain
        }
    }

    /// Runs one planar subframe through the model in place. Returns false, leaving `planar`
    /// unchanged, on an error.
    fn denoise(&mut self, planar: &mut [[f32; DSP_SUBFRAME_SAMPLES]]) -> bool {
        let ch = planar.len();
        let input = ArrayView2::from_shape((ch, DSP_SUBFRAME_SAMPLES), planar.as_flattened());
        let output = ArrayViewMut2::from_shape(
            (ch, DSP_SUBFRAME_SAMPLES),
            &mut self.output.as_flattened_mut()[..ch * DSP_SUBFRAME_SAMPLES],
        );
        let result = match (input, output) {
            (Ok(input), Ok(output)) => {
                let _turn = DEEP_FILTER_RUNS[ch - 1]
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                self.model.process(input, output).map_err(|e| e.to_string())
            }
            (Err(e), _) | (_, Err(e)) => Err(e.to_string()),
        };
        match result {
            Ok(_local_snr_db) => {
                planar.copy_from_slice(&self.output[..ch]);
                return true;
            }
            Err(e) if !self.error_logged => {
                self.error_logged = true;
                error!(error = %e, "DeepFilterNet3 failed; passing the microphone through");
            }
            Err(_) => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
        (sum_sq / samples.len() as f32).sqrt()
    }

    fn lcg_noise(seed: &mut u64, len: usize, amp: f32) -> Vec<f32> {
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let u = ((*seed >> 33) as f32 / (u32::MAX as f32 * 0.5)) - 1.0;
            out.push(u * amp);
        }
        out
    }

    #[test]
    fn neural_noise_suppression_strongly_attenuates_stationary_noise() {
        let mut dsp = VoiceDspChain::new(
            1,
            VoiceDspConfig {
                high_pass_filter: true,
                echo_cancellation: false,
                noise_suppression: NoiseSuppressionMode::Neural,
                auto_gain_control: false,
            },
        )
        .unwrap();

        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut raw_rms = 0.0f32;
        let mut clean_rms = 0.0f32;
        let mut last_prob = 1.0f32;

        // Run 600 ms (30 x 20ms frames) of stationary broadband noise so RNNoise converges.
        for _ in 0..30 {
            let mut frame = lcg_noise(&mut seed, 960, 0.15);
            raw_rms = rms(&frame);
            let metrics = dsp.process_capture_in_place(&mut frame).unwrap();
            last_prob = metrics
                .neural_speech_probability
                .expect("neural mode must report speech probability");
            clean_rms = rms(&frame);
        }

        assert!(
            clean_rms < raw_rms * 0.4,
            "RNNoise must attenuate stationary noise strongly (raw={raw_rms:.4}, clean={clean_rms:.4})"
        );
        assert!(
            (0.0..=1.0).contains(&last_prob),
            "RNNoise speech probability must be normalized (prob={last_prob:.3})"
        );
    }

    /// RMS of broadband noise before and after `frames` 20 ms frames through `dsp`.
    fn denoise_noise(dsp: &mut VoiceDspChain, channels: usize, frames: usize) -> (f32, f32) {
        let mut seed = 0x0DF3_0DF3_0DF3_0DF3u64;
        let (mut raw_rms, mut clean_rms) = (0.0, 0.0);
        for _ in 0..frames {
            let mut frame = lcg_noise(&mut seed, 960 * channels, 0.15);
            raw_rms = rms(&frame);
            dsp.process_capture_in_place(&mut frame).unwrap();
            clean_rms = rms(&frame);
        }
        (raw_rms, clean_rms)
    }

    fn deep_filter_only() -> VoiceDspConfig {
        VoiceDspConfig {
            noise_suppression: NoiseSuppressionMode::DeepFilter,
            ..VoiceDspConfig::BYPASS
        }
    }

    /// `seconds` of a voice-like mono signal at `level` RMS: a vowel on a gliding 120–160 Hz
    /// pitch, in four-syllables-a-second bursts (AGC2 only adapts to what its VAD calls speech).
    fn voice(seconds: f32, level: f32) -> Vec<f32> {
        use std::f32::consts::{PI, TAU};
        let rate = SAMPLE_RATE as f32;
        let mut phase = 0.0f32;
        let mut samples: Vec<f32> = (0..(seconds * rate) as usize)
            .map(|n| {
                let t = n as f32 / rate;
                let f0 = 140.0 + 20.0 * (TAU * 0.7 * t).sin();
                phase += TAU * f0 / rate;
                let vowel: f32 = (1..=25)
                    .map(|k| {
                        let f = k as f32 * f0;
                        // Formants near 700 Hz and 1.2 kHz.
                        let formants = 1.0 / (1.0 + ((f - 700.0) / 150.0).powi(2))
                            + 0.6 / (1.0 + ((f - 1200.0) / 200.0).powi(2));
                        (formants + 0.05) * (k as f32 * phase).sin()
                    })
                    .sum();
                vowel * (PI * 4.0 * t).sin().abs()
            })
            .collect();
        let scale = level / rms(&samples);
        samples.iter_mut().for_each(|s| *s *= scale);
        samples
    }

    #[test]
    fn gain_control_raises_a_quiet_voice() {
        // About -40 dBFS.
        let input = voice(6.0, 0.01);
        let gain_db = |auto_gain_control| {
            let config = VoiceDspConfig {
                auto_gain_control,
                ..VoiceDspConfig::BYPASS
            };
            let mut dsp = VoiceDspChain::new(1, config).unwrap();
            let mut output = input.clone();
            for frame in output.as_chunks_mut::<DSP_SUBFRAME_SAMPLES>().0 {
                dsp.process_capture_in_place(frame).unwrap();
            }
            let last_second = output.len() - SAMPLE_RATE as usize;
            20.0 * (rms(&output[last_second..]) / rms(&input[last_second..])).log10()
        };
        assert!(gain_db(false).abs() < 0.5);
        let raised = gain_db(true);
        assert!(raised > 10.0, "raised by only {raised:.1} dB");
    }

    #[test]
    fn defaults_only_run_the_high_pass_filter() {
        assert_eq!(
            VoiceDspConfig::default(),
            VoiceDspConfig {
                high_pass_filter: true,
                ..VoiceDspConfig::BYPASS
            }
        );
        assert_eq!(NoiseSuppressionMode::default(), NoiseSuppressionMode::Off);
    }

    #[test]
    fn deep_filter_attenuates_noise() {
        for channels in [1, 2] {
            let mut dsp = VoiceDspChain::new(channels, deep_filter_only()).unwrap();
            // Synthetic noise without speech: about -19 dB after 600 ms. Over seconds of it, the
            // model's feature normalization adapts and it lets more through, which doesn't happen
            // with speech in the signal.
            let (raw, clean) = denoise_noise(&mut dsp, channels, 30);
            assert!(
                clean < raw * 0.25,
                "DeepFilterNet3 must remove broadband noise ({channels} ch: raw={raw:.4}, clean={clean:.4})"
            );
        }
    }

    #[test]
    fn deep_filter_treats_a_quiet_voice_like_a_louder_one() {
        // Without its input gain, DeepFilterNet3 deletes speech below about -50 dBFS outright.
        let denoise = |level| {
            let mut seed = 0x5EED_5EED_5EED_5EEDu64;
            let noise = lcg_noise(&mut seed, 6 * SAMPLE_RATE as usize, level * 0.05);
            let mut signal: Vec<f32> = voice(6.0, level)
                .iter()
                .zip(&noise)
                .map(|(v, n)| v + n)
                .collect();
            let mut dsp = VoiceDspChain::new(1, deep_filter_only()).unwrap();
            for frame in signal.as_chunks_mut::<DSP_SUBFRAME_SAMPLES>().0 {
                dsp.process_capture_in_place(frame).unwrap();
            }
            rms(&signal[3 * SAMPLE_RATE as usize..])
        };
        let (louder, quiet) = (denoise(0.01), denoise(0.001));
        assert!(
            louder > 1e-4,
            "DeepFilterNet3 deleted the louder voice ({louder:.6})"
        );
        let difference_db = 20.0 * (louder / quiet).log10();
        assert!(
            (difference_db - 20.0).abs() < 1.0,
            "a voice 20 dB quieter came out {difference_db:.1} dB quieter"
        );
    }

    #[test]
    fn deep_filter_leaves_a_normal_voice_alone() {
        let mut seed = 0x0A0A_0A0A_0A0A_0A0Au64;
        let noise = lcg_noise(&mut seed, 4 * SAMPLE_RATE as usize, 0.005);
        let signal: Vec<f32> = voice(4.0, 0.1)
            .iter()
            .zip(&noise)
            .map(|(v, n)| v + n)
            .collect();
        let (mut raised, mut plain) = (signal.clone(), signal);
        let mut filter = DeepFilter::new(1).unwrap();
        for frame in raised.as_chunks_mut::<DSP_SUBFRAME_SAMPLES>().0 {
            filter.process_in_place(std::slice::from_mut(frame));
        }
        let mut model = DeepFilter::new(1).unwrap();
        for frame in plain.as_chunks_mut::<DSP_SUBFRAME_SAMPLES>().0 {
            assert!(model.denoise(std::slice::from_mut(frame)));
        }
        assert_eq!(raised, plain);
    }

    #[test]
    fn deep_filters_running_at_once_do_not_disturb_each_other() {
        let signal = |mut seed: u64, level| -> Vec<f32> {
            let noise = lcg_noise(&mut seed, 2 * SAMPLE_RATE as usize, level * 0.1);
            voice(2.0, level)
                .iter()
                .zip(&noise)
                .map(|(v, n)| v + n)
                .collect()
        };
        let denoise = |mut signal: Vec<f32>, start: &std::sync::Barrier| {
            let mut filter = DeepFilter::new(1).unwrap();
            start.wait();
            for frame in signal.as_chunks_mut::<DSP_SUBFRAME_SAMPLES>().0 {
                assert!(filter.denoise(std::slice::from_mut(frame)));
            }
            signal
        };
        let (a, b) = (signal(1, 0.1), signal(2, 0.03));
        let alone = std::sync::Barrier::new(1);
        let (a_alone, b_alone) = (denoise(a.clone(), &alone), denoise(b.clone(), &alone));

        let together = std::sync::Barrier::new(2);
        let (a_together, b_together) = thread::scope(|scope| {
            let a = scope.spawn(|| denoise(a, &together));
            let b = scope.spawn(|| denoise(b, &together));
            (a.join().unwrap(), b.join().unwrap())
        });
        assert!(a_together == a_alone, "the first filter's output changed");
        assert!(b_together == b_alone, "the second filter's output changed");
    }

    /// Feeds `speech` to `level` for `seconds`, in 10 ms subframes alternating with `noise`
    /// (both dBFS), as words with gaps between them.
    fn talk(level: &mut SpeechLevel, speech: f32, noise: f32, seconds: f32) {
        for i in 0..(seconds * 100.0) as usize {
            level.update(if i % 4 == 3 { noise } else { speech });
        }
    }

    #[test]
    fn speech_level_raises_only_quiet_voices() {
        let mut loud = SpeechLevel::new();
        talk(&mut loud, -20.0, -60.0, 3.0);
        assert_eq!(loud.gain_db(), 0.0);

        let mut quiet = SpeechLevel::new();
        talk(&mut quiet, -55.0, -80.0, 3.0);
        assert!((quiet.gain_db() - 20.0).abs() < 0.5, "{}", quiet.gain_db());
    }

    #[test]
    fn speech_level_holds_through_pauses_and_coughs() {
        let mut level = SpeechLevel::new();
        talk(&mut level, -55.0, -80.0, 3.0);
        let settled = level.gain_db();

        // 5 s of silence, then a cough or a desk bump: 300 ms 45 dB louder than the voice.
        talk(&mut level, -80.0, -80.0, 5.0);
        assert!((level.gain_db() - settled).abs() < 0.5, "pause moved it");
        talk(&mut level, -10.0, -80.0, 0.3);
        let after_cough = level.gain_db();
        assert!(settled - after_cough < 4.0, "{after_cough} dB");

        // A muted device sends digital silence, which is not quieter background noise.
        talk(&mut level, -120.0, -120.0, 5.0);
        talk(&mut level, -80.0, -80.0, 1.0);
        assert!(
            (level.gain_db() - after_cough).abs() < 0.5,
            "noise counted as speech"
        );
    }

    #[test]
    fn noise_suppression_switches_at_runtime() {
        let mut dsp = VoiceDspChain::new(1, VoiceDspConfig::BYPASS).unwrap();
        let (raw, clean) = denoise_noise(&mut dsp, 1, 5);
        assert_eq!(raw, clean, "bypass leaves the signal alone");

        dsp.update_config(deep_filter_only());
        wait_for_deep_filter(&mut dsp);
        let (raw, clean) = denoise_noise(&mut dsp, 1, 30);
        assert!(clean < raw * 0.25, "raw={raw:.4}, clean={clean:.4}");

        dsp.update_config(neural_only());
        assert!(
            matches!(dsp.deep_filter, DeepFilterState::Off),
            "leaving DeepFilter frees it"
        );
        let mut frame = vec![0.01f32; 960];
        let metrics = dsp.process_capture_in_place(&mut frame).unwrap();
        assert!(metrics.neural_speech_probability.is_some(), "RNNoise runs");
    }

    /// Processes silent frames until DeepFilterNet3 has finished loading.
    fn wait_for_deep_filter(dsp: &mut VoiceDspChain) {
        let started = Instant::now();
        while matches!(dsp.deep_filter, DeepFilterState::Loading(_)) {
            assert!(started.elapsed() < std::time::Duration::from_secs(120));
            std::thread::sleep(std::time::Duration::from_millis(5));
            dsp.process_capture_in_place(&mut [0.0; 960]).unwrap();
        }
        assert!(matches!(dsp.deep_filter, DeepFilterState::Ready(_)));
    }

    fn neural_only() -> VoiceDspConfig {
        VoiceDspConfig {
            noise_suppression: NoiseSuppressionMode::Neural,
            ..VoiceDspConfig::BYPASS
        }
    }

    #[test]
    fn failed_deep_filter_load_turns_noise_suppression_off_until_retried() {
        let mut dsp = VoiceDspChain::new(1, VoiceDspConfig::BYPASS).unwrap();
        // A loader thread that panicked.
        let (_, loaded) = mpsc::sync_channel(1);
        dsp.config = deep_filter_only();
        dsp.deep_filter = DeepFilterState::Loading(loaded);

        let mut frame = lcg_noise(&mut 7, 960, 0.15);
        let raw = frame.clone();
        dsp.process_capture_in_place(&mut frame).unwrap();
        assert_eq!(frame, raw, "the microphone passes through");
        assert!(matches!(dsp.deep_filter, DeepFilterState::Off));
        assert_eq!(dsp.config().noise_suppression, NoiseSuppressionMode::Off);

        dsp.update_config(deep_filter_only());
        assert!(
            !matches!(dsp.deep_filter, DeepFilterState::Off),
            "selecting DeepFilter again retries the load"
        );
    }

    #[test]
    fn rnnoise_restarts_from_a_clean_state() {
        let noise = |seed| {
            let mut seed = seed;
            (0..10)
                .map(|_| lcg_noise(&mut seed, 960, 0.15))
                .collect::<Vec<_>>()
        };
        let mut fresh = VoiceDspChain::new(1, neural_only()).unwrap();
        let mut reused = VoiceDspChain::new(1, neural_only()).unwrap();
        for mut frame in noise(1) {
            reused.process_capture_in_place(&mut frame).unwrap();
        }
        reused.update_config(VoiceDspConfig::BYPASS);
        reused.update_config(neural_only());

        for (mut a, mut b) in noise(2).into_iter().zip(noise(2)) {
            fresh.process_capture_in_place(&mut a).unwrap();
            reused.process_capture_in_place(&mut b).unwrap();
            assert_eq!(a, b);
        }
    }

    #[test]
    fn classic_sonora_noise_suppression_attenuates_noise() {
        let mut dsp = VoiceDspChain::new(
            1,
            VoiceDspConfig {
                high_pass_filter: true,
                echo_cancellation: false,
                noise_suppression: NoiseSuppressionMode::Classic,
                auto_gain_control: false,
            },
        )
        .unwrap();

        let mut seed = 0x5555_AAAA_1111_2222u64;
        let mut raw_rms = 0.0f32;
        let mut clean_rms = 0.0f32;

        for _ in 0..40 {
            let mut frame = lcg_noise(&mut seed, 960, 0.15);
            raw_rms = rms(&frame);
            dsp.process_capture_in_place(&mut frame).unwrap();
            clean_rms = rms(&frame);
        }

        assert!(
            clean_rms < raw_rms * 0.5,
            "Sonora Wiener NS must attenuate stationary noise (raw={raw_rms:.4}, clean={clean_rms:.4})"
        );
    }

    #[test]
    fn aec3_cancels_far_end_speaker_echo_in_capture_signal() {
        let mut dsp = VoiceDspChain::new(
            1,
            VoiceDspConfig {
                high_pass_filter: true,
                echo_cancellation: true,
                noise_suppression: NoiseSuppressionMode::Off,
                auto_gain_control: false,
            },
        )
        .unwrap();

        let mut seed = 0xCAFE_BABE_DEAD_BEEFu64;
        let mut last_echo_rms = 0.0f32;
        let mut last_residual_rms = 0.0f32;

        // Feed 1.6 s (80 x 20ms frames) of broadband far-end audio echoed at 0.5x into the mic.
        for _ in 0..80 {
            let far_mono = lcg_noise(&mut seed, 960, 0.4);
            let mut far_stereo = Vec::with_capacity(1920);
            for &s in &far_mono {
                far_stereo.push(s);
                far_stereo.push(s);
            }
            dsp.feed_render_reference(&far_stereo);

            let mut mic_echo: Vec<f32> = far_mono.iter().map(|&s| s * 0.5).collect();
            last_echo_rms = rms(&mic_echo);
            dsp.process_capture_in_place(&mut mic_echo).unwrap();
            last_residual_rms = rms(&mic_echo);
        }

        assert!(
            last_residual_rms < last_echo_rms * 0.25,
            "AEC3 should suppress far-end echo significantly (echo={last_echo_rms:.4}, residual={last_residual_rms:.4})"
        );
    }

    #[test]
    fn bypass_preset_preserves_normal_level_signal_cleanly() {
        let mut dsp = VoiceDspChain::new(2, VoiceDspConfig::BYPASS).unwrap();
        let original = vec![0.25f32; 1920];
        let mut buf = original.clone();
        let metrics = dsp.process_capture_in_place(&mut buf).unwrap();
        assert!(metrics.neural_speech_probability.is_none());
        assert_eq!(buf, original);
    }
}
