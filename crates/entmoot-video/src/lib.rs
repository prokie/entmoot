//! Hardware-accelerated video encoding, decoding, and codec probing for Entmoot screen sharing
//! and webcams.
//!
//! Exposes codec-agnostic [`VideoEncoder`] and [`VideoDecoder`] traits backed by FFmpeg
//! `libavcodec` (`NVENC`, `VA-API`, `AMF`, `QuickSync`, plus `libsvtav1` / `libx265` / `libx264` /
//! `libdav1d` software fallbacks), normalized to tightly packed [`PixelFormat::Nv12`] decoded
//! frames ready for GPU `wgpu` NV12→sRGB rendering.
//!
//! With the feature `ffmpeg-rs`, [`open_encoder`] and [`open_decoder`] prefer the library
//! `ffmpeg_rs`, which uses the GPU drivers without FFmpeg.

mod backend;
pub mod capture;
#[cfg(target_os = "windows")]
mod d3d11;
pub mod decoder;
pub mod encoder;
mod ffi;
#[cfg(not(target_os = "windows"))]
mod gpu_stub;
#[cfg(feature = "ffmpeg-rs")]
mod native;
pub mod probe;
mod swscale;

use std::ffi::c_int;

use bytes::Bytes;
use entmoot_proto::media::VideoCodecId;
use thiserror::Error;

#[cfg(target_os = "windows")]
use d3d11 as gpu;
#[cfg(not(target_os = "windows"))]
use gpu_stub as gpu;

/// Whether captured frames may be converted and encoded on the GPU. `ENTMOOT_VIDEO_ZERO_COPY=0`
/// has them copied out and converted on the CPU instead, to compare the two or to work around a
/// driver.
pub(crate) fn gpu_input_enabled() -> bool {
    std::env::var_os("ENTMOOT_VIDEO_ZERO_COPY").is_none_or(|value| value != "0")
}

/// Whether hardware encoders and decoders may be used at all. `ENTMOOT_VIDEO_HARDWARE=0` uses
/// software for everything, for a GPU whose driver hangs: Mesa ends the whole process when that
/// happens to a VA-API stream, so falling back afterwards is impossible.
pub(crate) fn hardware_enabled() -> bool {
    std::env::var_os("ENTMOOT_VIDEO_HARDWARE").is_none_or(|value| value != "0")
}

pub use backend::{open_decoder, open_encoder};
pub use capture::{
    CaptureConfig, CaptureError, CaptureRecv, CaptureSessionInfo, CaptureSourceKind,
    CaptureStopHandle, CaptureTargetInfo, CaptureThumbnail, CapturedFrame, LatestCaptureSlot,
    ScreenCaptureStream, VideoCaptureStream, WebcamConfig, WebcamDeviceInfo,
    capture_target_thumbnails, list_capture_targets, list_webcam_devices, start_screen_capture,
    start_webcam_capture,
};
pub use decoder::{FfmpegVideoDecoder, VideoDecoder};
pub use encoder::{EncodeStageTimes, FfmpegVideoEncoder, VideoEncoder, VideoEncoderConfig};
pub use gpu::{GpuDevice, GpuFrame};
#[cfg(feature = "ffmpeg-rs")]
pub use native::{NativeVideoDecoder, NativeVideoEncoder};
pub use probe::{
    DecoderBackendKind, EncoderBackendKind, ProbedDecoder, ProbedEncoder, VideoCapabilities,
    probe_capabilities,
};
pub use swscale::Nv12Scaler;

/// Pixel layout of an uncompressed [`VideoFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Semi-planar 8-bit 4:2:0 (`Y` plane `[w × h]`, interleaved `UV` plane `[w × h/2]`).
    Nv12,
    /// Packed 32-bit BGRA (native output of Windows Graphics Capture & PipeWire ScreenCast).
    Bgra,
    /// Packed 32-bit RGBA.
    Rgba,
    /// Packed 8-bit 4:2:2 `Y0 U Y1 V` (YUY2/YUYV, common native webcam output).
    Yuyv,
    /// Planar 8-bit 4:2:0 (`Y`, `U`, `V` planes).
    Yuv420p,
    /// Planar 8-bit 4:4:4 (`Y`, `U`, `V` full-resolution planes for sharp desktop text).
    Yuv444p,
}

impl PixelFormat {
    /// Expected number of memory planes for this format.
    pub const fn plane_count(self) -> usize {
        match self {
            Self::Bgra | Self::Rgba | Self::Yuyv => 1,
            Self::Nv12 => 2,
            Self::Yuv420p | Self::Yuv444p => 3,
        }
    }
}

/// Errors produced during video frame validation, codec initialization, encoding, or decoding.
#[derive(Debug, Error)]
pub enum VideoError {
    /// Frame dimensions are out of range or not even for 4:2:0 subsampling.
    #[error("invalid video dimensions: {width}x{height} (must be even and 16..=7680 x 16..=4320)")]
    InvalidDimensions {
        /// Supplied width in pixels.
        width: u32,
        /// Supplied height in pixels.
        height: u32,
    },
    /// Invalid encoder or decoder configuration parameter.
    #[error("invalid video configuration: {0}")]
    InvalidConfig(&'static str),
    /// Frame plane count, stride, or buffer length did not match declared geometry & format.
    #[error("invalid video frame buffer layout: {0}")]
    InvalidFrameLayout(&'static str),
    /// No hardware or software encoder could be initialized for the requested codec.
    #[error("no working video encoder available for {0:?}")]
    NoEncoderAvailable(VideoCodecId),
    /// No hardware or software decoder could be initialized for the requested codec.
    #[error("no working video decoder available for {0:?}")]
    NoDecoderAvailable(VideoCodecId),
    /// Native allocation inside FFmpeg returned null.
    #[error("failed to allocate FFmpeg object: {0}")]
    Allocation(&'static str),
    /// Pixel format / color space conversion failed in `libswscale`.
    #[error("video pixel format conversion failed")]
    ColorConversionFailed,
    /// Underlying `libavcodec` / `libavutil` C call returned an error status.
    #[error("FFmpeg error in {context} ({code}): {message}")]
    Ffmpeg {
        /// FFmpeg C call where the error occurred.
        context: &'static str,
        /// Negative FFmpeg error code.
        code: c_int,
        /// Human-readable error string from `av_strerror`.
        message: String,
    },
    /// The `ffmpeg_rs` library reported an error.
    #[cfg(feature = "ffmpeg-rs")]
    #[error("ffmpeg_rs error: {0}")]
    Native(#[from] ffmpeg_rs::Error),
    /// A call into the GPU API (Direct3D 11 on Windows) failed.
    #[error("GPU error in {context}: {message}")]
    Gpu {
        /// GPU API call where the error occurred.
        context: &'static str,
        /// Human-readable error string from the driver or OS.
        message: String,
    },
}

/// Uncompressed CPU video frame passed into [`VideoEncoder::encode`] or returned from
/// [`VideoDecoder::decode`].
#[derive(Debug, Clone)]
pub struct VideoFrame {
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Pixel layout of [`Self::planes`].
    pub format: PixelFormat,
    /// Presentation timestamp in microseconds.
    pub pts_us: u64,
    /// Raw pixel planes (`1` for BGRA/RGBA, `2` for NV12, `3` for YUV420P/YUV444P).
    pub planes: Vec<Vec<u8>>,
    /// Row stride in bytes for each corresponding plane.
    pub strides: Vec<usize>,
}

impl VideoFrame {
    /// Allocates a tightly packed [`PixelFormat::Nv12`] frame initialized to neutral black
    /// (`Y = 16`, `UV = 128`).
    pub fn new_nv12(width: u32, height: u32, pts_us: u64) -> Self {
        let w = width as usize;
        let h = height as usize;
        let y_plane = vec![16u8; w * h];
        let uv_plane = vec![128u8; w * (h / 2)];
        Self {
            width,
            height,
            format: PixelFormat::Nv12,
            pts_us,
            planes: vec![y_plane, uv_plane],
            strides: vec![w, w],
        }
    }

    /// Allocates a tightly packed [`PixelFormat::Bgra`] frame initialized to opaque black.
    pub fn new_bgra(width: u32, height: u32, pts_us: u64) -> Self {
        let w = width as usize;
        let h = height as usize;
        let stride = w * 4;
        Self {
            width,
            height,
            format: PixelFormat::Bgra,
            pts_us,
            planes: vec![vec![0u8; stride * h]],
            strides: vec![stride],
        }
    }

    /// Allocates a tightly packed [`PixelFormat::Yuyv`] frame initialized to neutral black
    /// (`Y = 16`, `U = 128`, `V = 128`).
    pub fn new_yuyv(width: u32, height: u32, pts_us: u64) -> Self {
        let w = width as usize;
        let h = height as usize;
        let stride = w * 2;
        let mut buf = vec![0u8; stride * h];
        for chunk in buf.as_chunks_mut::<4>().0 {
            chunk[0] = 16;
            chunk[1] = 128;
            chunk[2] = 16;
            chunk[3] = 128;
        }
        Self {
            width,
            height,
            format: PixelFormat::Yuyv,
            pts_us,
            planes: vec![buf],
            strides: vec![stride],
        }
    }

    /// Validates that plane counts, strides, and backing buffer sizes cover `width x height`.
    pub fn validate(&self) -> Result<(), VideoError> {
        if self.width < 2
            || self.height < 2
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
        {
            return Err(VideoError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        let expected_planes = self.format.plane_count();
        if self.planes.len() != expected_planes || self.strides.len() != expected_planes {
            return Err(VideoError::InvalidFrameLayout(
                "plane or stride count mismatch",
            ));
        }

        let w = self.width as usize;
        let h = self.height as usize;
        let req: &[(usize, usize)] = match self.format {
            PixelFormat::Bgra | PixelFormat::Rgba => &[(w * 4, h)],
            PixelFormat::Yuyv => &[(w * 2, h)],
            PixelFormat::Nv12 => &[(w, h), (w, h / 2)],
            PixelFormat::Yuv420p => &[(w, h), (w / 2, h / 2), (w / 2, h / 2)],
            PixelFormat::Yuv444p => &[(w, h), (w, h), (w, h)],
        };

        for (idx, &(min_stride, rows)) in req.iter().enumerate() {
            let stride = self.strides[idx];
            if stride < min_stride {
                return Err(VideoError::InvalidFrameLayout(
                    "plane stride smaller than row width",
                ));
            }
            if self.planes[idx].len() < stride.saturating_mul(rows) {
                return Err(VideoError::InvalidFrameLayout(
                    "plane buffer smaller than stride * rows",
                ));
            }
        }
        Ok(())
    }
}

/// Encoded video access unit emitted by [`VideoEncoder::encode`], ready for zero-copy
/// transmission over a QUIC GOP stream.
#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    /// Raw encoded bitstream bytes (Annex-B H.264/HEVC or AV1 OBU).
    pub data: Bytes,
    /// Presentation timestamp in microseconds.
    pub pts_us: u64,
    /// True if this access unit is an IDR/keyframe that starts a new GOP stream.
    pub is_keyframe: bool,
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Serializes tests that exercise the host's hardware VA-API / GPU video engine.
    /// Running multiple VA-API encode/decode sessions concurrently on AMD VCN 4.0 (Navi 32)
    /// across parallel test threads can trip Mesa/amdgpu VCN ring resets during encoder reopens.
    pub(crate) static HW_VIDEO_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn synthetic_bgra_frame(width: u32, height: u32, frame_idx: u32) -> VideoFrame {
        let mut frame = VideoFrame::new_bgra(width, height, u64::from(frame_idx) * 16_666);
        let stride = frame.strides[0];
        let shift = (frame_idx * 17) as usize;
        for y in 0..height as usize {
            let row = &mut frame.planes[0][y * stride..y * stride + width as usize * 4];
            for x in 0..width as usize {
                let b = ((x + shift) % 256) as u8;
                let g = ((y + shift) % 256) as u8;
                let r = (((x ^ y) + shift) % 256) as u8;
                let px = x * 4;
                row[px] = b;
                row[px + 1] = g;
                row[px + 2] = r;
                row[px + 3] = 255;
            }
        }
        frame
    }

    #[test]
    fn probe_discovers_working_encoders_and_negotiates_best_shared_codec() {
        let _hw_guard = HW_VIDEO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let caps = probe_capabilities();
        assert!(
            !caps.encoders.is_empty(),
            "host FFmpeg should expose at least one working video encoder"
        );
        assert!(
            !caps.decoders.is_empty(),
            "host FFmpeg should expose at least one working video decoder"
        );

        // Negotiation respects the lowest common denominator across viewers.
        let h264_only = [VideoCodecId::H264];
        let all_codecs = [VideoCodecId::Av1, VideoCodecId::Hevc, VideoCodecId::H264];
        assert_eq!(
            caps.best_codec_for_viewers(&[&all_codecs, &h264_only]),
            VideoCodecId::H264
        );
    }

    fn run_roundtrip_check(prefer_hardware: bool) {
        let mut tested_codecs = 0usize;

        for codec in [VideoCodecId::H264, VideoCodecId::Hevc, VideoCodecId::Av1] {
            let cfg = VideoEncoderConfig {
                codec,
                width: 320,
                height: 180,
                fps_num: 60,
                bitrate_kbps: 2_000,
                gop_secs: 2,
                chroma_444: false,
                prefer_hardware,
            };
            let mut enc = match FfmpegVideoEncoder::open(cfg) {
                Ok(e) => e,
                Err(VideoError::NoEncoderAvailable(_)) => continue,
                Err(e) => panic!(
                    "unexpected error opening encoder for {codec:?} (hw={prefer_hardware}): {e}"
                ),
            };
            let mut dec = match FfmpegVideoDecoder::open(codec, prefer_hardware) {
                Ok(d) => d,
                Err(VideoError::NoDecoderAvailable(_)) => continue,
                Err(e) => panic!(
                    "unexpected error opening decoder for {codec:?} (hw={prefer_hardware}): {e}"
                ),
            };
            tested_codecs += 1;
            dec.set_display_dimensions(320, 180);

            assert!(
                enc.unrecognized_options().is_empty(),
                "{codec:?} ({}) had unrecognized encoder options: {:?}",
                enc.backend_label(),
                enc.unrecognized_options()
            );
            assert!(
                dec.unrecognized_options().is_empty(),
                "{codec:?} ({}) had unrecognized decoder options: {:?}",
                dec.backend_label(),
                dec.unrecognized_options()
            );

            let mut packets = Vec::new();
            for i in 0..8 {
                if i == 5 {
                    enc.request_keyframe();
                }
                let frame = synthetic_bgra_frame(320, 180, i);
                enc.encode(&frame, &mut packets).unwrap();
            }
            let pli_keyframes = packets.iter().filter(|p| p.is_keyframe).count();
            assert!(
                pli_keyframes >= 2,
                "{codec:?} ({}) must honor request_keyframe() PLI immediately (got {pli_keyframes} keyframes in 8 frames)",
                enc.backend_label()
            );

            // Runtime bitrate update mid-stream must keep encoding cleanly.
            enc.set_bitrate_kbps(4_000).unwrap();
            for i in 8..10 {
                let frame = synthetic_bgra_frame(320, 180, i);
                enc.encode(&frame, &mut packets).unwrap();
            }
            enc.flush(&mut packets).unwrap();

            assert!(
                packets.len() >= 8,
                "{codec:?} ({}) should emit encoded packets (got {})",
                enc.backend_label(),
                packets.len()
            );
            assert!(
                packets[0].is_keyframe,
                "{codec:?} ({}) first emitted packet must be a keyframe",
                enc.backend_label()
            );
            let keyframe_count = packets.iter().filter(|p| p.is_keyframe).count();
            assert!(
                keyframe_count >= 2,
                "{codec:?} ({}) must honor request_keyframe() PLI (got {keyframe_count} keyframes)",
                enc.backend_label()
            );

            // Zero-delay decode check: every single encoded packet must produce a decoded NV12
            // frame immediately inside `decode()` without needing `flush()`.
            let mut decoded_frames = Vec::new();
            for (idx, pkt) in packets.iter().enumerate() {
                let before = decoded_frames.len();
                dec.decode(&pkt.data, pkt.pts_us, &mut decoded_frames)
                    .unwrap();
                assert_eq!(
                    decoded_frames.len(),
                    before + 1,
                    "{codec:?} ({}) packet {idx} must decode with 0-frame lag without flush()",
                    dec.backend_label()
                );
            }

            for df in &decoded_frames {
                assert_eq!(df.format, PixelFormat::Nv12);
                assert_eq!(
                    df.width,
                    320,
                    "{codec:?} ({} -> {}) width mismatch",
                    enc.backend_label(),
                    dec.backend_label()
                );
                assert_eq!(
                    df.height,
                    180,
                    "{codec:?} ({} -> {}) height mismatch",
                    enc.backend_label(),
                    dec.backend_label()
                );
                df.validate().unwrap();
                let min_y = *df.planes[0].iter().min().unwrap();
                let max_y = *df.planes[0].iter().max().unwrap();
                assert!(
                    max_y.saturating_sub(min_y) > 40,
                    "{codec:?} decoded luma should preserve test pattern contrast ({min_y}..{max_y})"
                );
            }
        }

        assert!(
            tested_codecs > 0,
            "at least one codec should be available on the test host (hw={prefer_hardware})"
        );
    }

    #[test]
    fn hardware_encode_decode_roundtrip_zero_delay_and_pli() {
        let _hw_guard = HW_VIDEO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        run_roundtrip_check(true);
    }

    /// A resized capture reopens the encoder mid-stream; the viewer's single decoder must follow
    /// the new size from the next keyframe on.
    fn run_resize_check(prefer_hardware: bool) {
        for codec in [VideoCodecId::H264, VideoCodecId::Hevc, VideoCodecId::Av1] {
            let cfg = VideoEncoderConfig {
                codec,
                width: 320,
                height: 180,
                fps_num: 60,
                bitrate_kbps: 2_000,
                gop_secs: 2,
                chroma_444: false,
                prefer_hardware,
            };
            let Ok(mut enc) = FfmpegVideoEncoder::open(cfg) else {
                continue;
            };
            let label = enc.backend_label();

            // Encode all frames before opening the hardware decoder so the test mirrors a real
            // publisher -> viewer stream and avoids triggering an AMD VCN 4.0 / Mesa VA-API
            // driver hang when reopening `hevc_vaapi` at a new size alongside an active HEVC
            // VA-API decode context on the same GPU.
            let mut sources = Vec::new();
            let mut encoded = Vec::new();
            let mut packets = Vec::new();
            for (i, (w, h)) in [(320, 180); 3]
                .into_iter()
                .chain([(480, 270); 3])
                .enumerate()
            {
                if i == 3 {
                    enc.set_dimensions(w, h).unwrap();
                }
                packets.clear();
                let source = synthetic_bgra_frame(w, h, i as u32);
                enc.encode(&source, &mut packets).unwrap();
                sources.push(source);
                for pkt in packets.drain(..) {
                    encoded.push((w, h, pkt));
                }
            }
            drop(enc);

            let Ok(mut dec) = FfmpegVideoDecoder::open(codec, prefer_hardware) else {
                continue;
            };
            let mut decoded = Vec::new();
            for (w, h, pkt) in &encoded {
                if pkt.is_keyframe {
                    // As the viewer does with each GOP header.
                    dec.set_display_dimensions(*w, *h);
                }
                dec.decode(&pkt.data, pkt.pts_us, &mut decoded).unwrap();
            }

            assert_eq!(
                decoded.len(),
                6,
                "{codec:?} ({label}) lost frames over the resize"
            );
            let sizes: Vec<_> = decoded.iter().map(|f| (f.width, f.height)).collect();
            assert_eq!(
                sizes,
                [[(320, 180); 3], [(480, 270); 3]].concat(),
                "{codec:?} ({label} -> {}) decoded sizes",
                dec.backend_label()
            );
            // A frame decoded into a stale, smaller frame pool has the right size but garbage
            // content.
            for (i, (src, out)) in sources.iter().zip(&decoded).enumerate() {
                let err = mean_luma_error(src, out);
                assert!(
                    err < 12.0,
                    "{codec:?} ({label} -> {}) frame {i} doesn't match its source (mean luma error {err:.1})",
                    dec.backend_label()
                );
            }
        }
    }

    /// Mean absolute difference between a BGRA source's BT.709 limited-range luma and a decoded
    /// NV12 frame's Y plane.
    fn mean_luma_error(src: &VideoFrame, nv12: &VideoFrame) -> f64 {
        let (w, h) = (src.width as usize, src.height as usize);
        let mut total = 0.0;
        for y in 0..h {
            for x in 0..w {
                let px = &src.planes[0][y * src.strides[0] + x * 4..];
                let (b, g, r) = (f64::from(px[0]), f64::from(px[1]), f64::from(px[2]));
                let expected = 16.0 + (0.2126 * r + 0.7152 * g + 0.0722 * b) * 219.0 / 255.0;
                let got = f64::from(nv12.planes[0][y * nv12.strides[0] + x]);
                total += (expected - got).abs();
            }
        }
        total / (w * h) as f64
    }

    #[test]
    fn hardware_encoder_resize_is_followed_by_decoder() {
        let _hw_guard = HW_VIDEO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        run_resize_check(true);
    }

    #[test]
    fn software_encoder_resize_is_followed_by_decoder() {
        run_resize_check(false);
    }

    #[test]
    fn software_encode_decode_roundtrip_zero_delay_and_pli() {
        run_roundtrip_check(false);
    }

    #[test]
    fn h264_chroma_444_sharp_text_mode_roundtrips_cleanly() {
        let cfg = VideoEncoderConfig {
            codec: VideoCodecId::H264,
            width: 320,
            height: 180,
            fps_num: 60,
            bitrate_kbps: 4_000,
            gop_secs: 2,
            chroma_444: true,
            prefer_hardware: false,
        };
        let mut enc = match FfmpegVideoEncoder::open(cfg) {
            Ok(e) => e,
            Err(VideoError::NoEncoderAvailable(_)) => return,
            Err(e) => panic!("unexpected error opening 4:4:4 H.264 encoder: {e}"),
        };
        let mut dec = match FfmpegVideoDecoder::open(VideoCodecId::H264, false) {
            Ok(d) => d,
            Err(VideoError::NoDecoderAvailable(_)) => return,
            Err(e) => panic!("unexpected error opening H.264 decoder: {e}"),
        };

        let mut packets = Vec::new();
        for i in 0..4 {
            enc.encode(&synthetic_bgra_frame(320, 180, i), &mut packets)
                .unwrap();
        }
        enc.flush(&mut packets).unwrap();
        assert!(!packets.is_empty());

        let mut decoded = Vec::new();
        for pkt in &packets {
            let before = decoded.len();
            dec.decode(&pkt.data, pkt.pts_us, &mut decoded).unwrap();
            assert_eq!(decoded.len(), before + 1);
        }
        assert_eq!(decoded[0].format, PixelFormat::Nv12);
    }

    #[test]
    fn yuyv_webcam_frame_scales_and_roundtrips_through_encoder_and_decoder() {
        let mut frame = VideoFrame::new_yuyv(320, 180, 33_333);
        let stride = frame.strides[0];
        for y in 0..180usize {
            let row = &mut frame.planes[0][y * stride..y * stride + 320 * 2];
            for x in (0..320usize).step_by(2) {
                let luma = (24 + ((x + y) % 200)) as u8;
                let off = x * 2;
                row[off] = luma;
                row[off + 1] = 110;
                row[off + 2] = luma;
                row[off + 3] = 146;
            }
        }
        frame.validate().unwrap();

        let mut scaler = Nv12Scaler::new();
        let preview = scaler.to_nv12(&frame, 160, 90).unwrap();
        assert_eq!(preview.format, PixelFormat::Nv12);
        preview.validate().unwrap();

        let cfg = VideoEncoderConfig {
            codec: VideoCodecId::H264,
            width: 320,
            height: 180,
            fps_num: 30,
            bitrate_kbps: 1_500,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: false,
        };
        let Ok(mut enc) = FfmpegVideoEncoder::open(cfg) else {
            return;
        };
        let Ok(mut dec) = FfmpegVideoDecoder::open(VideoCodecId::H264, false) else {
            return;
        };
        let mut packets = Vec::new();
        enc.encode(&frame, &mut packets).unwrap();
        enc.flush(&mut packets).unwrap();
        assert!(!packets.is_empty());

        let mut decoded = Vec::new();
        for pkt in &packets {
            dec.decode(&pkt.data, pkt.pts_us, &mut decoded).unwrap();
        }
        assert!(!decoded.is_empty());
        assert_eq!(decoded[0].format, PixelFormat::Nv12);
        assert_eq!((decoded[0].width, decoded[0].height), (320, 180));
    }

    #[test]
    fn hardware_encoder_mid_stream_pli_live_bitrate_and_444_roundtrip() {
        let _hw_guard = HW_VIDEO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        for codec in [VideoCodecId::H264, VideoCodecId::Hevc, VideoCodecId::Av1] {
            let cfg = VideoEncoderConfig {
                codec,
                width: 640,
                height: 360,
                fps_num: 60,
                bitrate_kbps: 1_000,
                gop_secs: 2,
                chroma_444: false,
                prefer_hardware: true,
            };
            let Ok(mut enc) = FfmpegVideoEncoder::open(cfg) else {
                continue;
            };
            if !enc.is_hardware() {
                continue;
            }
            assert!(enc.unrecognized_options().is_empty());

            // 1. Every `encode()` call emits a packet immediately (0-frame lag), and a forced
            //    PLI keyframe is self-contained so a brand-new decoder can join mid-stream.
            let mut pli_packets = Vec::new();
            for i in 0..8u32 {
                if i == 5 {
                    enc.request_keyframe();
                }
                let mut frame_pkts = Vec::new();
                enc.encode(&synthetic_bgra_frame(640, 360, i), &mut frame_pkts)
                    .unwrap();
                assert_eq!(
                    frame_pkts.len(),
                    1,
                    "{codec:?} ({}) frame {i} must emit 1 packet with 0-frame lag (got {})",
                    enc.backend_label(),
                    frame_pkts.len()
                );
                if i == 0 || i == 5 {
                    assert!(
                        frame_pkts[0].is_keyframe,
                        "{codec:?} ({}) frame {i} must be a keyframe",
                        enc.backend_label()
                    );
                }
                if i >= 5 {
                    pli_packets.extend(frame_pkts);
                }
            }

            let Ok(mut fresh_dec) = FfmpegVideoDecoder::open(codec, true) else {
                continue;
            };
            fresh_dec.set_display_dimensions(640, 360);
            let mut decoded = Vec::new();
            for (j, pkt) in pli_packets.iter().enumerate() {
                let before = decoded.len();
                fresh_dec
                    .decode(&pkt.data, pkt.pts_us, &mut decoded)
                    .unwrap();
                assert_eq!(
                    decoded.len(),
                    before + 1,
                    "{codec:?} ({}) mid-stream packet {j} must decode with 0-frame lag",
                    fresh_dec.backend_label()
                );
                let src = synthetic_bgra_frame(640, 360, (5 + j) as u32);
                let err = mean_luma_error(&src, decoded.last().unwrap());
                assert!(
                    err < 12.0,
                    "{codec:?} ({}) mid-stream frame {j} luma error too high ({err:.1})",
                    fresh_dec.backend_label()
                );
            }

            // Decoder `reset()` followed by a fresh PLI keyframe recovers cleanly.
            fresh_dec.reset();
            enc.request_keyframe();
            let mut reset_pkts = Vec::new();
            let reset_src = synthetic_bgra_frame(640, 360, 8);
            enc.encode(&reset_src, &mut reset_pkts).unwrap();
            assert_eq!(reset_pkts.len(), 1);
            assert!(reset_pkts[0].is_keyframe);
            decoded.clear();
            fresh_dec
                .decode(&reset_pkts[0].data, reset_pkts[0].pts_us, &mut decoded)
                .unwrap();
            assert_eq!(decoded.len(), 1);
            assert!(mean_luma_error(&reset_src, &decoded[0]) < 12.0);

            // 2. Runtime bitrate change actually raises encoded bitrate (including NVENC in-place
            //    reconfiguration without reopening).
            let mut low_bytes = 0usize;
            for i in 9..39u32 {
                let mut pkts = Vec::new();
                enc.encode(&synthetic_bgra_frame(640, 360, i), &mut pkts)
                    .unwrap();
                low_bytes += pkts.iter().map(|p| p.data.len()).sum::<usize>();
            }
            enc.set_bitrate_kbps(8_000).unwrap();
            let mut high_bytes = 0usize;
            for i in 39..69u32 {
                let mut pkts = Vec::new();
                enc.encode(&synthetic_bgra_frame(640, 360, i), &mut pkts)
                    .unwrap();
                high_bytes += pkts.iter().map(|p| p.data.len()).sum::<usize>();
            }
            assert!(
                high_bytes > low_bytes * 2,
                "{codec:?} ({}) set_bitrate_kbps(8000) did not raise bitrate (low={low_bytes} B, high={high_bytes} B)",
                enc.backend_label()
            );

            // 3. 4:4:4 "Sharp Text" mode roundtrips cleanly through the hardware-preferred path.
            let cfg_444 = VideoEncoderConfig {
                codec,
                width: 320,
                height: 180,
                fps_num: 60,
                bitrate_kbps: 4_000,
                gop_secs: 2,
                chroma_444: true,
                prefer_hardware: true,
            };
            if let Ok(mut enc444) = FfmpegVideoEncoder::open(cfg_444)
                && let Ok(mut dec444) = FfmpegVideoDecoder::open(codec, true)
            {
                dec444.set_display_dimensions(320, 180);
                let mut pkts = Vec::new();
                for i in 0..4u32 {
                    enc444
                        .encode(&synthetic_bgra_frame(320, 180, i), &mut pkts)
                        .unwrap();
                }
                enc444.flush(&mut pkts).unwrap();
                assert!(!pkts.is_empty());
                let mut out444 = Vec::new();
                for (j, pkt) in pkts.iter().enumerate() {
                    let before = out444.len();
                    dec444.decode(&pkt.data, pkt.pts_us, &mut out444).unwrap();
                    assert_eq!(out444.len(), before + 1);
                    let src = synthetic_bgra_frame(320, 180, j as u32);
                    let err = mean_luma_error(&src, out444.last().unwrap());
                    assert!(
                        err < 12.0,
                        "{codec:?} 4:4:4 ({} -> {}) frame {j} luma error too high ({err:.1})",
                        enc444.backend_label(),
                        dec444.backend_label()
                    );
                }
            }
        }
    }
}
