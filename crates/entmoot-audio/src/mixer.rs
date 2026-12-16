//! Zero-allocation per-frame stereo mixer with per-user volume/mute, automatic stream ducking,
//! speaking-level telemetry, and a transparent `-1 dBFS` soft limiter.

use std::collections::HashMap;

use bytes::Bytes;
use entmoot_proto::media::AudioPacketHeader;
use tracing::debug;

use crate::codec::{
    AudioError, AudioTrackCodecInfo, FrameDurationMode, OpusVoiceDecoder, inspect_audio_packet,
};
use crate::jitter::{JitterBuffer, JitterBufferConfig, JitterStats, PopResult};

/// Maximum per-user linear volume boost (`2.0` = `200%`).
pub const MAX_TRACK_VOLUME: f32 = 2.0;

/// Linear threshold corresponding to `-1.0 dBFS` (`10^(-1/20)`).
const LIMITER_KNEE_THRESHOLD: f32 = 0.891_250_9;
/// Hard asymptotic ceiling slightly below `0 dBFS` to prevent DAC inter-sample clipping.
const LIMITER_CEILING: f32 = 0.985;
/// Voice RMS threshold above which a participant is marked as actively speaking. Senders use
/// the same threshold to flag speech frames for the SFU's active-speaker events.
pub const SPEAKING_RMS_THRESHOLD: f32 = 0.015;
/// Duration to hold the speaking indicator after the last voiced frame (`200 ms`).
const SPEAKING_HOLD_MS: u64 = 200;

const fn speaking_hold_frames(frame_mode: FrameDurationMode) -> u8 {
    let frame_ms = frame_mode.duration_us() / 1_000;
    (SPEAKING_HOLD_MS / frame_ms) as u8
}

/// Per-frame attack/release smoothing coefficients for stream ducking, scaled to `frame_mode`
/// so the wall-clock envelope matches across 10 ms and 20 ms frames.
const fn ducking_coeffs(frame_mode: FrameDurationMode) -> (f32, f32) {
    match frame_mode {
        FrameDurationMode::Ms10 => (0.26, 0.04),
        FrameDurationMode::Ms20 => (0.45, 0.08),
    }
}

/// Soft-clipping master limiter that stays bit-transparent below `-1 dBFS` and smoothly
/// compresses overload peaks via a `tanh` knee so multiple loud speakers never hard-clip.
#[derive(Debug, Clone, Copy)]
pub struct SoftLimiter {
    threshold: f32,
    ceiling: f32,
}

impl Default for SoftLimiter {
    fn default() -> Self {
        Self {
            threshold: LIMITER_KNEE_THRESHOLD,
            ceiling: LIMITER_CEILING,
        }
    }
}

impl SoftLimiter {
    /// Limits a single float sample without altering signals inside `[-threshold, threshold]`.
    #[inline]
    pub fn process_sample(&self, x: f32) -> f32 {
        let abs = x.abs();
        if abs <= self.threshold {
            return x;
        }
        let headroom = self.ceiling - self.threshold;
        let excess = abs - self.threshold;
        let compressed = self.threshold + headroom * (excess / headroom).tanh();
        compressed.copysign(x)
    }

    /// Applies [`Self::process_sample`] in place across an interleaved stereo PCM buffer.
    pub fn process_in_place(&self, samples: &mut [f32]) {
        for sample in samples {
            *sample = self.process_sample(*sample);
        }
    }
}

/// Per-track playback controls configurable by the local listener.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TrackControl {
    /// Linear gain in `0.0..=2.0` (`0%..=200%`).
    pub volume: f32,
    /// Local listener mute for this specific remote track.
    pub muted: bool,
    /// True if this track carries screen/game audio eligible for voice ducking.
    pub is_screen_audio: bool,
}

impl Default for TrackControl {
    fn default() -> Self {
        Self {
            volume: 1.0,
            muted: false,
            is_screen_audio: false,
        }
    }
}

/// Live speaking-activity snapshot for a remote track (drives UI speaking rings).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TrackActivity {
    /// Instantaneous post-decode stereo RMS amplitude (`0.0..=1.0+`).
    pub rms_level: f32,
    /// Smoothed active-speaker flag with hold envelope.
    pub speaking: bool,
}

struct RemoteTrack {
    jitter: JitterBuffer,
    decoder: OpusVoiceDecoder,
    control: TrackControl,
    activity: TrackActivity,
    codec_info: Option<AudioTrackCodecInfo>,
    hold_countdown: u8,
}

/// Multi-track 48 kHz stereo audio mixer combining voice channels and screen/game audio.
///
/// Pre-allocates internal scratch buffers once at construction so [`Self::mix_frame`] performs
/// zero heap allocations per frame.
pub struct AudioMixer {
    frame_mode: FrameDurationMode,
    jitter_cfg: JitterBufferConfig,
    tracks: HashMap<u32, RemoteTrack>,
    saved_controls: HashMap<u32, TrackControl>,
    decode_scratch: Vec<f32>,
    screen_scratch: Vec<f32>,
    limiter: SoftLimiter,
    ducking_enabled: bool,
    ducking_target_gain: f32,
    current_ducking_gain: f32,
}

impl AudioMixer {
    /// Creates a new stereo [`AudioMixer`] operating at `frame_mode` (10 ms or 20 ms).
    pub fn new(frame_mode: FrameDurationMode, jitter_cfg: JitterBufferConfig) -> Self {
        let stereo_len = frame_mode.samples_per_channel() * 2;
        Self {
            frame_mode,
            jitter_cfg,
            tracks: HashMap::new(),
            saved_controls: HashMap::new(),
            decode_scratch: vec![0.0; stereo_len],
            screen_scratch: vec![0.0; stereo_len],
            limiter: SoftLimiter::default(),
            ducking_enabled: true,
            ducking_target_gain: 0.35,
            current_ducking_gain: 1.0,
        }
    }

    /// Expected interleaved stereo `f32` buffer length for [`Self::mix_frame`].
    pub const fn expected_stereo_pcm_len(&self) -> usize {
        self.frame_mode.samples_per_channel() * 2
    }

    /// Enables or disables automatic attenuation of screen/game audio when friends speak.
    pub fn set_stream_ducking(&mut self, enabled: bool, ducked_gain: f32) {
        self.ducking_enabled = enabled;
        self.ducking_target_gain = ducked_gain.clamp(0.05, 1.0);
    }

    /// Enqueues an incoming Opus datagram into the track's adaptive jitter buffer.
    pub fn push_packet(
        &mut self,
        header: AudioPacketHeader,
        payload: Bytes,
    ) -> Result<(), AudioError> {
        let is_screen_audio = (header.flags & AudioPacketHeader::FLAG_SCREEN_AUDIO) != 0;
        if let Some(track) = self.tracks.get_mut(&header.track_id) {
            track.control.is_screen_audio = is_screen_audio;
            update_track_codec(&mut track.codec_info, header, &payload);
            track.jitter.push(header, payload);
            return Ok(());
        }

        let decoder = OpusVoiceDecoder::new(self.frame_mode)?;
        let mut codec_info = None;
        update_track_codec(&mut codec_info, header, &payload);
        let mut jitter = JitterBuffer::new(self.jitter_cfg);
        jitter.push(header, payload);

        let mut control = self
            .saved_controls
            .get(&header.track_id)
            .copied()
            .unwrap_or_default();
        control.is_screen_audio = is_screen_audio;
        debug!(
            track_id = header.track_id,
            is_screen_audio, "registered remote audio track"
        );
        self.tracks.insert(
            header.track_id,
            RemoteTrack {
                jitter,
                decoder,
                control,
                activity: TrackActivity::default(),
                codec_info,
                hold_countdown: 0,
            },
        );
        Ok(())
    }

    /// Sets a remote track's linear playback volume (`0.0..=2.0`, i.e. `0%..=200%`).
    ///
    /// Persisted even if `track_id` has not transmitted its first audio packet yet.
    pub fn set_track_volume(&mut self, track_id: u32, volume: f32) {
        let clamped = volume.clamp(0.0, MAX_TRACK_VOLUME);
        self.saved_controls.entry(track_id).or_default().volume = clamped;
        if let Some(track) = self.tracks.get_mut(&track_id) {
            track.control.volume = clamped;
        }
    }

    /// Sets local mute state for a remote track.
    ///
    /// Persisted even if `track_id` has not transmitted its first audio packet yet.
    pub fn set_track_muted(&mut self, track_id: u32, muted: bool) {
        self.saved_controls.entry(track_id).or_default().muted = muted;
        if let Some(track) = self.tracks.get_mut(&track_id) {
            track.control.muted = muted;
        }
    }

    /// Removes a remote track and any saved per-track controls when a peer leaves voice.
    pub fn remove_track(&mut self, track_id: u32) {
        self.tracks.remove(&track_id);
        self.saved_controls.remove(&track_id);
    }

    /// Returns the latest speaking-activity snapshot for `track_id`.
    pub fn track_activity(&self, track_id: u32) -> Option<TrackActivity> {
        self.tracks.get(&track_id).map(|t| t.activity)
    }

    /// Returns jitter and loss-recovery statistics for `track_id`.
    pub fn track_stats(&self, track_id: u32) -> Option<JitterStats> {
        self.tracks.get(&track_id).map(|t| t.jitter.stats())
    }

    /// Returns observed codec settings for `track_id`, once a non-DTX packet has arrived.
    pub fn track_codec_info(&self, track_id: u32) -> Option<AudioTrackCodecInfo> {
        self.tracks.get(&track_id).and_then(|t| t.codec_info)
    }

    /// Decodes one frame from every active track, applies per-user gain, stream ducking, and
    /// `-1 dBFS` soft limiting, writing the final interleaved stereo PCM into `out_stereo`.
    pub fn mix_frame(&mut self, out_stereo: &mut [f32]) -> Result<(), AudioError> {
        let expected = self.expected_stereo_pcm_len();
        if out_stereo.len() != expected {
            return Err(AudioError::InvalidFrameLength {
                expected,
                actual: out_stereo.len(),
            });
        }

        out_stereo.fill(0.0);
        self.screen_scratch.fill(0.0);

        let mut any_voice_speaking = false;

        for track in self.tracks.values_mut() {
            // The server stops sending a muted stream's audio, which must not count as loss.
            // Muted voices are still decoded, to show who speaks.
            if track.control.muted && track.control.is_screen_audio {
                track.jitter.flush();
                track.activity = TrackActivity::default();
                track.hold_countdown = 0;
                continue;
            }

            let pop = track.jitter.pop_next();
            let decoded_audio =
                decode_track_frame(&mut track.decoder, pop, &mut self.decode_scratch);

            if !decoded_audio {
                track.activity.rms_level = 0.0;
                if track.hold_countdown > 0 {
                    track.hold_countdown -= 1;
                } else {
                    track.activity.speaking = false;
                }
                continue;
            }

            let rms = compute_rms(&self.decode_scratch);
            track.activity.rms_level = rms;
            if rms >= SPEAKING_RMS_THRESHOLD {
                track.activity.speaking = true;
                track.hold_countdown = speaking_hold_frames(self.frame_mode);
            } else if track.hold_countdown > 0 {
                track.hold_countdown -= 1;
            } else {
                track.activity.speaking = false;
            }

            if track.control.muted || track.control.volume <= 0.0 {
                continue;
            }

            let gain = track.control.volume;
            if track.control.is_screen_audio {
                for (dst, &src) in self.screen_scratch.iter_mut().zip(&self.decode_scratch) {
                    *dst += src * gain;
                }
            } else {
                if track.activity.speaking {
                    any_voice_speaking = true;
                }
                for (dst, &src) in out_stereo.iter_mut().zip(&self.decode_scratch) {
                    *dst += src * gain;
                }
            }
        }

        // Smooth stream ducking envelope (fast attack when voice begins, smooth release after).
        let target_duck = if self.ducking_enabled && any_voice_speaking {
            self.ducking_target_gain
        } else {
            1.0
        };
        let (attack_coeff, release_coeff) = ducking_coeffs(self.frame_mode);
        let coeff = if target_duck < self.current_ducking_gain {
            attack_coeff
        } else {
            release_coeff
        };
        self.current_ducking_gain += (target_duck - self.current_ducking_gain) * coeff;

        for (dst, &screen) in out_stereo.iter_mut().zip(&self.screen_scratch) {
            *dst += screen * self.current_ducking_gain;
        }

        self.limiter.process_in_place(out_stereo);
        Ok(())
    }
}

fn update_track_codec(
    slot: &mut Option<AudioTrackCodecInfo>,
    header: AudioPacketHeader,
    payload: &[u8],
) {
    if let Some(info) = inspect_audio_packet(header, payload) {
        let prev_dtx = slot.and_then(|c| c.dtx);
        *slot = Some(AudioTrackCodecInfo {
            dtx: prev_dtx,
            ..info
        });
    } else if (header.flags & AudioPacketHeader::FLAG_DTX) != 0
        && let Some(existing) = slot.as_mut()
    {
        existing.dtx = Some(true);
    }
}

fn decode_track_frame(decoder: &mut OpusVoiceDecoder, pop: PopResult, scratch: &mut [f32]) -> bool {
    let decoded = match pop {
        PopResult::Packet(pkt) => decoder
            .decode(&pkt, scratch)
            .or_else(|_| decoder.conceal(scratch)),
        PopResult::FecFromNext(next_pkt) => decoder
            .decode_fec(&next_pkt, scratch)
            .or_else(|_| decoder.conceal(scratch)),
        PopResult::Conceal => decoder.conceal(scratch),
        PopResult::Buffering | PopResult::DtxSilence => return false,
    };

    match decoded {
        Ok(samples_per_ch) if samples_per_ch > 0 => {
            let written = (samples_per_ch * 2).min(scratch.len());
            if written < scratch.len() {
                scratch[written..].fill(0.0);
            }
            true
        }
        Ok(_) | Err(_) => false,
    }
}

fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use crate::codec::{AudioProfile, MAX_OPUS_PACKET_BYTES, OpusVoiceEncoder, SAMPLE_RATE};

    use super::*;

    fn tone(freq_hz: f32, amp: f32, samples: usize, channels: usize, offset: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(samples * channels);
        for i in 0..samples {
            let t = (offset + i) as f32 / SAMPLE_RATE as f32;
            let s = (TAU * freq_hz * t).sin() * amp;
            for _ in 0..channels {
                out.push(s);
            }
        }
        out
    }

    #[test]
    fn soft_limiter_is_transparent_below_knee_and_caps_overload() {
        let lim = SoftLimiter::default();
        assert_eq!(lim.process_sample(0.5), 0.5);
        assert_eq!(lim.process_sample(-0.8), -0.8);

        let gentle = lim.process_sample(0.95);
        assert!(gentle > LIMITER_KNEE_THRESHOLD && gentle < LIMITER_CEILING);

        let peak = lim.process_sample(5.0);
        assert!(peak > LIMITER_KNEE_THRESHOLD && peak <= LIMITER_CEILING);
        let neg_peak = lim.process_sample(-5.0);
        assert!((-LIMITER_CEILING..-LIMITER_KNEE_THRESHOLD).contains(&neg_peak));
    }

    #[test]
    fn mixes_multiple_tracks_with_volume_mute_ducking_and_limiting() {
        let mut voice_enc = OpusVoiceEncoder::new(
            10,
            AudioProfile::DEFAULT_VOICE_MONO,
            FrameDurationMode::Ms20,
        )
        .unwrap();
        let mut screen_enc = OpusVoiceEncoder::new(
            20,
            AudioProfile::DEFAULT_SCREEN_AUDIO,
            FrameDurationMode::Ms20,
        )
        .unwrap();

        let mut mixer = AudioMixer::new(
            FrameDurationMode::Ms20,
            JitterBufferConfig {
                initial_depth_frames: 1,
                ..JitterBufferConfig::default()
            },
        );
        let mut pkt_buf = [0u8; MAX_OPUS_PACKET_BYTES];
        let mut out = vec![0.0f32; mixer.expected_stereo_pcm_len()];

        // Push and mix 6 frames of loud voice + screen audio; verify limiting and ducking.
        for frame in 0..6 {
            let voice_pcm = tone(440.0, 0.85, 960, 1, frame * 960);
            let v_info = voice_enc.encode_frame(&voice_pcm, &mut pkt_buf).unwrap();
            mixer
                .push_packet(
                    v_info.header,
                    Bytes::copy_from_slice(&pkt_buf[..v_info.payload_len]),
                )
                .unwrap();

            let screen_pcm = tone(880.0, 0.6, 960, 2, frame * 960);
            let s_info = screen_enc.encode_frame(&screen_pcm, &mut pkt_buf).unwrap();
            mixer
                .push_packet(
                    s_info.header,
                    Bytes::copy_from_slice(&pkt_buf[..s_info.payload_len]),
                )
                .unwrap();

            // Boost voice to 200% so combined sum would exceed 1.0 without soft limiter.
            mixer.set_track_volume(10, 2.0);
            mixer.mix_frame(&mut out).unwrap();
        }

        let max_abs = out.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            max_abs <= LIMITER_CEILING,
            "master limiter must keep peak below ceiling (got {max_abs})"
        );
        assert!(mixer.track_activity(10).unwrap().speaking);
        assert!(
            mixer.current_ducking_gain < 0.7,
            "screen audio should duck while friend is speaking (gain={})",
            mixer.current_ducking_gain
        );

        // Muting both tracks produces complete silence.
        mixer.set_track_muted(10, true);
        mixer.set_track_muted(20, true);
        let voice_pcm = tone(440.0, 0.85, 960, 1, 6 * 960);
        let v_info = voice_enc.encode_frame(&voice_pcm, &mut pkt_buf).unwrap();
        mixer
            .push_packet(
                v_info.header,
                Bytes::copy_from_slice(&pkt_buf[..v_info.payload_len]),
            )
            .unwrap();
        mixer.mix_frame(&mut out).unwrap();
        assert!(out.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn corrupt_and_short_packets_do_not_silence_other_tracks_or_leak_scratch() {
        let mut good_enc = OpusVoiceEncoder::new(
            1,
            AudioProfile::DEFAULT_VOICE_STEREO,
            FrameDurationMode::Ms20,
        )
        .unwrap();
        let mut short_enc = OpusVoiceEncoder::new(
            2,
            AudioProfile::DEFAULT_VOICE_STEREO,
            FrameDurationMode::Ms10,
        )
        .unwrap();

        let mut mixer = AudioMixer::new(
            FrameDurationMode::Ms20,
            JitterBufferConfig {
                initial_depth_frames: 1,
                ..JitterBufferConfig::default()
            },
        );
        let mut pkt_buf = [0u8; MAX_OPUS_PACKET_BYTES];
        let mut out = vec![0.0f32; mixer.expected_stereo_pcm_len()];

        // 1. Track 1 sends valid audio while Track 3 sends invalid Opus garbage:
        //    mix_frame must succeed and preserve Track 1's audio.
        for frame in 0..4 {
            let pcm = tone(440.0, 0.5, 960, 2, frame * 960);
            let info = good_enc.encode_frame(&pcm, &mut pkt_buf).unwrap();
            mixer
                .push_packet(
                    info.header,
                    Bytes::copy_from_slice(&pkt_buf[..info.payload_len]),
                )
                .unwrap();

            let bad_hdr = AudioPacketHeader {
                flags: AudioPacketHeader::FLAG_STEREO,
                codec: entmoot_proto::media::AudioCodecId::Opus,
                track_id: 3,
                seq: frame as u32,
                timestamp_us: frame as u64 * 20_000,
            };
            mixer
                .push_packet(bad_hdr, Bytes::from_static(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF]))
                .unwrap();

            mixer.mix_frame(&mut out).unwrap();
        }
        assert!(
            compute_rms(&out) > 0.2,
            "corrupt packet on track 3 must not silence track 1"
        );

        // 2. Mute track 1, remove track 3, and feed a 10 ms packet on track 2 into the 20 ms mixer.
        //    Track 1 still decodes into decode_scratch before track 2, so the second 10 ms half
        //    of out must be zero-filled rather than leaking track 1's scratch audio.
        mixer.set_track_muted(1, true);
        mixer.remove_track(3);
        let good_pcm = tone(440.0, 0.7, 960, 2, 4 * 960);
        let good_info = good_enc.encode_frame(&good_pcm, &mut pkt_buf).unwrap();
        mixer
            .push_packet(
                good_info.header,
                Bytes::copy_from_slice(&pkt_buf[..good_info.payload_len]),
            )
            .unwrap();

        let short_pcm = tone(880.0, 0.5, 480, 2, 0);
        let short_info = short_enc.encode_frame(&short_pcm, &mut pkt_buf).unwrap();
        mixer
            .push_packet(
                short_info.header,
                Bytes::copy_from_slice(&pkt_buf[..short_info.payload_len]),
            )
            .unwrap();

        mixer.mix_frame(&mut out).unwrap();
        // Second 10 ms half (samples 480..960 stereo = floats 960..1920) must be exact zeros.
        assert!(
            out[480 * 2..].iter().all(|&s| s == 0.0),
            "short decoded frame must zero-fill trailing scratch samples"
        );
    }

    #[test]
    fn pre_speech_track_mute_and_volume_persist_when_track_activates() {
        let mut enc_muted = OpusVoiceEncoder::new(
            41,
            AudioProfile::DEFAULT_VOICE_MONO,
            FrameDurationMode::Ms20,
        )
        .unwrap();
        let mut enc_quiet = OpusVoiceEncoder::new(
            42,
            AudioProfile::DEFAULT_VOICE_MONO,
            FrameDurationMode::Ms20,
        )
        .unwrap();
        let mut mixer = AudioMixer::new(
            FrameDurationMode::Ms20,
            JitterBufferConfig {
                initial_depth_frames: 1,
                ..JitterBufferConfig::default()
            },
        );

        // Configure controls BEFORE either track has ever sent a packet.
        mixer.set_track_muted(41, true);
        mixer.set_track_volume(42, 0.25);

        let mut pkt_buf = [0u8; MAX_OPUS_PACKET_BYTES];
        let mut out = vec![0.0f32; mixer.expected_stereo_pcm_len()];

        // Only muted track 41 speaks: output must remain completely silent.
        for frame in 0..3 {
            let pcm = tone(440.0, 0.6, 960, 1, frame * 960);
            let info = enc_muted.encode_frame(&pcm, &mut pkt_buf).unwrap();
            mixer
                .push_packet(
                    info.header,
                    Bytes::copy_from_slice(&pkt_buf[..info.payload_len]),
                )
                .unwrap();
            mixer.mix_frame(&mut out).unwrap();
            assert!(
                out.iter().all(|&s| s == 0.0),
                "pre-muted track 41 must stay silent on first packet"
            );
        }

        // Now quiet track 42 speaks at 25% gain (input RMS ~0.42 -> output RMS ~0.105).
        for frame in 0..4 {
            let pcm = tone(440.0, 0.6, 960, 1, frame * 960);
            let info = enc_quiet.encode_frame(&pcm, &mut pkt_buf).unwrap();
            mixer
                .push_packet(
                    info.header,
                    Bytes::copy_from_slice(&pkt_buf[..info.payload_len]),
                )
                .unwrap();
            mixer.mix_frame(&mut out).unwrap();
        }
        let rms = compute_rms(&out);
        assert!(
            (0.05..0.18).contains(&rms),
            "pre-configured 25% volume must attenuate track 42 (got rms={rms})"
        );
    }

    #[test]
    fn a_muted_streams_missing_audio_is_not_loss_and_unmuting_brings_it_back() {
        let mut enc = OpusVoiceEncoder::new(
            5,
            AudioProfile::DEFAULT_SCREEN_AUDIO,
            FrameDurationMode::Ms10,
        )
        .unwrap();
        let mut mixer = AudioMixer::new(FrameDurationMode::Ms10, JitterBufferConfig::default());
        let mut pkt_buf = [0u8; MAX_OPUS_PACKET_BYTES];
        let mut out = vec![0.0f32; mixer.expected_stereo_pcm_len()];
        let mut offset = 0;
        // Encodes the stream's next 10 ms, whether or not the server sends it to us.
        let mut next_packet = || {
            let pcm = tone(440.0, 0.5, 480, 2, offset);
            offset += 480;
            let info = enc.encode_frame(&pcm, &mut pkt_buf).unwrap();
            let payload = Bytes::copy_from_slice(&pkt_buf[..info.payload_len]);
            (info.header, payload)
        };

        for _ in 0..10 {
            let (header, payload) = next_packet();
            mixer.push_packet(header, payload).unwrap();
            mixer.mix_frame(&mut out).unwrap();
        }
        assert!(compute_rms(&out) > 0.2);
        let concealed = mixer.track_stats(5).unwrap().packets_concealed;

        // A few packets still arrive after muting, then none.
        mixer.set_track_muted(5, true);
        for frame in 0..100 {
            let (header, payload) = next_packet();
            if frame < 3 {
                mixer.push_packet(header, payload).unwrap();
            }
            mixer.mix_frame(&mut out).unwrap();
            assert!(out.iter().all(|&s| s == 0.0));
        }

        mixer.set_track_muted(5, false);
        for _ in 0..10 {
            let (header, payload) = next_packet();
            mixer.push_packet(header, payload).unwrap();
            mixer.mix_frame(&mut out).unwrap();
        }
        assert!(compute_rms(&out) > 0.2);
        let stats = mixer.track_stats(5).unwrap();
        assert_eq!(stats.packets_concealed, concealed);
        assert_eq!(stats.packets_late, 0);
    }

    #[test]
    fn tracks_received_bytes_and_preserves_codec_info_across_dtx() {
        let mut enc = OpusVoiceEncoder::new(
            77,
            AudioProfile::DEFAULT_VOICE_STEREO,
            FrameDurationMode::Ms10,
        )
        .unwrap();
        let mut mixer = AudioMixer::new(FrameDurationMode::Ms10, JitterBufferConfig::default());
        let mut pkt_buf = [0u8; MAX_OPUS_PACKET_BYTES];

        let pcm = tone(440.0, 0.5, 480, 2, 0);
        let info = enc.encode_frame(&pcm, &mut pkt_buf).unwrap();
        mixer
            .push_packet(
                info.header,
                Bytes::copy_from_slice(&pkt_buf[..info.payload_len]),
            )
            .unwrap();

        let stats = mixer.track_stats(77).unwrap();
        assert_eq!(stats.bytes_received, info.payload_len as u64);
        let codec = mixer.track_codec_info(77).unwrap();
        assert_eq!(codec.channels, 2);
        assert_eq!(codec.frame_duration_us, 10_000);
        assert_eq!(codec.dtx, None);

        // A trailing DTX marker must not erase observed codec settings and marks DTX as seen.
        let dtx_hdr = enc.emit_dtx_marker();
        mixer.push_packet(dtx_hdr, Bytes::new()).unwrap();
        let codec_after = mixer.track_codec_info(77).unwrap();
        assert_eq!(codec_after.channels, 2);
        assert_eq!(codec_after.frame_duration_us, 10_000);
        assert_eq!(codec_after.dtx, Some(true));
    }
}
