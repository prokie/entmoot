//! Encoding and decoding with [`ffmpeg_rs`], which calls the GPU drivers itself instead of going
//! through FFmpeg: Media Foundation and Direct3D 11 on Windows, VA-API and Vulkan Video (NVIDIA) on
//! Linux, and optionally OpenH264 and `rav1d` on the CPU.
//!
//! It only handles 8-bit 4:2:0 video. [`open_encoder`](crate::open_encoder) and
//! [`open_decoder`](crate::open_decoder) use FFmpeg for everything else.

use bytes::Bytes;
use entmoot_proto::media::VideoCodecId;
#[cfg(target_os = "windows")]
use ffmpeg_rs::d3d11 as hardware;
#[cfg(feature = "ffmpeg-rs-software")]
use ffmpeg_rs::software;
#[cfg(target_os = "linux")]
use ffmpeg_rs::vaapi as hardware;
use ffmpeg_rs::{Codec, CpuFrame, CpuFrameMut, CpuFrameRef, CpuScaler, VideoScaler};
use hardware::{DecoderConfig, EncoderConfig};
#[cfg(target_os = "windows")]
use tracing::warn;

use crate::capture::CapturedFrame;
use crate::gpu::GpuDevice;
use crate::probe::{DecoderBackendKind, EncoderBackendKind};
use crate::swscale::Nv12Scaler;
use crate::{
    EncodeStageTimes, EncodedVideoPacket, PixelFormat, VideoDecoder, VideoEncoder,
    VideoEncoderConfig, VideoError, VideoFrame,
};

/// [`VideoEncoder::name`] and [`VideoDecoder::name`] of this backend.
const NAME: &str = "ffmpeg_rs";

const fn codec_to_native(codec: VideoCodecId) -> Codec {
    match codec {
        VideoCodecId::Av1 => Codec::Av1,
        VideoCodecId::Hevc => Codec::Hevc,
        VideoCodecId::H264 => Codec::H264,
    }
}

const fn codec_label(codec: VideoCodecId) -> &'static str {
    match codec {
        VideoCodecId::Av1 => "av1",
        VideoCodecId::Hevc => "hevc",
        VideoCodecId::H264 => "h264",
    }
}

/// The planes of `frame`, without copying them.
fn frame_ref(frame: &VideoFrame) -> Result<CpuFrameRef<'_>, VideoError> {
    let format = match frame.format {
        PixelFormat::Nv12 => ffmpeg_rs::PixelFormat::Nv12,
        PixelFormat::Bgra => ffmpeg_rs::PixelFormat::Bgra,
        PixelFormat::Rgba => ffmpeg_rs::PixelFormat::Rgba,
        PixelFormat::Yuyv => ffmpeg_rs::PixelFormat::Yuyv,
        PixelFormat::Yuv420p => ffmpeg_rs::PixelFormat::Yuv420p,
        PixelFormat::Yuv444p => ffmpeg_rs::PixelFormat::Yuv444p,
    };
    let planes: Vec<&[u8]> = frame.planes.iter().map(Vec::as_slice).collect();
    Ok(CpuFrameRef::new(
        frame.width,
        frame.height,
        format,
        &planes,
        &frame.strides,
    )?)
}

/// Converts `src` to a tightly packed `width` × `height` NV12 frame, as [`Nv12Scaler::to_nv12`].
pub(crate) fn to_nv12(
    scaler: &mut CpuScaler,
    src: &VideoFrame,
    width: u32,
    height: u32,
) -> Result<VideoFrame, VideoError> {
    let mut out = VideoFrame::new_nv12(width, height, src.pts_us);
    let (y, uv) = out.planes.split_at_mut(1);
    let stride = width as usize;
    let mut target = CpuFrameMut::from_nv12(width, height, &mut y[0], stride, &mut uv[0], stride)?;
    scaler.scale(&frame_ref(src)?, &mut target)?;
    Ok(out)
}

#[cfg(target_os = "windows")]
mod gpu {
    //! The Direct3D 11 devices that encoders and decoders use.

    use std::sync::{Mutex, PoisonError};

    use ffmpeg_rs::d3d11::{Device, SharedTexture};
    use windows::core::Interface;

    use super::GpuDevice;
    use crate::gpu::GpuFrame;

    /// The device of all decoders, and of encoders for frames in CPU memory.
    ///
    /// `ffmpeg_rs` can't release AV1 decoders on AMD GPUs, but uses them again for later videos on
    /// the same device, so there must not be one device per stream.
    static SHARED: Mutex<Option<Device>> = Mutex::new(None);

    pub(super) fn shared() -> ffmpeg_rs::Result<Device> {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        match &*shared {
            Some(device) => Ok(device.clone()),
            None => Ok(shared.insert(Device::open()?).clone()),
        }
    }

    /// Makes later encoders and decoders open the GPU again: after a driver update or crash, a
    /// device stays unusable.
    pub(super) fn forget_shared() {
        *SHARED.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The device that `device`'s frames were captured on.
    pub(super) fn of_capture(device: &GpuDevice) -> ffmpeg_rs::Result<Device> {
        // SAFETY: The pointer is that of a live device. `GpuDevice` has already protected the
        // device's context for use by several threads.
        unsafe { Device::from_raw(device.d3d_device().as_raw()) }
    }

    /// The texture of `frame`, for an encoder on `device`.
    pub(super) fn texture(device: &Device, frame: &GpuFrame) -> ffmpeg_rs::Result<SharedTexture> {
        // SAFETY: The pointer is that of a live texture, which has the size of the frame.
        unsafe { SharedTexture::from_raw(device, frame.texture().as_raw(), 0) }
    }
}

/// Whether hardware decoders for AV1 and for other codecs must not be open at the same time.
///
/// AMD's Windows driver then drops pictures of one of them without reporting an error, in FFmpeg as
/// well (seen with Adrenalin 26.12.1).
pub(crate) fn av1_disturbs_other_decoders() -> bool {
    #[cfg(target_os = "windows")]
    {
        gpu::shared().is_ok_and(|device| {
            let name = device.driver();
            name.contains("AMD") || name.contains("Radeon")
        })
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Opens Vulkan Video if the GPU is from NVIDIA. Others use VA-API, and never ran the Vulkan code.
#[cfg(target_os = "linux")]
fn open_vulkan() -> ffmpeg_rs::Result<ffmpeg_rs::vulkan::Device> {
    let device = ffmpeg_rs::vulkan::Device::open()?;
    if device.driver().contains("NVIDIA") {
        Ok(device)
    } else {
        Err(ffmpeg_rs::Error::NotAvailable("no NVIDIA GPU"))
    }
}

enum EncoderSession {
    #[cfg(target_os = "windows")]
    D3d11 {
        encoder: Box<ffmpeg_rs::d3d11::Encoder>,
        /// The device of captured frames, while they are encoded without leaving the GPU.
        gpu_input: Option<ffmpeg_rs::d3d11::Device>,
    },
    #[cfg(target_os = "linux")]
    Vaapi(Box<ffmpeg_rs::vaapi::Encoder>),
    #[cfg(target_os = "linux")]
    Vulkan(Box<ffmpeg_rs::vulkan::Encoder>),
    #[cfg(feature = "ffmpeg-rs-software")]
    Software(Box<software::Encoder>),
}

impl EncoderSession {
    fn encoder(&mut self) -> &mut dyn ffmpeg_rs::VideoEncoder {
        match self {
            #[cfg(target_os = "windows")]
            Self::D3d11 { encoder, .. } => encoder.as_mut(),
            #[cfg(target_os = "linux")]
            Self::Vaapi(encoder) => encoder.as_mut(),
            #[cfg(target_os = "linux")]
            Self::Vulkan(encoder) => encoder.as_mut(),
            #[cfg(feature = "ffmpeg-rs-software")]
            Self::Software(encoder) => encoder.as_mut(),
        }
    }

    fn stage_times(&self) -> EncodeStageTimes {
        let times = match self {
            #[cfg(target_os = "windows")]
            Self::D3d11 { encoder, .. } => encoder.last_stage_times(),
            #[cfg(target_os = "linux")]
            Self::Vaapi(encoder) => encoder.last_stage_times(),
            #[cfg(target_os = "linux")]
            Self::Vulkan(encoder) => encoder.last_stage_times(),
            #[cfg(feature = "ffmpeg-rs-software")]
            Self::Software(encoder) => encoder.last_stage_times(),
        };
        EncodeStageTimes {
            convert: times.convert,
            upload: times.upload,
            encode: times.encode,
        }
    }

    fn backend(&self) -> EncoderBackendKind {
        match self {
            #[cfg(target_os = "windows")]
            Self::D3d11 { .. } => EncoderBackendKind::MediaFoundation,
            #[cfg(target_os = "linux")]
            Self::Vaapi(_) => EncoderBackendKind::Vaapi,
            #[cfg(target_os = "linux")]
            Self::Vulkan(_) => EncoderBackendKind::Vulkan,
            #[cfg(feature = "ffmpeg-rs-software")]
            Self::Software(_) => EncoderBackendKind::Software,
        }
    }

    fn has_gpu_input(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            matches!(
                self,
                Self::D3d11 {
                    gpu_input: Some(_),
                    ..
                }
            )
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }
}

/// [`VideoEncoder`] of the `ffmpeg_rs` library. Every frame is encoded before the call returns, and
/// the bitrate changes without a keyframe.
pub struct NativeVideoEncoder {
    cfg: VideoEncoderConfig,
    session: EncoderSession,
    /// Shrinks GPU frames that the encoder can't read there before they are copied out.
    nv12_scaler: Nv12Scaler,
    last_stage_times: EncodeStageTimes,
}

impl NativeVideoEncoder {
    /// Opens the GPU's encoder, for encoding frames captured on `device` if there is one. If the
    /// encoder can read them there, [`VideoEncoder::encode_captured`] leaves them in GPU memory.
    ///
    /// # Errors
    /// [`VideoError::InvalidConfig`] or [`VideoError::InvalidDimensions`] for settings that no
    /// encoder supports or for 4:4:4, and [`VideoError::Native`] if the GPU can't encode this.
    pub fn open_hardware(
        cfg: VideoEncoderConfig,
        device: Option<GpuDevice>,
    ) -> Result<Self, VideoError> {
        let config = encoder_config(cfg)?;
        let device = device.filter(|d| crate::gpu_input_enabled() && d.has_video_processor());
        Ok(Self::new(cfg, open_hardware_session(config, device)?))
    }

    /// Opens the encoder that runs on the CPU, which only supports H.264.
    ///
    /// # Errors
    /// As [`Self::open_hardware`].
    #[cfg(feature = "ffmpeg-rs-software")]
    pub fn open_software(cfg: VideoEncoderConfig) -> Result<Self, VideoError> {
        let encoder = software::Encoder::new(encoder_config(cfg)?)?;
        Ok(Self::new(cfg, EncoderSession::Software(Box::new(encoder))))
    }

    fn new(cfg: VideoEncoderConfig, session: EncoderSession) -> Self {
        Self {
            cfg,
            session,
            nv12_scaler: Nv12Scaler::new(),
            last_stage_times: EncodeStageTimes::default(),
        }
    }

    /// Encodes a captured frame without it leaving the GPU. Returns `false` if the encoder can't
    /// read it there, or not anymore.
    #[cfg(target_os = "windows")]
    fn encode_gpu_frame(
        &mut self,
        frame: &crate::gpu::GpuFrame,
        out: &mut Vec<EncodedVideoPacket>,
    ) -> bool {
        let (encoder, gpu_input) = match &mut self.session {
            EncoderSession::D3d11 { encoder, gpu_input } => (encoder, gpu_input),
            #[cfg(feature = "ffmpeg-rs-software")]
            EncoderSession::Software(_) => return false,
        };
        let Some(device) = gpu_input else {
            return false;
        };
        let encoded = gpu::texture(device, frame)
            .and_then(|texture| encoder.encode_texture(&texture, frame.pts_us()));
        match encoded {
            Ok(packet) => {
                self.last_stage_times = self.session.stage_times();
                out.push(packet_from_native(packet));
                true
            }
            Err(e) => {
                warn!(
                    error = %e,
                    codec = ?self.cfg.codec,
                    "encoding captured frames on the GPU failed; they go through the CPU from now on"
                );
                *gpu_input = None;
                // The stream may have lost a picture.
                self.request_keyframe();
                false
            }
        }
    }
}

/// Checks `cfg` and translates it for `ffmpeg_rs`.
fn encoder_config(cfg: VideoEncoderConfig) -> Result<EncoderConfig, VideoError> {
    cfg.validate()?;
    if cfg.chroma_444 {
        return Err(VideoError::InvalidConfig("ffmpeg_rs has no 4:4:4 encoder"));
    }
    Ok(EncoderConfig {
        codec: codec_to_native(cfg.codec),
        width: cfg.width,
        height: cfg.height,
        frame_rate: cfg.fps_num,
        bitrate: cfg.bitrate_kbps * 1_000,
        keyframe_interval: Some(cfg.fps_num * cfg.gop_secs),
    })
}

#[cfg(target_os = "windows")]
fn open_hardware_session(
    config: EncoderConfig,
    capture: Option<GpuDevice>,
) -> ffmpeg_rs::Result<EncoderSession> {
    use ffmpeg_rs::d3d11::Encoder;

    let on_capture_device = capture.map(|device| {
        let device = gpu::of_capture(&device)?;
        let encoder = Encoder::new(&device, config)?;
        Ok::<_, ffmpeg_rs::Error>(EncoderSession::D3d11 {
            encoder: Box::new(encoder),
            gpu_input: Some(device),
        })
    });
    let gpu_error = match on_capture_device {
        Some(Ok(session)) => return Ok(session),
        Some(Err(e)) => Some(e),
        None => None,
    };
    let encoder = Encoder::new(&gpu::shared()?, config)?;
    // Says nothing if there is no encoder at all.
    if let Some(e) = gpu_error {
        warn!(
            error = %e,
            codec = ?config.codec,
            "encoder can't read captured frames on the GPU; they go through the CPU"
        );
    }
    Ok(EncoderSession::D3d11 {
        encoder: Box::new(encoder),
        gpu_input: None,
    })
}

#[cfg(target_os = "linux")]
fn open_hardware_session(
    config: EncoderConfig,
    _capture: Option<GpuDevice>,
) -> ffmpeg_rs::Result<EncoderSession> {
    use ffmpeg_rs::{vaapi, vulkan};

    let on_vaapi = vaapi::Display::open().and_then(|d| vaapi::Encoder::new(&d, config));
    match on_vaapi {
        Ok(encoder) => Ok(EncoderSession::Vaapi(Box::new(encoder))),
        Err(e) => open_vulkan()
            .and_then(|device| vulkan::Encoder::new(&device, config))
            .map(|encoder| EncoderSession::Vulkan(Box::new(encoder)))
            .map_err(|_| e),
    }
}

fn packet_from_native(packet: ffmpeg_rs::EncodedPacket) -> EncodedVideoPacket {
    EncodedVideoPacket {
        data: Bytes::from(packet.data),
        pts_us: packet.pts_us,
        is_keyframe: packet.is_keyframe,
    }
}

impl VideoEncoder for NativeVideoEncoder {
    fn codec(&self) -> VideoCodecId {
        self.cfg.codec
    }

    fn name(&self) -> &str {
        NAME
    }

    fn backend_kind(&self) -> EncoderBackendKind {
        self.session.backend()
    }

    fn backend_label(&self) -> String {
        let input = if self.session.has_gpu_input() {
            ", GPU input"
        } else {
            ""
        };
        format!(
            "{NAME} {} ({}{input})",
            codec_label(self.cfg.codec),
            self.session.backend()
        )
    }

    fn request_keyframe(&mut self) {
        self.session.encoder().request_keyframe();
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError> {
        let bitrate_kbps = bitrate_kbps.clamp(200, 150_000);
        self.session.encoder().set_bitrate(bitrate_kbps * 1_000)?;
        self.cfg.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    fn set_dimensions(&mut self, width: u32, height: u32) -> Result<(), VideoError> {
        let cfg = VideoEncoderConfig {
            width,
            height,
            ..self.cfg
        };
        cfg.validate()?;
        self.session.encoder().set_dimensions(width, height)?;
        self.cfg = cfg;
        Ok(())
    }

    fn encode(
        &mut self,
        frame: &VideoFrame,
        out: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), VideoError> {
        frame.validate()?;
        let packet = self
            .session
            .encoder()
            .encode(&frame_ref(frame)?, frame.pts_us)?;
        self.last_stage_times = self.session.stage_times();
        out.push(packet_from_native(packet));
        Ok(())
    }

    fn encode_captured(
        &mut self,
        frame: &CapturedFrame,
        out: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), VideoError> {
        if let CapturedFrame::Cpu(frame) = frame {
            return self.encode(frame, out);
        }
        #[cfg(target_os = "windows")]
        if let CapturedFrame::Gpu(gpu_frame) = frame
            && self.encode_gpu_frame(gpu_frame, out)
        {
            return Ok(());
        }
        let started = std::time::Instant::now();
        let (width, height) = (self.cfg.width, self.cfg.height);
        let downloaded = self.nv12_scaler.captured_to_nv12(frame, width, height)?;
        let read_back = started.elapsed();
        self.encode(&downloaded, out)?;
        self.last_stage_times.convert += read_back;
        Ok(())
    }

    fn flush(&mut self, _out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError> {
        Ok(())
    }

    fn last_stage_times(&self) -> EncodeStageTimes {
        self.last_stage_times
    }
}

/// [`VideoDecoder`] of the `ffmpeg_rs` library.
pub struct NativeVideoDecoder {
    codec: VideoCodecId,
    backend: DecoderBackendKind,
    decoder: Box<dyn ffmpeg_rs::VideoDecoder>,
    display_size: Option<(u32, u32)>,
}

impl NativeVideoDecoder {
    /// Opens the GPU's decoder.
    ///
    /// # Errors
    /// [`VideoError::Native`] if the GPU can't decode this codec. Whether it supports a stream's
    /// size and format only turns out at the first keyframe.
    pub fn open_hardware(codec: VideoCodecId) -> Result<Self, VideoError> {
        let (decoder, backend) = open_hardware_decoder(decoder_config(codec))?;
        Ok(Self::new(codec, backend, decoder))
    }

    /// Opens the decoder that runs on the CPU, which supports H.264 and AV1.
    ///
    /// # Errors
    /// [`VideoError::Native`] for HEVC.
    #[cfg(feature = "ffmpeg-rs-software")]
    pub fn open_software(codec: VideoCodecId) -> Result<Self, VideoError> {
        let decoder = software::Decoder::new(decoder_config(codec))?;
        let backend = DecoderBackendKind::Software;
        Ok(Self::new(codec, backend, Box::new(decoder)))
    }

    fn new(
        codec: VideoCodecId,
        backend: DecoderBackendKind,
        decoder: Box<dyn ffmpeg_rs::VideoDecoder>,
    ) -> Self {
        Self {
            codec,
            backend,
            decoder,
            display_size: None,
        }
    }
}

const fn decoder_config(codec: VideoCodecId) -> DecoderConfig {
    DecoderConfig {
        codec: codec_to_native(codec),
        // Our encoders make no B-frames.
        low_delay: true,
    }
}

#[cfg(target_os = "windows")]
fn open_hardware_decoder(
    config: DecoderConfig,
) -> ffmpeg_rs::Result<(Box<dyn ffmpeg_rs::VideoDecoder>, DecoderBackendKind)> {
    let decoder = ffmpeg_rs::d3d11::Decoder::new(&gpu::shared()?, config)?;
    Ok((Box::new(decoder), DecoderBackendKind::D3d11va))
}

#[cfg(target_os = "linux")]
fn open_hardware_decoder(
    config: DecoderConfig,
) -> ffmpeg_rs::Result<(Box<dyn ffmpeg_rs::VideoDecoder>, DecoderBackendKind)> {
    use ffmpeg_rs::{vaapi, vulkan};

    let on_vaapi = vaapi::Display::open().and_then(|d| vaapi::Decoder::new(&d, config));
    match on_vaapi {
        Ok(decoder) => Ok((Box::new(decoder), DecoderBackendKind::Vaapi)),
        Err(e) => {
            let decoder = open_vulkan()
                .and_then(|device| vulkan::Decoder::new(&device, config))
                .map_err(|_| e)?;
            Ok((Box::new(decoder), DecoderBackendKind::Vulkan))
        }
    }
}

/// Copies a decoded picture, cropped to `display_size` if the picture is larger.
fn frame_from_native(
    frame: &CpuFrame,
    pts_us: u64,
    display_size: Option<(u32, u32)>,
) -> Option<VideoFrame> {
    // Some encoders pad pictures without saying so in the stream.
    let crop = |decoded: u32, display: Option<u32>| {
        let even = decoded & !1;
        display.map_or(even, |display| display.min(even))
    };
    let width = crop(frame.width(), display_size.map(|size| size.0));
    let height = crop(frame.height(), display_size.map(|size| size.1));
    if width < 2 || height < 2 {
        return None;
    }
    let (row_bytes, rows) = (width as usize, height as usize);
    let plane = |index: usize, rows: usize| {
        let mut out = Vec::with_capacity(row_bytes * rows);
        for row in frame.plane(index).chunks(frame.stride(index)).take(rows) {
            out.extend_from_slice(&row[..row_bytes]);
        }
        out
    };
    Some(VideoFrame {
        width,
        height,
        format: PixelFormat::Nv12,
        pts_us,
        planes: vec![plane(0, rows), plane(1, rows / 2)],
        strides: vec![row_bytes; 2],
    })
}

impl VideoDecoder for NativeVideoDecoder {
    fn codec(&self) -> VideoCodecId {
        self.codec
    }

    fn name(&self) -> &str {
        NAME
    }

    fn backend_kind(&self) -> DecoderBackendKind {
        self.backend
    }

    fn backend_label(&self) -> String {
        format!("{NAME} {} ({})", codec_label(self.codec), self.backend)
    }

    fn decode(
        &mut self,
        packet: &[u8],
        pts_us: u64,
        out: &mut Vec<VideoFrame>,
    ) -> Result<(), VideoError> {
        if packet.is_empty() {
            return Ok(());
        }
        let decoded = self.decoder.decode(packet, pts_us);
        #[cfg(target_os = "windows")]
        if self.is_hardware() && matches!(decoded, Err(ffmpeg_rs::Error::Driver { .. })) {
            gpu::forget_shared();
        }
        out.extend(
            decoded?
                .iter()
                .filter_map(|f| frame_from_native(&f.frame, f.pts_us, self.display_size)),
        );
        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<VideoFrame>) -> Result<(), VideoError> {
        out.extend(
            self.decoder
                .flush()?
                .iter()
                .filter_map(|f| frame_from_native(&f.frame, f.pts_us, self.display_size)),
        );
        Ok(())
    }

    fn reset(&mut self) {
        // The pictures belong to the part of the stream that is skipped.
        let _ = self.decoder.flush();
    }

    fn set_display_dimensions(&mut self, width: u32, height: u32) {
        let is_valid = |size: u32| size >= 2 && size.is_multiple_of(2);
        self.display_size = (is_valid(width) && is_valid(height)).then_some((width, height));
    }
}

/// Encoding frames that are in GPU memory. Each test does nothing without a GPU that can do this.
/// Decoding is up to FFmpeg's software decoders, because tests of other modules use the GPU's.
#[cfg(all(test, target_os = "windows"))]
mod gpu_input_tests {
    use super::*;
    use crate::FfmpegVideoDecoder;
    use crate::d3d11::tests::{solid_bgra, test_device, upload};
    use crate::tests::HW_VIDEO_TEST_LOCK;

    const WHITE: ([u8; 4], [u8; 3]) = ([255, 255, 255, 255], [235, 128, 128]);
    const RED: ([u8; 4], [u8; 3]) = ([0, 0, 255, 255], [63, 102, 240]);
    /// Captured windows can have see-through pixels, which must not be darker.
    const CLEAR_BLUE: ([u8; 4], [u8; 3]) = ([255, 0, 0, 0], [32, 240, 118]);

    struct Stream {
        enc: NativeVideoEncoder,
        dec: FfmpegVideoDecoder,
        next_pts_us: u64,
    }

    impl Stream {
        /// Opens a stream for every codec that the GPU encodes. It must read `device`'s frames.
        fn open_all(device: &GpuDevice) -> Vec<Self> {
            [VideoCodecId::H264, VideoCodecId::Hevc, VideoCodecId::Av1]
                .into_iter()
                .filter_map(|codec| {
                    let cfg = VideoEncoderConfig {
                        width: 640,
                        height: 360,
                        bitrate_kbps: 4_000,
                        ..VideoEncoderConfig::preset_1080p60(codec)
                    };
                    let enc = NativeVideoEncoder::open_hardware(cfg, Some(device.clone())).ok()?;
                    assert!(enc.session.has_gpu_input() || !crate::gpu_input_enabled());
                    let dec = FfmpegVideoDecoder::open(codec, false).ok()?;
                    enc.session.has_gpu_input().then_some(Self {
                        enc,
                        dec,
                        next_pts_us: 1_000,
                    })
                })
                .collect()
        }

        /// Encodes `frame`, checks that it decodes to a `want` (Y, Cb, Cr) picture of the
        /// encoder's size, and returns whether it is a keyframe.
        fn send(&mut self, frame: impl Into<CapturedFrame>, want: [u8; 3]) -> bool {
            let label = self.enc.backend_label();
            let pts_us = self.next_pts_us;
            self.next_pts_us += 16_667;
            let mut packets = Vec::new();
            self.enc
                .encode_captured(&frame.into().with_pts_us(pts_us), &mut packets)
                .expect("encode");
            assert_eq!(packets.len(), 1, "{label}");
            assert_eq!(packets[0].pts_us, pts_us, "{label}");

            let (width, height) = (self.enc.cfg.width, self.enc.cfg.height);
            let mut pictures = Vec::new();
            self.dec.set_display_dimensions(width, height);
            self.dec
                .decode(&packets[0].data, pts_us, &mut pictures)
                .expect("decode");
            let picture = pictures.pop().expect("a decoded picture");
            assert_eq!((picture.width, picture.height), (width, height), "{label}");
            let (w, h) = (width as usize, height as usize);
            // Near all corners and in the middle, to notice wrong scaling.
            for (x, y) in [
                (8, 8),
                (w - 8, 8),
                (w / 2, h / 2),
                (8, h - 8),
                (w - 8, h - 8),
            ] {
                let uv = w * (y / 2) + (x & !1);
                let got = [
                    picture.planes[0][w * y + x],
                    picture.planes[1][uv],
                    picture.planes[1][uv + 1],
                ];
                assert!(
                    got.iter().zip(want).all(|(&g, w)| g.abs_diff(w) <= 4),
                    "{label}: decoded {got:?} at {x},{y}, want {want:?}"
                );
            }
            packets[0].is_keyframe
        }
    }

    #[test]
    fn captured_frames_are_encoded_on_the_gpu() {
        let _hw_guard = HW_VIDEO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(device) = test_device() else { return };
        for mut stream in Stream::open_all(&device) {
            // Larger than the encoded size, so the GPU scales as well.
            let gpu = |bgra| upload(&device, &solid_bgra(1280, 720, bgra));
            let red = gpu(RED.0);
            assert!(stream.send(gpu(WHITE.0), WHITE.1), "starts with a keyframe");
            assert!(!stream.send(red.clone(), RED.1));
            // A viewer joining a static screen: the same frame again, as a keyframe.
            stream.enc.request_keyframe();
            assert!(stream.send(red.clone(), RED.1));
            assert!(!stream.send(gpu(CLEAR_BLUE.0), CLEAR_BLUE.1));
            // Frames in CPU memory are uploaded.
            assert!(!stream.send(solid_bgra(640, 360, WHITE.0), WHITE.1));

            stream.enc.set_bitrate_kbps(6_000).expect("set bitrate");
            assert!(!stream.send(red.clone(), RED.1), "needs no keyframe");
            stream.enc.set_dimensions(800, 600).expect("set dimensions");
            assert!(stream.send(red, RED.1), "a new size starts with a keyframe");
            assert!(stream.enc.session.has_gpu_input());
        }
    }

    #[test]
    fn a_frame_of_another_gpu_device_moves_the_stream_to_the_cpu() {
        let _hw_guard = HW_VIDEO_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (Some(device), Some(other)) = (test_device(), test_device()) else {
            return;
        };
        for mut stream in Stream::open_all(&device) {
            assert!(stream.send(upload(&device, &solid_bgra(640, 360, WHITE.0)), WHITE.1));
            let foreign = upload(&other, &solid_bgra(640, 360, RED.0));
            assert!(stream.send(foreign, RED.1), "continues with a keyframe");
            assert!(!stream.enc.session.has_gpu_input());
            let blue = upload(&device, &solid_bgra(640, 360, CLEAR_BLUE.0));
            assert!(!stream.send(blue, CLEAR_BLUE.1));
        }
    }
}
