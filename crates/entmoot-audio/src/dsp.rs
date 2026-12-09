//! Full-band 48 kHz sender voice DSP chain:
//! High-Pass Filter -> WebRTC AEC3 Echo Cancellation -> Noise Suppression (WebRTC, RNNoise or
//! DeepFilterNet3) -> AGC2 -> `-1 dBFS` Soft Limiter.
//!
//! Linear echo cancellation (Sonora AEC3) runs *before* nonlinear neural denoising so the
//! adaptive echo filter tracks the acoustic room path without neural distortion. Gain control
//! runs *after* denoising, so it measures and raises clean speech instead of pumping up the
//! background noise. Sonora runs its stages in a fixed order, so AGC2 is a second
//! [`AudioProcessing`] instance after the denoiser.

use std::sync::{Mutex, OnceLock, PoisonError};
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
    /// Present while [`NoiseSuppressionMode::DeepFilter`] is selected.
    deep_filter: Option<DeepFilter>,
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
            NoiseSuppressionMode::DeepFilter => Some(DeepFilter::new(capture_channels)?),
            _ => None,
        };

        Ok(Self {
            capture_channels,
            config,
            apm,
            agc,
            denoisers,
            deep_filter,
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
    /// Switching to [`NoiseSuppressionMode::DeepFilter`] starts it from a clean state. The first
    /// time in the process, that loads its model, which blocks for about 50 ms in release builds.
    pub fn update_config(&mut self, config: VoiceDspConfig) {
        if self.config == config {
            return;
        }
        let deep_filter_on = config.noise_suppression == NoiseSuppressionMode::DeepFilter;
        let deep_filter_was_on = self.config.noise_suppression == NoiseSuppressionMode::DeepFilter;
        if deep_filter_on && !deep_filter_was_on {
            self.deep_filter = match DeepFilter::new(self.capture_channels) {
                Ok(filter) => Some(filter),
                Err(e) => {
                    error!(error = %e, "DeepFilterNet3 failed to load; noise suppression is off");
                    None
                }
            };
        } else if !deep_filter_on {
            self.deep_filter = None;
        }
        self.config = config;
        self.apm.apply_config(config.front_sonora_config());
        self.agc.apply_config(config.agc_sonora_config());
    }

    /// Feeds interleaved 48 kHz stereo far-end playback audio into AEC3's render reference path.
    ///
    /// Processes complete 10 ms stereo subframes (`960` floats each); any trailing partial samples
    /// are ignored.
    pub fn feed_render_reference(&mut self, interleaved_stereo_pcm: &[f32]) {
        if !self.config.echo_cancellation {
            return;
        }

        let subframe_interleaved = DSP_SUBFRAME_SAMPLES * 2;
        for chunk in interleaved_stereo_pcm.chunks_exact(subframe_interleaved) {
            for (i, &[l, r]) in chunk.as_chunks::<2>().0.iter().enumerate() {
                self.ren_in[0][i] = l;
                self.ren_in[1][i] = r;
            }

            let src: [&[f32]; 2] = [&self.ren_in[0][..], &self.ren_in[1][..]];
            let (out0, out1) = self.ren_out.split_at_mut(1);
            let mut dst: [&mut [f32]; 2] = [&mut out0[0][..], &mut out1[0][..]];
            let _ = self.apm.process_render_f32(&src, &mut dst);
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

        let use_front_sonora = self.config.needs_front_sonora();
        let use_agc = self.config.auto_gain_control;
        let use_neural = matches!(self.config.noise_suppression, NoiseSuppressionMode::Neural);
        let mut deep_filter = match self.config.noise_suppression {
            NoiseSuppressionMode::DeepFilter => self.deep_filter.as_mut(),
            _ => None,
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
                process_capture(&mut self.apm, ch, &self.cap_in, &mut self.cap_out);
            } else {
                for c in 0..ch {
                    self.cap_out[c].copy_from_slice(&self.cap_in[c]);
                }
            }

            // 3. Nonlinear neural denoiser after linear AEC3: DeepFilterNet3 over all channels at
            //    once, or RNNoise per channel.
            if let Some(filter) = deep_filter.as_deref_mut() {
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
                process_capture(&mut self.agc, ch, &self.cap_out, &mut self.cap_in);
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

/// Runs one planar 10 ms subframe of `channels` (`1` or `2`) through `apm`'s capture path.
fn process_capture(
    apm: &mut AudioProcessing,
    channels: usize,
    src: &[[f32; DSP_SUBFRAME_SAMPLES]; 2],
    dst: &mut [[f32; DSP_SUBFRAME_SAMPLES]; 2],
) {
    let [dst_left, dst_right] = dst;
    if channels == 1 {
        let _ = apm.process_capture_f32(&[&src[0][..]], &mut [&mut dst_left[..]]);
    } else {
        let _ = apm.process_capture_f32(
            &[&src[0][..], &src[1][..]],
            &mut [&mut dst_left[..], &mut dst_right[..]],
        );
    }
}

/// Loaded DeepFilterNet3 models for mono and stereo capture. Loading one takes tens of
/// milliseconds and a few dozen MB; each [`DeepFilter`] gets a clone, which takes microseconds
/// and shares the model's weights.
static DEEP_FILTER_MODELS: [OnceLock<Mutex<DfTract>>; 2] = [OnceLock::new(), OnceLock::new()];

/// DeepFilterNet3 noise suppression for all capture channels, with a fresh state.
struct DeepFilter {
    model: DfTract,
    /// Enhanced output of the current 10 ms subframe, planar.
    output: [[f32; DSP_SUBFRAME_SAMPLES]; 2],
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
            error_logged: false,
        })
    }

    /// Denoises one planar 10 ms subframe of every channel in place. The output lags the input
    /// by 30 ms. On an error the subframe passes through unchanged.
    fn process_in_place(&mut self, planar: &mut [[f32; DSP_SUBFRAME_SAMPLES]]) {
        let ch = planar.len();
        let input = ArrayView2::from_shape((ch, DSP_SUBFRAME_SAMPLES), planar.as_flattened());
        let output = ArrayViewMut2::from_shape(
            (ch, DSP_SUBFRAME_SAMPLES),
            &mut self.output.as_flattened_mut()[..ch * DSP_SUBFRAME_SAMPLES],
        );
        let result = match (input, output) {
            (Ok(input), Ok(output)) => self.model.process(input, output).map_err(|e| e.to_string()),
            (Err(e), _) | (_, Err(e)) => Err(e.to_string()),
        };
        match result {
            Ok(_local_snr_db) => planar.copy_from_slice(&self.output[..ch]),
            Err(e) if !self.error_logged => {
                self.error_logged = true;
                error!(error = %e, "DeepFilterNet3 failed; passing the microphone through");
            }
            Err(_) => {}
        }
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
    fn noise_suppression_switches_at_runtime() {
        let mut dsp = VoiceDspChain::new(1, VoiceDspConfig::BYPASS).unwrap();
        let (raw, clean) = denoise_noise(&mut dsp, 1, 5);
        assert_eq!(raw, clean, "bypass leaves the signal alone");

        dsp.update_config(deep_filter_only());
        let (raw, clean) = denoise_noise(&mut dsp, 1, 30);
        assert!(clean < raw * 0.25, "raw={raw:.4}, clean={clean:.4}");

        dsp.update_config(VoiceDspConfig {
            noise_suppression: NoiseSuppressionMode::Neural,
            ..VoiceDspConfig::BYPASS
        });
        assert!(dsp.deep_filter.is_none(), "leaving DeepFilter frees it");
        let mut frame = vec![0.01f32; 960];
        let metrics = dsp.process_capture_in_place(&mut frame).unwrap();
        assert!(metrics.neural_speech_probability.is_some(), "RNNoise runs");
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
