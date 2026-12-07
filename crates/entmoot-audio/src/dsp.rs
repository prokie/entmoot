//! Full-band 48 kHz sender voice DSP chain:
//! High-Pass Filter -> WebRTC AEC3 Echo Cancellation -> AGC2 -> Neural Noise Suppression (RNNoise)
//! -> `-1 dBFS` Soft Limiter.
//!
//! Linear echo cancellation (Sonora AEC3) always runs *before* nonlinear neural denoising so the
//! adaptive echo filter tracks the acoustic room path accurately without neural distortion.

use nnnoiseless::DenoiseState;
use serde::{Deserialize, Serialize};
use sonora::config::{
    EchoCanceller, GainController2, HighPassFilter, MaxProcessingRate, NoiseSuppression,
    NoiseSuppressionLevel, Pipeline,
};
use sonora::{AudioProcessing, Config as SonoraConfig, StreamConfig as SonoraStreamConfig};

use crate::codec::{AudioError, SAMPLE_RATE};
use crate::mixer::SoftLimiter;

/// Number of samples per channel in one 10 ms DSP subframe at 48 kHz.
pub const DSP_SUBFRAME_SAMPLES: usize = 480;

/// Scale factor converting normalized `[-1.0, 1.0]` floats to `nnnoiseless`'s `[-32768, 32767]` scale.
const RNNOISE_SCALE: f32 = 32_768.0;
const RNNOISE_INV_SCALE: f32 = 1.0 / RNNOISE_SCALE;

/// Background noise suppression algorithm applied to microphone capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NoiseSuppressionMode {
    /// Bypass noise suppression completely (best for treated rooms / studio mics).
    Off,
    /// Lightweight classical WebRTC Wiener noise suppressor (`sonora`).
    Classic,
    /// Full-band 48 kHz neural RNN denoiser (`nnnoiseless` / RNNoise) — removes keyboard clicks,
    /// fans, and non-stationary background noise.
    #[default]
    Neural,
}

/// Live-configurable sender voice DSP settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceDspConfig {
    /// Remove sub-80 Hz desk rumble and microphone plosives.
    pub high_pass_filter: bool,
    /// Enable WebRTC AEC3 acoustic echo cancellation (recommended unless using closed headsets).
    pub echo_cancellation: bool,
    /// Background noise suppression mode (`Off`, `Classic`, or `Neural`).
    pub noise_suppression: NoiseSuppressionMode,
    /// Enable WebRTC AGC2 automatic gain control to keep speaking volume consistent.
    pub auto_gain_control: bool,
}

impl Default for VoiceDspConfig {
    fn default() -> Self {
        Self {
            high_pass_filter: true,
            echo_cancellation: true,
            noise_suppression: NoiseSuppressionMode::Neural,
            auto_gain_control: true,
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

    fn to_sonora_config(self) -> SonoraConfig {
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
                NoiseSuppressionMode::Off | NoiseSuppressionMode::Neural => None,
            },
            gain_controller2: self.auto_gain_control.then(GainController2::default),
            ..SonoraConfig::default()
        }
    }

    fn needs_sonora(self) -> bool {
        self.high_pass_filter
            || self.echo_cancellation
            || self.auto_gain_control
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
    apm: AudioProcessing,
    denoisers: Vec<Box<DenoiseState<'static>>>,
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

        let apm = AudioProcessing::builder()
            .config(config.to_sonora_config())
            .capture_config(SonoraStreamConfig::new(
                SAMPLE_RATE,
                capture_channels as u16,
            ))
            .render_config(SonoraStreamConfig::new(SAMPLE_RATE, 2))
            .build();

        let denoisers = (0..capture_channels).map(|_| DenoiseState::new()).collect();

        Ok(Self {
            capture_channels,
            config,
            apm,
            denoisers,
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
    pub fn update_config(&mut self, config: VoiceDspConfig) {
        if self.config == config {
            return;
        }
        self.config = config;
        self.apm.apply_config(config.to_sonora_config());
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

        let use_sonora = self.config.needs_sonora();
        let use_neural = matches!(self.config.noise_suppression, NoiseSuppressionMode::Neural);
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

            // 2. Linear WebRTC APM stage (HPF -> AEC3 -> optional Classic NS -> AGC2).
            if use_sonora {
                if ch == 1 {
                    let src: [&[f32]; 1] = [&self.cap_in[0][..]];
                    let mut dst: [&mut [f32]; 1] = [&mut self.cap_out[0][..]];
                    let _ = self.apm.process_capture_f32(&src, &mut dst);
                } else {
                    let src: [&[f32]; 2] = [&self.cap_in[0][..], &self.cap_in[1][..]];
                    let (out0, out1) = self.cap_out.split_at_mut(1);
                    let mut dst: [&mut [f32]; 2] = [&mut out0[0][..], &mut out1[0][..]];
                    let _ = self.apm.process_capture_f32(&src, &mut dst);
                }
            } else {
                for c in 0..ch {
                    self.cap_out[c].copy_from_slice(&self.cap_in[c]);
                }
            }

            // 3. Nonlinear neural denoiser (RNNoise @ 48 kHz) per channel after linear AEC3.
            if use_neural {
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

            // 4. Re-interleave back into caller buffer.
            if ch == 1 {
                subframe.copy_from_slice(&self.cap_out[0]);
            } else {
                for (i, [l, r]) in subframe.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    *l = self.cap_out[0][i];
                    *r = self.cap_out[1][i];
                }
            }
        }

        // 5. Transparent -1 dBFS safety limiter prevents post-AGC clipping into Opus.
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
