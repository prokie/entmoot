//! Runtime hardware & software video codec probing and multi-viewer codec negotiation.

use std::fmt;

use entmoot_proto::media::VideoCodecId;
use tracing::debug;

use crate::backend::{open_decoder, open_encoder};
use crate::encoder::VideoEncoderConfig;

/// Underlying encoder acceleration backend selected by [`probe_capabilities`] or
/// [`open_encoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EncoderBackendKind {
    /// NVIDIA NVENC hardware encoder.
    Nvenc,
    /// Linux VA-API hardware encoder (AMD / Intel / Mesa).
    Vaapi,
    /// AMD Advanced Media Framework hardware encoder.
    Amf,
    /// Intel Quick Sync Video hardware encoder.
    Qsv,
    /// Hardware encoder of any GPU vendor, used through Windows Media Foundation.
    MediaFoundation,
    /// Hardware encoder used through Vulkan Video.
    Vulkan,
    /// CPU software encoder fallback (`libsvtav1`, `libx265`, `libx264`).
    Software,
}

impl EncoderBackendKind {
    /// Returns `true` when backed by dedicated GPU video-encoding hardware.
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }
}

impl fmt::Display for EncoderBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nvenc => f.write_str("NVENC"),
            Self::Vaapi => f.write_str("VA-API"),
            Self::Amf => f.write_str("AMF"),
            Self::Qsv => f.write_str("QuickSync"),
            Self::MediaFoundation => f.write_str("Media Foundation"),
            Self::Vulkan => f.write_str("Vulkan Video"),
            Self::Software => f.write_str("Software"),
        }
    }
}

/// Underlying decoder acceleration backend selected by [`probe_capabilities`] or
/// [`open_decoder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecoderBackendKind {
    /// NVIDIA NVDEC / CUDA hardware decoder.
    Cuda,
    /// Linux VA-API hardware decoder.
    Vaapi,
    /// Windows Direct3D 11 Video Acceleration hardware decoder.
    D3d11va,
    /// Intel Quick Sync Video hardware decoder.
    Qsv,
    /// Hardware decoder used through Vulkan Video.
    Vulkan,
    /// CPU software decoder fallback (`libdav1d`, built-in HEVC/H.264).
    Software,
}

impl DecoderBackendKind {
    /// Returns `true` when backed by dedicated GPU video-decoding hardware.
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }
}

impl fmt::Display for DecoderBackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cuda => f.write_str("CUDA/NVDEC"),
            Self::Vaapi => f.write_str("VA-API"),
            Self::D3d11va => f.write_str("D3D11VA"),
            Self::Qsv => f.write_str("QuickSync"),
            Self::Vulkan => f.write_str("Vulkan Video"),
            Self::Software => f.write_str("Software"),
        }
    }
}

/// Verified working encoder discovered by runtime probing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedEncoder {
    /// Codec supported by this encoder.
    pub codec: VideoCodecId,
    /// Acceleration backend.
    pub backend: EncoderBackendKind,
    /// Exact FFmpeg encoder name (e.g. `av1_nvenc`, `hevc_vaapi`, `libx264`), or `ffmpeg_rs`.
    pub ffmpeg_name: String,
}

/// Verified working decoder discovered by runtime probing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbedDecoder {
    /// Codec supported by this decoder.
    pub codec: VideoCodecId,
    /// Acceleration backend.
    pub backend: DecoderBackendKind,
    /// Exact FFmpeg decoder name (e.g. `av1`, `libdav1d`, `hevc`, `h264`), or `ffmpeg_rs`.
    pub ffmpeg_name: String,
}

/// Summary of verified working encoders and decoders on the local host.
#[derive(Debug, Clone, Default)]
pub struct VideoCapabilities {
    /// Working encoders in preference order (AV1 -> HEVC -> H.264, hardware before software).
    pub encoders: Vec<ProbedEncoder>,
    /// Working decoders in preference order (AV1 -> HEVC -> H.264, hardware before software).
    pub decoders: Vec<ProbedDecoder>,
}

impl VideoCapabilities {
    /// Returns the distinct codecs this machine can encode, preferring hardware codecs first.
    pub fn supported_encoder_codecs(&self) -> Vec<VideoCodecId> {
        let mut out = Vec::new();
        for codec in [VideoCodecId::Av1, VideoCodecId::Hevc, VideoCodecId::H264] {
            if self.encoders.iter().any(|e| e.codec == codec) {
                out.push(codec);
            }
        }
        out
    }

    /// Returns the distinct codecs this machine can decode.
    pub fn supported_decoder_codecs(&self) -> Vec<VideoCodecId> {
        let mut out = Vec::new();
        for codec in [VideoCodecId::Av1, VideoCodecId::Hevc, VideoCodecId::H264] {
            if self.decoders.iter().any(|d| d.codec == codec) {
                out.push(codec);
            }
        }
        out
    }

    /// Selects the highest-quality codec (AV1 -> HEVC -> H.264) that the local machine can encode
    /// and every viewer in `viewer_decoders` can decode, enabling 100% zero-transcode SFU passthrough.
    pub fn best_codec_for_viewers(&self, viewer_decoders: &[&[VideoCodecId]]) -> VideoCodecId {
        // First pass: prefer hardware-accelerated local encoder supported by all viewers.
        for codec in [VideoCodecId::Av1, VideoCodecId::Hevc, VideoCodecId::H264] {
            let has_hw_enc = self
                .encoders
                .iter()
                .any(|e| e.codec == codec && e.backend.is_hardware());
            if has_hw_enc && viewer_decoders.iter().all(|v| v.contains(&codec)) {
                return codec;
            }
        }
        // Second pass: any working local encoder (including software) supported by all viewers.
        for codec in [VideoCodecId::Av1, VideoCodecId::Hevc, VideoCodecId::H264] {
            let has_enc = self.encoders.iter().any(|e| e.codec == codec);
            if has_enc && viewer_decoders.iter().all(|v| v.contains(&codec)) {
                return codec;
            }
        }
        VideoCodecId::H264
    }
}

/// Probes the local system's video libraries and GPU drivers by opening lightweight test
/// encoder/decoder instances for AV1, HEVC, and H.264.
pub fn probe_capabilities() -> VideoCapabilities {
    let mut caps = VideoCapabilities::default();
    for codec in [VideoCodecId::Av1, VideoCodecId::Hevc, VideoCodecId::H264] {
        let cfg = VideoEncoderConfig {
            codec,
            width: 320,
            height: 180,
            fps_num: 30,
            bitrate_kbps: 1_000,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        };
        match open_encoder(cfg, None) {
            Ok(enc) => {
                debug!(
                    ?codec,
                    backend = %enc.backend_kind(),
                    name = enc.name(),
                    "probed working video encoder"
                );
                caps.encoders.push(ProbedEncoder {
                    codec,
                    backend: enc.backend_kind(),
                    ffmpeg_name: enc.name().to_string(),
                });
            }
            Err(e) => {
                debug!(?codec, error = %e, "no working encoder found during probe");
            }
        }

        match open_decoder(codec, true) {
            Ok(dec) => {
                debug!(
                    ?codec,
                    backend = %dec.backend_kind(),
                    name = dec.name(),
                    "probed working video decoder"
                );
                caps.decoders.push(ProbedDecoder {
                    codec,
                    backend: dec.backend_kind(),
                    ffmpeg_name: dec.name().to_string(),
                });
            }
            Err(e) => {
                debug!(?codec, error = %e, "no working decoder found during probe");
            }
        }
    }

    caps
}
