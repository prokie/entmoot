//! Audio clip decoding and resampling for soundboard playback.
//!
//! Decodes common audio formats (MP3, WAV, OGG/Vorbis, FLAC) into 48 kHz interleaved stereo
//! `f32` PCM ready for [`crate::SoundPlayer::play_soundboard`], enforcing the soundboard size
//! and duration limits defined in [`entmoot_proto`].

use std::io::{Cursor, ErrorKind};
use std::sync::Arc;

use entmoot_proto::{MAX_SOUNDBOARD_DURATION_MS, MAX_SOUNDBOARD_FILE_BYTES};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use thiserror::Error;

use crate::codec::SAMPLE_RATE;
use crate::mixer::SoftLimiter;

/// Minimum accepted source sample rate in Hz.
const MIN_SOURCE_SAMPLE_RATE: u32 = 8_000;
/// Maximum accepted source sample rate in Hz.
const MAX_SOURCE_SAMPLE_RATE: u32 = 384_000;

/// Supported audio file extensions for soundboard file pickers and format hints.
pub const SUPPORTED_CLIP_EXTENSIONS: &[&str] = &["mp3", "wav", "ogg", "flac"];

/// A decoded soundboard clip normalized to 48 kHz interleaved stereo `f32` PCM.
#[derive(Debug, Clone)]
pub struct DecodedAudioClip {
    /// Interleaved stereo `f32` PCM samples at [`SAMPLE_RATE`] (48 kHz).
    pub samples: Arc<[f32]>,
    /// Clip duration in milliseconds (`1..=MAX_SOUNDBOARD_DURATION_MS`).
    pub duration_ms: u32,
}

/// Errors produced when decoding or validating an audio clip.
#[derive(Debug, Error)]
pub enum ClipDecodeError {
    /// Encoded file exceeds [`MAX_SOUNDBOARD_FILE_BYTES`].
    #[error("audio file is too large ({size} bytes; max {max} bytes)")]
    FileTooLarge { size: u64, max: u64 },
    /// Container or codec is not supported or could not be recognized.
    #[error("unsupported audio format: {0}")]
    UnsupportedFormat(String),
    /// Container has no decodable audio track.
    #[error("file contains no supported audio track")]
    NoAudioTrack,
    /// Decoded sample rate is outside the supported range.
    #[error("unsupported sample rate: {0} Hz")]
    InvalidSampleRate(u32),
    /// File decoded zero audio samples.
    #[error("audio file contains no audio samples")]
    EmptyAudio,
    /// Clip duration exceeds [`MAX_SOUNDBOARD_DURATION_MS`].
    #[error("audio clip is too long ({duration_ms} ms; max {max_ms} ms)")]
    TooLong { duration_ms: u32, max_ms: u32 },
    /// Decoder failed while reading audio frames.
    #[error("failed to decode audio: {0}")]
    DecodeFailed(String),
}

/// Decodes raw audio bytes (MP3, WAV, OGG/Vorbis, or FLAC) into 48 kHz interleaved stereo PCM.
///
/// `hint_ext` is an optional file extension (with or without leading `.`) used to help container
/// probing when magic bytes alone are ambiguous.
pub fn decode_audio_clip(
    bytes: &[u8],
    hint_ext: Option<&str>,
) -> Result<DecodedAudioClip, ClipDecodeError> {
    let size = bytes.len() as u64;
    if size > MAX_SOUNDBOARD_FILE_BYTES {
        return Err(ClipDecodeError::FileTooLarge {
            size,
            max: MAX_SOUNDBOARD_FILE_BYTES,
        });
    }
    if bytes.is_empty() {
        return Err(ClipDecodeError::EmptyAudio);
    }

    let cursor = Cursor::new(bytes);
    let mss = MediaSourceStream::new(Box::new(cursor), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = hint_ext.map(|s| s.trim().trim_start_matches('.'))
        && !ext.is_empty()
    {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(|err| ClipDecodeError::UnsupportedFormat(err.to_string()))?;

    let track = format
        .default_track(TrackType::Audio)
        .filter(|t| t.codec_params.as_ref().is_some_and(|p| p.is_audio()))
        .or_else(|| {
            format
                .tracks()
                .iter()
                .find(|t| t.codec_params.as_ref().is_some_and(|p| p.is_audio()))
        })
        .ok_or(ClipDecodeError::NoAudioTrack)?;

    let track_id = track.id;
    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|p| p.audio())
        .ok_or(ClipDecodeError::NoAudioTrack)?
        .clone();

    if let Some(rate) = audio_params.sample_rate {
        validate_sample_rate(rate)?;
    }

    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &AudioDecoderOptions::default())
        .map_err(|err| ClipDecodeError::UnsupportedFormat(err.to_string()))?;

    let mut source_rate = audio_params.sample_rate;
    let mut source_stereo: Vec<f32> = Vec::new();
    let mut interleaved: Vec<f32> = Vec::new();
    let mut source_frames: u64 = 0;

    loop {
        let packet = match format.next_packet() {
            Ok(Some(pkt)) => pkt,
            Ok(None) => break,
            Err(SymphoniaError::IoError(err)) if err.kind() == ErrorKind::UnexpectedEof => break,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => return Err(ClipDecodeError::DecodeFailed(err.to_string())),
        };

        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(err) => return Err(ClipDecodeError::DecodeFailed(err.to_string())),
        };

        let spec = decoded.spec();
        let rate = match source_rate {
            Some(r) => r,
            None => {
                let r = spec.rate();
                validate_sample_rate(r)?;
                source_rate = Some(r);
                r
            }
        };
        let channels = spec.channels().count();
        if channels == 0 {
            continue;
        }

        decoded.copy_to_vec_interleaved(&mut interleaved);
        let frames = interleaved.len() / channels;
        if frames == 0 {
            continue;
        }

        source_frames = source_frames.saturating_add(frames as u64);
        let elapsed_ms = source_frames.saturating_mul(1_000) / u64::from(rate);
        if elapsed_ms > u64::from(MAX_SOUNDBOARD_DURATION_MS) {
            return Err(ClipDecodeError::TooLong {
                duration_ms: u32::try_from(elapsed_ms).unwrap_or(u32::MAX),
                max_ms: MAX_SOUNDBOARD_DURATION_MS,
            });
        }

        source_stereo.reserve(frames * 2);
        match channels {
            1 => {
                for &s in &interleaved {
                    let s = sanitize_sample(s);
                    source_stereo.push(s);
                    source_stereo.push(s);
                }
            }
            2 => {
                for pair in interleaved.as_chunks::<2>().0 {
                    source_stereo.push(sanitize_sample(pair[0]));
                    source_stereo.push(sanitize_sample(pair[1]));
                }
            }
            n => {
                for frame in interleaved.chunks_exact(n) {
                    source_stereo.push(sanitize_sample(frame[0]));
                    source_stereo.push(sanitize_sample(frame[1]));
                }
            }
        }
    }

    let Some(rate) = source_rate else {
        return Err(ClipDecodeError::EmptyAudio);
    };
    if source_frames == 0 || source_stereo.is_empty() {
        return Err(ClipDecodeError::EmptyAudio);
    }

    let duration_ms = ((source_frames.saturating_mul(1_000) / u64::from(rate)) as u32)
        .clamp(1, MAX_SOUNDBOARD_DURATION_MS);

    let mut stereo_48k = if rate == SAMPLE_RATE {
        source_stereo
    } else {
        resample_stereo_cubic(&source_stereo, rate, SAMPLE_RATE)
    };

    // Guard against >0 dBFS inter-sample peaks common in lossy formats such as MP3.
    SoftLimiter::default().process_in_place(&mut stereo_48k);

    Ok(DecodedAudioClip {
        samples: Arc::from(stereo_48k),
        duration_ms,
    })
}

fn validate_sample_rate(rate: u32) -> Result<(), ClipDecodeError> {
    if !(MIN_SOURCE_SAMPLE_RATE..=MAX_SOURCE_SAMPLE_RATE).contains(&rate) {
        return Err(ClipDecodeError::InvalidSampleRate(rate));
    }
    Ok(())
}

#[inline]
fn sanitize_sample(s: f32) -> f32 {
    if s.is_finite() { s } else { 0.0 }
}

/// Resamples interleaved stereo `f32` PCM from `src_rate` to `dst_rate` using Catmull-Rom cubic
/// interpolation per channel.
fn resample_stereo_cubic(src: &[f32], src_rate: u32, dst_rate: u32) -> Vec<f32> {
    let src_frames = src.len() / 2;
    if src_frames == 0 {
        return Vec::new();
    }
    if src_rate == dst_rate {
        return src.to_vec();
    }

    let dst_frames =
        ((src_frames as u64 * u64::from(dst_rate)) / u64::from(src_rate)).max(1) as usize;
    let ratio = f64::from(src_rate) / f64::from(dst_rate);
    let max_idx = (src_frames - 1) as isize;
    let mut out = Vec::with_capacity(dst_frames * 2);

    let sample_at = |frame: isize, ch: usize| -> f32 {
        let clamped = frame.clamp(0, max_idx) as usize;
        src[clamped * 2 + ch]
    };

    for i in 0..dst_frames {
        let pos = i as f64 * ratio;
        let idx = pos.floor() as isize;
        let t = (pos - idx as f64) as f32;
        for ch in 0..2 {
            let p0 = sample_at(idx - 1, ch);
            let p1 = sample_at(idx, ch);
            let p2 = sample_at(idx + 1, ch);
            let p3 = sample_at(idx + 2, ch);
            out.push(catmull_rom(p0, p1, p2, p3, t));
        }
    }

    out
}

#[inline]
fn catmull_rom(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * p1)
        + (-p0 + p2) * t
        + (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3) * t2
        + (-p0 + 3.0 * p1 - 3.0 * p2 + p3) * t3)
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::*;

    /// Encodes a 16-bit PCM WAV in memory for deterministic unit testing.
    fn encode_test_wav(sample_rate: u32, channels: u16, frames: usize, freq_hz: f32) -> Vec<u8> {
        let mut pcm_bytes = Vec::with_capacity(frames * usize::from(channels) * 2);
        for i in 0..frames {
            let t = i as f32 / sample_rate as f32;
            let val = (TAU * freq_hz * t).sin() * 0.5;
            let sample = (val * i16::MAX as f32).round() as i16;
            for _ in 0..channels {
                pcm_bytes.extend_from_slice(&sample.to_le_bytes());
            }
        }

        let data_len = pcm_bytes.len() as u32;
        let byte_rate = sample_rate * u32::from(channels) * 2;
        let block_align = channels * 2;
        let riff_len = 36 + data_len;

        let mut wav = Vec::with_capacity(44 + pcm_bytes.len());
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_len.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&channels.to_le_bytes());
        wav.extend_from_slice(&sample_rate.to_le_bytes());
        wav.extend_from_slice(&byte_rate.to_le_bytes());
        wav.extend_from_slice(&block_align.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_len.to_le_bytes());
        wav.extend_from_slice(&pcm_bytes);
        wav
    }

    #[test]
    fn decodes_48khz_stereo_wav() {
        let wav = encode_test_wav(48_000, 2, 24_000, 440.0);
        let clip = decode_audio_clip(&wav, Some("wav")).expect("valid 48k stereo wav");
        assert_eq!(clip.duration_ms, 500);
        assert_eq!(clip.samples.len(), 24_000 * 2);
        let peak = clip.samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        assert!(peak > 0.4 && peak < 0.99, "unexpected peak {peak}");
    }

    #[test]
    fn decodes_mono_44100hz_wav_and_resamples_to_48khz_stereo() {
        let wav = encode_test_wav(44_100, 1, 44_100, 440.0);
        let clip = decode_audio_clip(&wav, Some(".wav")).expect("valid 44.1k mono wav");
        assert_eq!(clip.duration_ms, 1_000);
        assert_eq!(clip.samples.len(), 48_000 * 2);
        // Mono upmix yields identical left and right channels.
        for pair in clip.samples.as_chunks::<2>().0 {
            assert!((pair[0] - pair[1]).abs() < 1e-6);
        }
    }

    #[test]
    fn rejects_clip_longer_than_ten_seconds() {
        // 10.5 seconds at 8 kHz mono fits well below the 5 MiB size limit.
        let wav = encode_test_wav(8_000, 1, 84_000, 220.0);
        let err = decode_audio_clip(&wav, Some("wav")).unwrap_err();
        assert!(
            matches!(err, ClipDecodeError::TooLong { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn rejects_empty_and_corrupt_input() {
        assert!(matches!(
            decode_audio_clip(&[], None),
            Err(ClipDecodeError::EmptyAudio)
        ));
        assert!(matches!(
            decode_audio_clip(b"not an audio file at all", Some("mp3")),
            Err(ClipDecodeError::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn rejects_oversized_file() {
        let big = vec![0u8; MAX_SOUNDBOARD_FILE_BYTES as usize + 1];
        assert!(matches!(
            decode_audio_clip(&big, Some("wav")),
            Err(ClipDecodeError::FileTooLarge { .. })
        ));
    }
}
