//! 48 kHz Opus voice and screen-audio encoder/decoder wrappers backed by official Xiph `libopus`.

use std::ffi::{CStr, c_int};
use std::ptr::{self, NonNull};

use entmoot_proto::media::{AudioCodecId, AudioPacketHeader};
use opusic_sys as sys;
use thiserror::Error;

/// Internal audio engine sample rate (48 kHz fullband).
pub const SAMPLE_RATE: u32 = 48_000;

/// Maximum encoded Opus payload size that fits cleanly inside a single QUIC/UDP MTU datagram.
pub const MAX_OPUS_PACKET_BYTES: usize = 1_276;

/// Supported low-latency Opus frame durations at 48 kHz.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameDurationMode {
    /// 10 ms frame (480 samples per channel) — default low-latency voice & screen audio mode.
    Ms10,
    /// 20 ms frame (960 samples per channel) — lower packet-rate mode.
    Ms20,
}

impl FrameDurationMode {
    /// Number of PCM samples per channel in one frame at 48 kHz.
    pub const fn samples_per_channel(self) -> usize {
        match self {
            Self::Ms10 => 480,
            Self::Ms20 => 960,
        }
    }

    /// Frame duration in microseconds.
    pub const fn duration_us(self) -> u64 {
        match self {
            Self::Ms10 => 10_000,
            Self::Ms20 => 20_000,
        }
    }

    const fn to_opus_framesize(self) -> c_int {
        match self {
            Self::Ms10 => sys::OPUS_FRAMESIZE_10_MS,
            Self::Ms20 => sys::OPUS_FRAMESIZE_20_MS,
        }
    }
}

/// High-level encoding profile for voice microphones or attached screen/game audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioProfile {
    /// Fullband mono microphone voice (default 128 kbps, VoIP profile, FEC + DTX).
    VoiceMono {
        /// Target bitrate in kbps (clamped to `16..=510`).
        bitrate_kbps: u32,
    },
    /// Fullband stereo microphone / studio voice (default 192 kbps, Audio profile, FEC + DTX).
    VoiceStereo {
        /// Target bitrate in kbps (clamped to `16..=510`, so the lowest voice channel cap
        /// applies to stereo voice too).
        bitrate_kbps: u32,
    },
    /// Full-spectrum stereo screen/game audio (default 256 kbps, Music signal hint, no DTX).
    ScreenAudio {
        /// Target bitrate in kbps (clamped to `64..=510`).
        bitrate_kbps: u32,
    },
}

impl AudioProfile {
    /// Default mono microphone profile (128 kbps fullband).
    pub const DEFAULT_VOICE_MONO: Self = Self::VoiceMono { bitrate_kbps: 128 };
    /// Default stereo microphone profile (192 kbps fullband).
    pub const DEFAULT_VOICE_STEREO: Self = Self::VoiceStereo { bitrate_kbps: 192 };
    /// Default stereo game/application audio profile (256 kbps fullband).
    pub const DEFAULT_SCREEN_AUDIO: Self = Self::ScreenAudio { bitrate_kbps: 256 };

    /// Number of input channels expected by this profile (`1` or `2`).
    pub const fn channels(self) -> usize {
        match self {
            Self::VoiceMono { .. } => 1,
            Self::VoiceStereo { .. } | Self::ScreenAudio { .. } => 2,
        }
    }

    /// True if this profile encodes stereo audio.
    pub const fn is_stereo(self) -> bool {
        self.channels() == 2
    }

    /// True if this profile represents screen/application audio rather than a voice mic.
    pub const fn is_screen_audio(self) -> bool {
        matches!(self, Self::ScreenAudio { .. })
    }

    const fn opus_application(self) -> c_int {
        match self {
            Self::VoiceMono { .. } => sys::OPUS_APPLICATION_VOIP,
            Self::VoiceStereo { .. } | Self::ScreenAudio { .. } => sys::OPUS_APPLICATION_AUDIO,
        }
    }

    const fn opus_signal(self) -> c_int {
        match self {
            Self::VoiceMono { .. } => sys::OPUS_SIGNAL_VOICE,
            Self::VoiceStereo { .. } => sys::OPUS_AUTO,
            Self::ScreenAudio { .. } => sys::OPUS_SIGNAL_MUSIC,
        }
    }

    const fn clamped_bitrate_bps(self) -> c_int {
        let kbps = match self {
            Self::VoiceMono { bitrate_kbps } => clamp_u32(bitrate_kbps, 16, 510),
            Self::VoiceStereo { bitrate_kbps } => clamp_u32(bitrate_kbps, 16, 510),
            Self::ScreenAudio { bitrate_kbps } => clamp_u32(bitrate_kbps, 64, 510),
        };
        (kbps * 1000) as c_int
    }
}

const fn clamp_u32(v: u32, min: u32, max: u32) -> u32 {
    if v < min {
        min
    } else if v > max {
        max
    } else {
        v
    }
}

/// Errors produced by `libopus` encoding, decoding, or PCM buffer validation.
#[derive(Debug, Error)]
pub enum AudioError {
    /// `libopus` returned a negative error code.
    #[error("libopus error ({code}): {message}")]
    Opus {
        /// Raw negative `OPUS_*` status code.
        code: c_int,
        /// Human-readable error description from `opus_strerror`.
        message: &'static str,
    },
    /// Caller supplied a PCM slice whose length did not match `frame_samples * channels`.
    #[error("invalid PCM frame length: expected {expected} samples, got {actual}")]
    InvalidFrameLength {
        /// Expected interleaved float sample count.
        expected: usize,
        /// Actual slice length supplied.
        actual: usize,
    },
    /// Caller supplied an empty or oversized output packet buffer.
    #[error("invalid output packet buffer length: {0}")]
    InvalidPacketBuffer(usize),
}

fn opus_err(code: c_int) -> AudioError {
    // SAFETY: `opus_strerror` returns a static null-terminated ASCII string for any error code.
    let msg = unsafe {
        let ptr = sys::opus_strerror(code);
        if ptr.is_null() {
            "unknown libopus error"
        } else {
            CStr::from_ptr(ptr).to_str().unwrap_or("libopus error")
        }
    };
    AudioError::Opus { code, message: msg }
}

fn check_opus_ok(code: c_int) -> Result<(), AudioError> {
    if code == sys::OPUS_OK {
        Ok(())
    } else {
        Err(opus_err(code))
    }
}

/// Metadata returned after encoding a single audio frame into a caller-supplied byte buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodedFrameInfo {
    /// Binary wire header ready to prepend before sending over a QUIC datagram.
    pub header: AudioPacketHeader,
    /// Number of Opus payload bytes written into `out_buf`.
    pub payload_len: usize,
    /// True if Opus DTX emitted a comfort-noise / silence packet (1–2 bytes).
    pub is_dtx: bool,
}

/// Opus audio bandwidth (RFC 6716 §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpusBandwidth {
    /// 4 kHz audio bandwidth (8 kHz effective sample rate).
    Narrowband,
    /// 6 kHz audio bandwidth (12 kHz effective sample rate).
    Mediumband,
    /// 8 kHz audio bandwidth (16 kHz effective sample rate).
    Wideband,
    /// 12 kHz audio bandwidth (24 kHz effective sample rate).
    SuperWideband,
    /// 20 kHz audio bandwidth (48 kHz effective sample rate).
    Fullband,
}

impl OpusBandwidth {
    /// Effective audio sample rate in Hz for this bandwidth.
    pub const fn sample_rate_hz(self) -> u32 {
        match self {
            Self::Narrowband => 8_000,
            Self::Mediumband => 12_000,
            Self::Wideband => 16_000,
            Self::SuperWideband => 24_000,
            Self::Fullband => 48_000,
        }
    }
}

/// Opus internal coding mode parsed from a packet's TOC byte (RFC 6716 §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpusMode {
    /// Speech-oriented linear prediction mode.
    Silk,
    /// Combined SILK (low band) and CELT (high band) mode.
    Hybrid,
    /// Full-band transform coding mode (used for music and high-bitrate stereo audio).
    Celt,
}

/// Codec settings of an outgoing or incoming audio track, for voice diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioTrackCodecInfo {
    /// Wire codec identifier (`Opus`).
    pub codec: AudioCodecId,
    /// Audio bandwidth (e.g. `Fullband` = 48 kHz).
    pub bandwidth: OpusBandwidth,
    /// Channel count (`1` = mono, `2` = stereo).
    pub channels: u8,
    /// Frame duration in microseconds (e.g. `10_000` for 10 ms, `20_000` for 20 ms).
    pub frame_duration_us: u32,
    /// Opus internal coding mode (`SILK`, `Hybrid`, or `CELT`), when observed from a packet.
    pub opus_mode: Option<OpusMode>,
    /// Configured target bitrate in kbps (`Some` for local encoders, `None` for remote tracks).
    pub target_bitrate_kbps: Option<u32>,
    /// Whether Opus in-band FEC is enabled (`Some` for local encoders).
    pub inband_fec: Option<bool>,
    /// Whether Opus DTX is enabled (`Some` for local encoders, or `Some(true)` once observed on
    /// a remote track).
    pub dtx: Option<bool>,
}

/// Parses an Opus packet's Table of Contents (TOC) byte (RFC 6716 §3.1, Table 2), returning
/// `(mode, bandwidth, channels, frame_duration_us)`.
pub(crate) const fn parse_opus_toc(toc: u8) -> (OpusMode, OpusBandwidth, u8, u32) {
    let channels = if (toc & 0x04) != 0 { 2 } else { 1 };
    let config = toc >> 3;
    let (mode, bandwidth, frame_duration_us) = match config {
        0 => (OpusMode::Silk, OpusBandwidth::Narrowband, 10_000),
        1 => (OpusMode::Silk, OpusBandwidth::Narrowband, 20_000),
        2 => (OpusMode::Silk, OpusBandwidth::Narrowband, 40_000),
        3 => (OpusMode::Silk, OpusBandwidth::Narrowband, 60_000),
        4 => (OpusMode::Silk, OpusBandwidth::Mediumband, 10_000),
        5 => (OpusMode::Silk, OpusBandwidth::Mediumband, 20_000),
        6 => (OpusMode::Silk, OpusBandwidth::Mediumband, 40_000),
        7 => (OpusMode::Silk, OpusBandwidth::Mediumband, 60_000),
        8 => (OpusMode::Silk, OpusBandwidth::Wideband, 10_000),
        9 => (OpusMode::Silk, OpusBandwidth::Wideband, 20_000),
        10 => (OpusMode::Silk, OpusBandwidth::Wideband, 40_000),
        11 => (OpusMode::Silk, OpusBandwidth::Wideband, 60_000),
        12 => (OpusMode::Hybrid, OpusBandwidth::SuperWideband, 10_000),
        13 => (OpusMode::Hybrid, OpusBandwidth::SuperWideband, 20_000),
        14 => (OpusMode::Hybrid, OpusBandwidth::Fullband, 10_000),
        15 => (OpusMode::Hybrid, OpusBandwidth::Fullband, 20_000),
        16 => (OpusMode::Celt, OpusBandwidth::Narrowband, 2_500),
        17 => (OpusMode::Celt, OpusBandwidth::Narrowband, 5_000),
        18 => (OpusMode::Celt, OpusBandwidth::Narrowband, 10_000),
        19 => (OpusMode::Celt, OpusBandwidth::Narrowband, 20_000),
        20 => (OpusMode::Celt, OpusBandwidth::Wideband, 2_500),
        21 => (OpusMode::Celt, OpusBandwidth::Wideband, 5_000),
        22 => (OpusMode::Celt, OpusBandwidth::Wideband, 10_000),
        23 => (OpusMode::Celt, OpusBandwidth::Wideband, 20_000),
        24 => (OpusMode::Celt, OpusBandwidth::SuperWideband, 2_500),
        25 => (OpusMode::Celt, OpusBandwidth::SuperWideband, 5_000),
        26 => (OpusMode::Celt, OpusBandwidth::SuperWideband, 10_000),
        27 => (OpusMode::Celt, OpusBandwidth::SuperWideband, 20_000),
        28 => (OpusMode::Celt, OpusBandwidth::Fullband, 2_500),
        29 => (OpusMode::Celt, OpusBandwidth::Fullband, 5_000),
        30 => (OpusMode::Celt, OpusBandwidth::Fullband, 10_000),
        _ => (OpusMode::Celt, OpusBandwidth::Fullband, 20_000),
    };
    (mode, bandwidth, channels, frame_duration_us)
}

/// Inspects a non-DTX audio datagram's header and payload to extract its live codec settings.
///
/// Returns `None` for DTX silence markers or comfort-noise packets (`<= 2` bytes), which do not
/// carry a full speech/music frame header.
pub fn inspect_audio_packet(
    header: AudioPacketHeader,
    payload: &[u8],
) -> Option<AudioTrackCodecInfo> {
    if (header.flags & AudioPacketHeader::FLAG_DTX) != 0 || payload.len() <= 2 {
        return None;
    }
    match header.codec {
        AudioCodecId::Opus => {
            let (mode, bandwidth, channels, frame_duration_us) = parse_opus_toc(payload[0]);
            Some(AudioTrackCodecInfo {
                codec: AudioCodecId::Opus,
                bandwidth,
                channels,
                frame_duration_us,
                opus_mode: Some(mode),
                target_bitrate_kbps: None,
                inband_fec: None,
                dtx: None,
            })
        }
    }
}

/// Stateful 48 kHz Opus encoder producing packet headers and raw Opus payloads.
pub struct OpusVoiceEncoder {
    raw: NonNull<sys::OpusEncoder>,
    profile: AudioProfile,
    frame_mode: FrameDurationMode,
    bitrate_kbps: u32,
    last_bandwidth: Option<OpusBandwidth>,
    last_opus_mode: Option<OpusMode>,
    track_id: u32,
    next_seq: u32,
    timestamp_us: u64,
}

// SAFETY: `libopus` `OpusEncoder` holds self-contained state with no thread-local affinity.
unsafe impl Send for OpusVoiceEncoder {}

impl Drop for OpusVoiceEncoder {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `opus_encoder_create` and is destroyed exactly once.
        unsafe { sys::opus_encoder_destroy(self.raw.as_ptr()) };
    }
}

impl OpusVoiceEncoder {
    /// Creates a new 48 kHz Opus encoder configured for `profile` and `frame_mode`.
    pub fn new(
        track_id: u32,
        profile: AudioProfile,
        frame_mode: FrameDurationMode,
    ) -> Result<Self, AudioError> {
        let mut err: c_int = 0;
        // SAFETY: Valid sample rate (48 kHz), channels (1 or 2), and application enum.
        let ptr = unsafe {
            sys::opus_encoder_create(
                SAMPLE_RATE as i32,
                profile.channels() as c_int,
                profile.opus_application(),
                &mut err,
            )
        };
        check_opus_ok(err)?;
        let raw = NonNull::new(ptr).ok_or_else(|| opus_err(sys::OPUS_ALLOC_FAIL))?;

        let bitrate_bps = profile.clamped_bitrate_bps();
        let mut enc = Self {
            raw,
            profile,
            frame_mode,
            bitrate_kbps: (bitrate_bps / 1_000) as u32,
            last_bandwidth: None,
            last_opus_mode: None,
            track_id,
            next_seq: 0,
            timestamp_us: 0,
        };

        let (dtx, expected_loss) = match profile {
            AudioProfile::VoiceMono { .. } | AudioProfile::VoiceStereo { .. } => (1, 5),
            AudioProfile::ScreenAudio { .. } => (0, 2),
        };

        enc.ctl_set(sys::OPUS_SET_BITRATE_REQUEST, bitrate_bps)?;
        enc.ctl_set(sys::OPUS_SET_COMPLEXITY_REQUEST, 10)?;
        enc.ctl_set(sys::OPUS_SET_VBR_REQUEST, 1)?;
        enc.ctl_set(
            sys::OPUS_SET_MAX_BANDWIDTH_REQUEST,
            sys::OPUS_BANDWIDTH_FULLBAND,
        )?;
        enc.ctl_set(sys::OPUS_SET_SIGNAL_REQUEST, profile.opus_signal())?;
        enc.ctl_set(sys::OPUS_SET_INBAND_FEC_REQUEST, 1)?;
        enc.ctl_set(sys::OPUS_SET_PACKET_LOSS_PERC_REQUEST, expected_loss)?;
        enc.ctl_set(sys::OPUS_SET_DTX_REQUEST, dtx)?;
        enc.ctl_set(
            sys::OPUS_SET_EXPERT_FRAME_DURATION_REQUEST,
            frame_mode.to_opus_framesize(),
        )?;

        Ok(enc)
    }

    /// Returns the expected interleaved `f32` PCM slice length for [`Self::encode_frame`].
    pub const fn expected_pcm_len(&self) -> usize {
        self.frame_mode.samples_per_channel() * self.profile.channels()
    }

    /// Updates the target Opus bitrate at runtime (clamped to `16..=510` kbps).
    pub fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), AudioError> {
        let clamped = clamp_u32(bitrate_kbps, 16, 510);
        self.ctl_set(sys::OPUS_SET_BITRATE_REQUEST, (clamped * 1000) as c_int)?;
        self.bitrate_kbps = clamped;
        Ok(())
    }

    /// Returns the encoder's current codec settings (including live observed Opus mode and
    /// bandwidth once a non-DTX frame has been encoded).
    pub const fn codec_info(&self) -> AudioTrackCodecInfo {
        AudioTrackCodecInfo {
            codec: AudioCodecId::Opus,
            bandwidth: match self.last_bandwidth {
                Some(b) => b,
                None => OpusBandwidth::Fullband,
            },
            channels: self.profile.channels() as u8,
            frame_duration_us: self.frame_mode.duration_us() as u32,
            opus_mode: self.last_opus_mode,
            target_bitrate_kbps: Some(self.bitrate_kbps),
            inband_fec: Some(true),
            dtx: Some(!self.profile.is_screen_audio()),
        }
    }

    /// Updates the SFU-assigned track ID stamped into outgoing packet headers.
    pub fn set_track_id(&mut self, track_id: u32) {
        self.track_id = track_id;
    }

    /// Emits a zero-payload DTX end-of-speech header (`FLAG_DTX`) and advances the packet
    /// sequence number and media timestamp by one frame so receivers return to idle buffering
    /// cleanly without running PLC or inflating jitter buffer depth.
    pub fn emit_dtx_marker(&mut self) -> AudioPacketHeader {
        let mut flags = AudioPacketHeader::FLAG_DTX;
        if self.profile.is_stereo() {
            flags |= AudioPacketHeader::FLAG_STEREO;
        }
        if self.profile.is_screen_audio() {
            flags |= AudioPacketHeader::FLAG_SCREEN_AUDIO;
        }
        let header = AudioPacketHeader {
            flags,
            codec: AudioCodecId::Opus,
            track_id: self.track_id,
            seq: self.next_seq,
            timestamp_us: self.timestamp_us,
        };
        self.next_seq = self.next_seq.wrapping_add(1);
        self.timestamp_us = self
            .timestamp_us
            .wrapping_add(self.frame_mode.duration_us());
        header
    }

    /// Advances the media capture timestamp by one frame during gated/muted silence without
    /// consuming a packet sequence number.
    pub fn advance_silence_timestamp(&mut self) {
        self.timestamp_us = self
            .timestamp_us
            .wrapping_add(self.frame_mode.duration_us());
    }

    /// Encodes one interleaved `f32` PCM frame into `out_buf` without allocating.
    pub fn encode_frame(
        &mut self,
        pcm: &[f32],
        out_buf: &mut [u8],
    ) -> Result<EncodedFrameInfo, AudioError> {
        let expected = self.expected_pcm_len();
        if pcm.len() != expected {
            return Err(AudioError::InvalidFrameLength {
                expected,
                actual: pcm.len(),
            });
        }
        let max_bytes = i32::try_from(out_buf.len())
            .map_err(|_| AudioError::InvalidPacketBuffer(out_buf.len()))?;
        if max_bytes == 0 {
            return Err(AudioError::InvalidPacketBuffer(0));
        }

        let frame_size = self.frame_mode.samples_per_channel() as c_int;
        // SAFETY: `pcm` has exact length `frame_size * channels` and `out_buf` is valid for `max_bytes`.
        let encoded = unsafe {
            sys::opus_encode_float(
                self.raw.as_ptr(),
                pcm.as_ptr(),
                frame_size,
                out_buf.as_mut_ptr(),
                max_bytes,
            )
        };
        if encoded < 0 {
            return Err(opus_err(encoded));
        }
        let payload_len = encoded as usize;

        let is_dtx = payload_len <= 2;
        if !is_dtx && payload_len > 0 {
            let (mode, bandwidth, _, _) = parse_opus_toc(out_buf[0]);
            self.last_opus_mode = Some(mode);
            self.last_bandwidth = Some(bandwidth);
        }
        let mut flags = 0u8;
        if self.profile.is_stereo() {
            flags |= AudioPacketHeader::FLAG_STEREO;
        }
        if self.profile.is_screen_audio() {
            flags |= AudioPacketHeader::FLAG_SCREEN_AUDIO;
        }
        if is_dtx {
            flags |= AudioPacketHeader::FLAG_DTX;
        }

        let header = AudioPacketHeader {
            flags,
            codec: AudioCodecId::Opus,
            track_id: self.track_id,
            seq: self.next_seq,
            timestamp_us: self.timestamp_us,
        };

        self.next_seq = self.next_seq.wrapping_add(1);
        self.timestamp_us = self
            .timestamp_us
            .wrapping_add(self.frame_mode.duration_us());

        Ok(EncodedFrameInfo {
            header,
            payload_len,
            is_dtx,
        })
    }

    fn ctl_set(&mut self, request: c_int, value: c_int) -> Result<(), AudioError> {
        // SAFETY: All `OPUS_SET_*` requests used here take a single `c_int` argument.
        let rc = unsafe { sys::opus_encoder_ctl(self.raw.as_ptr(), request, value) };
        check_opus_ok(rc)
    }
}

/// Stateful 48 kHz stereo Opus decoder supporting normal decode, in-band FEC recovery, and PLC.
///
/// Decodes both mono and stereo Opus packets directly into interleaved stereo `f32` PCM so all
/// remote tracks enter the mixer in a uniform stereo format.
pub struct OpusVoiceDecoder {
    raw: NonNull<sys::OpusDecoder>,
    frame_mode: FrameDurationMode,
}

// SAFETY: `libopus` `OpusDecoder` holds self-contained state with no thread-local affinity.
unsafe impl Send for OpusVoiceDecoder {}

impl Drop for OpusVoiceDecoder {
    fn drop(&mut self) {
        // SAFETY: `self.raw` was allocated by `opus_decoder_create` and is destroyed exactly once.
        unsafe { sys::opus_decoder_destroy(self.raw.as_ptr()) };
    }
}

impl OpusVoiceDecoder {
    /// Creates a new 48 kHz stereo Opus decoder for `frame_mode`.
    pub fn new(frame_mode: FrameDurationMode) -> Result<Self, AudioError> {
        let mut err: c_int = 0;
        // SAFETY: Valid 48 kHz stereo configuration.
        let ptr = unsafe { sys::opus_decoder_create(SAMPLE_RATE as i32, 2, &mut err) };
        check_opus_ok(err)?;
        let raw = NonNull::new(ptr).ok_or_else(|| opus_err(sys::OPUS_ALLOC_FAIL))?;
        Ok(Self { raw, frame_mode })
    }

    /// Expected length of the interleaved stereo `f32` output buffer (`samples_per_channel * 2`).
    pub const fn expected_stereo_pcm_len(&self) -> usize {
        self.frame_mode.samples_per_channel() * 2
    }

    /// Decodes a normal Opus packet into interleaved stereo `f32` PCM.
    pub fn decode(
        &mut self,
        packet: &[u8],
        out_stereo_pcm: &mut [f32],
    ) -> Result<usize, AudioError> {
        self.decode_inner(Some(packet), out_stereo_pcm, false)
    }

    /// Recovers a lost frame using in-band FEC data embedded inside the subsequent packet (`seq + 1`).
    pub fn decode_fec(
        &mut self,
        next_packet: &[u8],
        out_stereo_pcm: &mut [f32],
    ) -> Result<usize, AudioError> {
        self.decode_inner(Some(next_packet), out_stereo_pcm, true)
    }

    /// Generates a packet-loss concealment (PLC) stereo frame when neither the packet nor FEC arrived.
    pub fn conceal(&mut self, out_stereo_pcm: &mut [f32]) -> Result<usize, AudioError> {
        self.decode_inner(None, out_stereo_pcm, false)
    }

    fn decode_inner(
        &mut self,
        packet: Option<&[u8]>,
        out_stereo_pcm: &mut [f32],
        decode_fec: bool,
    ) -> Result<usize, AudioError> {
        let expected = self.expected_stereo_pcm_len();
        if out_stereo_pcm.len() != expected {
            return Err(AudioError::InvalidFrameLength {
                expected,
                actual: out_stereo_pcm.len(),
            });
        }

        let (data_ptr, data_len) = match packet {
            Some(pkt) => {
                let len = i32::try_from(pkt.len())
                    .map_err(|_| AudioError::InvalidPacketBuffer(pkt.len()))?;
                (pkt.as_ptr(), len)
            }
            None => (ptr::null(), 0),
        };
        let frame_size = self.frame_mode.samples_per_channel() as c_int;

        // SAFETY: `out_stereo_pcm` has exact capacity `frame_size * 2` floats; `data_ptr` is
        // either null (PLC) or valid for `data_len` bytes.
        let decoded = unsafe {
            sys::opus_decode_float(
                self.raw.as_ptr(),
                data_ptr,
                data_len,
                out_stereo_pcm.as_mut_ptr(),
                frame_size,
                c_int::from(decode_fec),
            )
        };
        if decoded < 0 {
            return Err(opus_err(decoded));
        }
        Ok(decoded as usize)
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::*;

    fn sine_wave(freq_hz: f32, samples: usize, channels: usize, phase_offset: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(samples * channels);
        for i in 0..samples {
            let t = (phase_offset + i) as f32 / SAMPLE_RATE as f32;
            let s = (TAU * freq_hz * t).sin() * 0.5;
            if channels == 1 {
                out.push(s);
            } else {
                out.push(s);
                out.push(-s);
            }
        }
        out
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
        (sum_sq / samples.len() as f32).sqrt()
    }

    #[test]
    fn mono_and_stereo_opus_roundtrip_to_stereo_pcm() {
        for frame_mode in [FrameDurationMode::Ms10, FrameDurationMode::Ms20] {
            let samples = frame_mode.samples_per_channel();
            for profile in [
                AudioProfile::DEFAULT_VOICE_MONO,
                AudioProfile::DEFAULT_VOICE_STEREO,
                AudioProfile::DEFAULT_SCREEN_AUDIO,
            ] {
                let mut enc = OpusVoiceEncoder::new(7, profile, frame_mode).unwrap();
                let mut dec = OpusVoiceDecoder::new(frame_mode).unwrap();
                let mut packet = [0u8; MAX_OPUS_PACKET_BYTES];
                let mut decoded = vec![0.0f32; dec.expected_stereo_pcm_len()];

                let mut last_rms = 0.0;
                for frame in 0..5 {
                    let pcm = sine_wave(440.0, samples, profile.channels(), frame * samples);
                    let info = enc.encode_frame(&pcm, &mut packet).unwrap();
                    assert_eq!(info.header.track_id, 7);
                    assert_eq!(info.header.seq, frame as u32);
                    assert_eq!(
                        info.header.timestamp_us,
                        frame as u64 * frame_mode.duration_us()
                    );
                    assert!(info.payload_len > 2);

                    let decoded_samples = dec
                        .decode(&packet[..info.payload_len], &mut decoded)
                        .unwrap();
                    assert_eq!(decoded_samples, samples);
                    last_rms = rms(&decoded);
                }

                assert!(
                    last_rms > 0.2,
                    "decoded 440 Hz tone for {profile:?} ({frame_mode:?}) should retain strong RMS energy (got {last_rms})"
                );
            }
        }
    }

    #[test]
    fn fec_and_plc_produce_valid_frames_on_packet_loss() {
        let mut enc =
            OpusVoiceEncoder::new(1, AudioProfile::DEFAULT_VOICE_MONO, FrameDurationMode::Ms20)
                .unwrap();
        let mut dec = OpusVoiceDecoder::new(FrameDurationMode::Ms20).unwrap();
        let mut pkt_a = [0u8; MAX_OPUS_PACKET_BYTES];
        let mut pkt_b = [0u8; MAX_OPUS_PACKET_BYTES];
        let mut decoded = vec![0.0f32; dec.expected_stereo_pcm_len()];

        for frame in 0..3 {
            let pcm = sine_wave(300.0, 960, 1, frame * 960);
            let info = enc.encode_frame(&pcm, &mut pkt_a).unwrap();
            dec.decode(&pkt_a[..info.payload_len], &mut decoded)
                .unwrap();
        }

        let pcm3 = sine_wave(300.0, 960, 1, 3 * 960);
        let _dropped = enc.encode_frame(&pcm3, &mut pkt_a).unwrap();
        let pcm4 = sine_wave(300.0, 960, 1, 4 * 960);
        let arrived = enc.encode_frame(&pcm4, &mut pkt_b).unwrap();

        let fec_samples = dec
            .decode_fec(&pkt_b[..arrived.payload_len], &mut decoded)
            .unwrap();
        assert_eq!(fec_samples, 960);

        let normal_samples = dec
            .decode(&pkt_b[..arrived.payload_len], &mut decoded)
            .unwrap();
        assert_eq!(normal_samples, 960);

        let plc_samples = dec.conceal(&mut decoded).unwrap();
        assert_eq!(plc_samples, 960);
        assert!(rms(&decoded) > 0.05);
    }

    #[test]
    fn parse_opus_toc_matches_rfc_6716_table() {
        // SILK Narrowband 10 ms mono (config 0, s=0)
        assert_eq!(
            parse_opus_toc(0 << 3),
            (OpusMode::Silk, OpusBandwidth::Narrowband, 1, 10_000)
        );
        // SILK Wideband 20 ms stereo (config 9, s=1)
        assert_eq!(
            parse_opus_toc((9 << 3) | 0x04),
            (OpusMode::Silk, OpusBandwidth::Wideband, 2, 20_000)
        );
        // Hybrid Fullband 10 ms mono (config 14, s=0)
        assert_eq!(
            parse_opus_toc(14 << 3),
            (OpusMode::Hybrid, OpusBandwidth::Fullband, 1, 10_000)
        );
        // CELT Fullband 2.5 ms stereo (config 28, s=1)
        assert_eq!(
            parse_opus_toc((28 << 3) | 0x04),
            (OpusMode::Celt, OpusBandwidth::Fullband, 2, 2_500)
        );
        // CELT Fullband 10 ms stereo (config 30, s=1)
        assert_eq!(
            parse_opus_toc((30 << 3) | 0x04),
            (OpusMode::Celt, OpusBandwidth::Fullband, 2, 10_000)
        );
        // CELT Fullband 20 ms mono (config 31, s=0)
        assert_eq!(
            parse_opus_toc(31 << 3),
            (OpusMode::Celt, OpusBandwidth::Fullband, 1, 20_000)
        );
    }

    #[test]
    fn inspect_audio_packet_and_encoder_codec_info_match_encoded_frames() {
        let mut buf = [0u8; MAX_OPUS_PACKET_BYTES];

        for frame_mode in [FrameDurationMode::Ms10, FrameDurationMode::Ms20] {
            let samples = frame_mode.samples_per_channel();
            for profile in [
                AudioProfile::DEFAULT_VOICE_MONO,
                AudioProfile::DEFAULT_VOICE_STEREO,
                AudioProfile::DEFAULT_SCREEN_AUDIO,
            ] {
                let mut enc = OpusVoiceEncoder::new(7, profile, frame_mode).unwrap();
                let before = enc.codec_info();
                assert_eq!(before.codec, AudioCodecId::Opus);
                assert_eq!(before.channels, profile.channels() as u8);
                assert_eq!(before.frame_duration_us, frame_mode.duration_us() as u32);
                assert_eq!(before.inband_fec, Some(true));
                assert_eq!(before.dtx, Some(!profile.is_screen_audio()));
                assert_eq!(before.opus_mode, None);

                let pcm = sine_wave(440.0, samples, profile.channels(), 0);
                let info = enc.encode_frame(&pcm, &mut buf).unwrap();
                let observed = inspect_audio_packet(info.header, &buf[..info.payload_len])
                    .expect("non-DTX packet should parse codec info");
                assert_eq!(observed.codec, AudioCodecId::Opus);
                assert_eq!(observed.bandwidth, OpusBandwidth::Fullband);
                assert_eq!(observed.bandwidth.sample_rate_hz(), SAMPLE_RATE);
                assert_eq!(observed.channels, profile.channels() as u8);
                assert_eq!(observed.frame_duration_us, frame_mode.duration_us() as u32);
                assert!(observed.opus_mode.is_some());

                let after = enc.codec_info();
                assert_eq!(after.opus_mode, observed.opus_mode);
                assert_eq!(after.bandwidth, observed.bandwidth);
            }
        }

        // Runtime bitrate update is reflected in codec_info, and DTX packets return None.
        let mut enc = OpusVoiceEncoder::new(
            1,
            AudioProfile::VoiceStereo { bitrate_kbps: 192 },
            FrameDurationMode::Ms10,
        )
        .unwrap();
        enc.set_bitrate_kbps(96).unwrap();
        assert_eq!(enc.codec_info().target_bitrate_kbps, Some(96));
        let dtx_hdr = enc.emit_dtx_marker();
        assert_eq!(inspect_audio_packet(dtx_hdr, &[]), None);
    }
}
