//! Low-latency hardware & software video encoding via `libavcodec` behind the [`VideoEncoder`]
//! trait boundary.

use std::collections::VecDeque;
use std::ffi::{CString, c_int};
use std::ptr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use bytes::Bytes;
use entmoot_proto::media::VideoCodecId;
use tracing::{debug, info, warn};

use crate::ffi::{
    AVERROR_EAGAIN, AVERROR_EOF, AvBufferRef, AvCodecContext, AvDictionary, AvFrame, AvPacket,
    check_av, init_ffmpeg_logging, pixel_format_to_av, raw,
};
use crate::probe::EncoderBackendKind;
use crate::swscale::{SwsConverter, SwsPlanes, SwsPlanesMut};
use crate::{EncodedVideoPacket, PixelFormat, VideoError, VideoFrame};

/// Configuration for opening a [`VideoEncoder`] session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoEncoderConfig {
    /// Target bitstream codec (`Av1`, `Hevc`, or `H264`).
    pub codec: VideoCodecId,
    /// Encoded frame width in pixels (must be even, `16..=7680`).
    pub width: u32,
    /// Encoded frame height in pixels (must be even, `16..=4320`).
    pub height: u32,
    /// Target framerate numerator (e.g. `60` or `120`).
    pub fps_num: u32,
    /// Target average bitrate in kbps (e.g. `12_000` for 1080p60, `22_000` for 1440p60).
    pub bitrate_kbps: u32,
    /// Keyframe interval in seconds (default `2` seconds).
    pub gop_secs: u32,
    /// Request 4:4:4 chroma subsampling for razor-sharp desktop text where supported.
    pub chroma_444: bool,
    /// Prefer GPU hardware encoding (NVENC / VA-API / AMF / QSV) before falling back to CPU.
    pub prefer_hardware: bool,
}

impl VideoEncoderConfig {
    /// 1080p @ 60 fps, 12 Mbps low-latency preset.
    pub const fn preset_1080p60(codec: VideoCodecId) -> Self {
        Self {
            codec,
            width: 1920,
            height: 1080,
            fps_num: 60,
            bitrate_kbps: 12_000,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        }
    }

    /// 1440p @ 60 fps, 22 Mbps high-clarity fiber preset.
    pub const fn preset_1440p60(codec: VideoCodecId) -> Self {
        Self {
            codec,
            width: 2560,
            height: 1440,
            fps_num: 60,
            bitrate_kbps: 22_000,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        }
    }

    /// 4K (2160p) @ 60 fps, 35 Mbps fiber preset.
    pub const fn preset_4k60(codec: VideoCodecId) -> Self {
        Self {
            codec,
            width: 3840,
            height: 2160,
            fps_num: 60,
            bitrate_kbps: 35_000,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        }
    }

    /// 1440p @ 120 fps, 35 Mbps competitive gaming preset.
    pub const fn preset_1440p120(codec: VideoCodecId) -> Self {
        Self {
            codec,
            width: 2560,
            height: 1440,
            fps_num: 120,
            bitrate_kbps: 35_000,
            gop_secs: 2,
            chroma_444: false,
            prefer_hardware: true,
        }
    }

    fn validate(self) -> Result<(), VideoError> {
        if !(16..=7680).contains(&self.width)
            || !(16..=4320).contains(&self.height)
            || !self.width.is_multiple_of(2)
            || !self.height.is_multiple_of(2)
        {
            return Err(VideoError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if !(1..=240).contains(&self.fps_num) {
            return Err(VideoError::InvalidConfig("fps_num must be 1..=240"));
        }
        if !(200..=150_000).contains(&self.bitrate_kbps) {
            return Err(VideoError::InvalidConfig(
                "bitrate_kbps must be 200..=150_000",
            ));
        }
        Ok(())
    }
}

/// Time one [`VideoEncoder::encode`] call spent in each stage, for telemetry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeStageTimes {
    /// Converting (or copying) the frame into the encoder's input pixel format on the CPU.
    pub convert: Duration,
    /// Uploading the converted frame into GPU memory (zero for encoders that read CPU memory).
    pub upload: Duration,
    /// Submitting the frame to the codec and collecting the packets it emits.
    pub encode: Duration,
}

/// Abstract low-latency video encoder seam (Stage 1: FFmpeg `libavcodec`; Stage 2: Vulkan Video).
pub trait VideoEncoder: Send {
    /// Bitstream codec produced by this encoder.
    fn codec(&self) -> VideoCodecId;

    /// Human-readable backend identifier (e.g. `"hevc_vaapi (VA-API)"`).
    fn backend_label(&self) -> String;

    /// True if running on dedicated GPU hardware.
    fn is_hardware(&self) -> bool;

    /// Forces the very next submitted frame to be encoded as an IDR keyframe (PLI response).
    fn request_keyframe(&mut self);

    /// Adjusts target encoding bitrate at runtime (`200..=150_000` kbps).
    ///
    /// Backends that support dynamic in-place bitrate updates (`libx264`, NVENC) adjust
    /// immediately; backends that ignore post-open `bit_rate` writes (VA-API, `libx265`,
    /// `libsvtav1`, AMF, QuickSync) transparently reopen the encoder at the new bitrate and
    /// emit an IDR keyframe on the next frame.
    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError>;

    /// Changes the encoded frame size (even, `16..=7680` × `16..=4320`), e.g. after the captured
    /// window was resized. The next frame starts a new IDR GOP at the new size; frames of any
    /// other size are scaled to it.
    fn set_dimensions(&mut self, width: u32, height: u32) -> Result<(), VideoError>;

    /// Encodes one input [`VideoFrame`] (BGRA, RGBA, NV12, YUV420P, or YUV444P) and appends any
    /// emitted [`EncodedVideoPacket`]s into `out`.
    fn encode(
        &mut self,
        frame: &VideoFrame,
        out: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), VideoError>;

    /// Flushes any delayed packets out of the encoder pipeline at stream shutdown.
    fn flush(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError>;

    /// Appends packets finished since the last call into `out`, without submitting a frame.
    ///
    /// Encoders that work on their own threads (SVT-AV1) may finish a frame after
    /// [`Self::encode`] returned; without polling, its packet would wait for the next frame,
    /// which never comes on a static screen.
    fn poll(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError> {
        let _ = out;
        Ok(())
    }

    /// Stage times of the last successful [`Self::encode`] call (zero if the backend doesn't
    /// measure them).
    fn last_stage_times(&self) -> EncodeStageTimes {
        EncodeStageTimes::default()
    }
}

#[derive(Clone, Copy)]
struct EncoderCandidate {
    ffmpeg_name: &'static str,
    backend: EncoderBackendKind,
    sw_pix_fmt: raw::AVPixelFormat,
    uses_vaapi_frames: bool,
}

fn encoder_candidates(
    codec: VideoCodecId,
    chroma_444: bool,
    prefer_hardware: bool,
) -> Vec<EncoderCandidate> {
    let sw_fmt = if chroma_444 {
        raw::AVPixelFormat_AV_PIX_FMT_YUV444P
    } else {
        raw::AVPixelFormat_AV_PIX_FMT_YUV420P
    };
    let nvenc_fmt = if chroma_444 {
        raw::AVPixelFormat_AV_PIX_FMT_YUV444P
    } else {
        raw::AVPixelFormat_AV_PIX_FMT_NV12
    };

    let mut hw = Vec::new();
    let mut sw = Vec::new();

    match codec {
        VideoCodecId::Av1 => {
            if !chroma_444 {
                hw.push(EncoderCandidate {
                    ffmpeg_name: "av1_nvenc",
                    backend: EncoderBackendKind::Nvenc,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: false,
                });
                #[cfg(target_os = "linux")]
                hw.push(EncoderCandidate {
                    ffmpeg_name: "av1_vaapi",
                    backend: EncoderBackendKind::Vaapi,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: true,
                });
                hw.push(EncoderCandidate {
                    ffmpeg_name: "av1_amf",
                    backend: EncoderBackendKind::Amf,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: false,
                });
                hw.push(EncoderCandidate {
                    ffmpeg_name: "av1_qsv",
                    backend: EncoderBackendKind::Qsv,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: false,
                });
            }
            sw.push(EncoderCandidate {
                ffmpeg_name: "libsvtav1",
                backend: EncoderBackendKind::Software,
                sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_YUV420P,
                uses_vaapi_frames: false,
            });
        }
        VideoCodecId::Hevc => {
            hw.push(EncoderCandidate {
                ffmpeg_name: "hevc_nvenc",
                backend: EncoderBackendKind::Nvenc,
                sw_pix_fmt: nvenc_fmt,
                uses_vaapi_frames: false,
            });
            if !chroma_444 {
                #[cfg(target_os = "linux")]
                hw.push(EncoderCandidate {
                    ffmpeg_name: "hevc_vaapi",
                    backend: EncoderBackendKind::Vaapi,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: true,
                });
                hw.push(EncoderCandidate {
                    ffmpeg_name: "hevc_amf",
                    backend: EncoderBackendKind::Amf,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: false,
                });
                hw.push(EncoderCandidate {
                    ffmpeg_name: "hevc_qsv",
                    backend: EncoderBackendKind::Qsv,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: false,
                });
            }
            sw.push(EncoderCandidate {
                ffmpeg_name: "libx265",
                backend: EncoderBackendKind::Software,
                sw_pix_fmt: sw_fmt,
                uses_vaapi_frames: false,
            });
        }
        VideoCodecId::H264 => {
            hw.push(EncoderCandidate {
                ffmpeg_name: "h264_nvenc",
                backend: EncoderBackendKind::Nvenc,
                sw_pix_fmt: nvenc_fmt,
                uses_vaapi_frames: false,
            });
            if !chroma_444 {
                #[cfg(target_os = "linux")]
                hw.push(EncoderCandidate {
                    ffmpeg_name: "h264_vaapi",
                    backend: EncoderBackendKind::Vaapi,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: true,
                });
                hw.push(EncoderCandidate {
                    ffmpeg_name: "h264_amf",
                    backend: EncoderBackendKind::Amf,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: false,
                });
                hw.push(EncoderCandidate {
                    ffmpeg_name: "h264_qsv",
                    backend: EncoderBackendKind::Qsv,
                    sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_NV12,
                    uses_vaapi_frames: false,
                });
            }
            sw.push(EncoderCandidate {
                ffmpeg_name: "libx264",
                backend: EncoderBackendKind::Software,
                sw_pix_fmt: sw_fmt,
                uses_vaapi_frames: false,
            });
        }
    }

    if prefer_hardware {
        hw.extend(sw);
        hw
    } else {
        sw
    }
}

/// FFmpeg `libavcodec` video encoder supporting NVENC, VA-API, AMF, QuickSync, and CPU fallbacks
/// (`libsvtav1`, `libx265`, `libx264`).
pub struct FfmpegVideoEncoder {
    cfg: VideoEncoderConfig,
    candidate: EncoderCandidate,
    backend: EncoderBackendKind,
    ffmpeg_name: &'static str,
    ctx: AvCodecContext,
    _hw_device_ctx: Option<AvBufferRef>,
    hw_frames_ctx: Option<AvBufferRef>,
    sw_pix_fmt: raw::AVPixelFormat,
    sw_frame: AvFrame,
    hw_frame: Option<AvFrame>,
    packet: AvPacket,
    sws: SwsConverter,
    next_frame_idx: i64,
    /// Codec pts and capture timestamp of each frame sent but not yet emitted as a packet.
    pending_pts_us: VecDeque<(i64, u64)>,
    force_keyframe: bool,
    unrecognized_options: Vec<String>,
    last_stage_times: EncodeStageTimes,
}

impl FfmpegVideoEncoder {
    /// Opens the best available encoder matching `cfg`, probing hardware backends first when
    /// `cfg.prefer_hardware` is true and falling back cleanly to CPU software encoding.
    pub fn open(cfg: VideoEncoderConfig) -> Result<Self, VideoError> {
        init_ffmpeg_logging();
        cfg.validate()?;

        let candidates = encoder_candidates(cfg.codec, cfg.chroma_444, cfg.prefer_hardware);
        let mut last_err = None;

        for candidate in candidates {
            match Self::try_open_candidate(cfg, &candidate) {
                Ok(enc) => {
                    info!(
                        codec = ?cfg.codec,
                        backend = %enc.backend,
                        ffmpeg_name = enc.ffmpeg_name,
                        width = cfg.width,
                        height = cfg.height,
                        fps = cfg.fps_num,
                        bitrate_kbps = cfg.bitrate_kbps,
                        chroma_444 = cfg.chroma_444,
                        "opened video encoder"
                    );
                    return Ok(enc);
                }
                Err(e) => {
                    debug!(
                        codec = ?cfg.codec,
                        candidate = candidate.ffmpeg_name,
                        error = %e,
                        "encoder candidate unavailable; trying fallback"
                    );
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or(VideoError::NoEncoderAvailable(cfg.codec)))
    }

    /// Returns the selected acceleration backend kind.
    pub const fn backend_kind(&self) -> EncoderBackendKind {
        self.backend
    }

    /// Returns the exact FFmpeg codec name (e.g. `"hevc_vaapi"` or `"libx264"`).
    pub const fn ffmpeg_name(&self) -> &'static str {
        self.ffmpeg_name
    }

    /// Returns any FFmpeg option keys that were left unconsumed when opening this encoder.
    pub fn unrecognized_options(&self) -> &[String] {
        &self.unrecognized_options
    }

    fn try_open_candidate(
        cfg: VideoEncoderConfig,
        cand: &EncoderCandidate,
    ) -> Result<Self, VideoError> {
        if cand.ffmpeg_name == "libsvtav1" && !svt_av1_streams_in_real_time() {
            return Err(VideoError::NoEncoderAvailable(cfg.codec));
        }
        Self::open_candidate(cfg, cand)
    }

    fn open_candidate(
        cfg: VideoEncoderConfig,
        cand: &EncoderCandidate,
    ) -> Result<Self, VideoError> {
        let c_name =
            CString::new(cand.ffmpeg_name).map_err(|_| VideoError::InvalidConfig("codec name"))?;
        // SAFETY: `c_name` is a valid null-terminated string.
        let codec_ptr = unsafe { raw::avcodec_find_encoder_by_name(c_name.as_ptr()) };
        if codec_ptr.is_null() {
            return Err(VideoError::NoEncoderAvailable(cfg.codec));
        }

        let mut ctx = AvCodecContext::alloc(codec_ptr)?;
        let gop_frames = (cfg.fps_num * cfg.gop_secs.max(1)) as c_int;
        let bit_rate = i64::from(cfg.bitrate_kbps) * 1_000;

        {
            let raw_ctx = ctx.as_mut();
            raw_ctx.width = cfg.width as c_int;
            raw_ctx.height = cfg.height as c_int;
            raw_ctx.time_base = raw::AVRational {
                num: 1,
                den: cfg.fps_num as c_int,
            };
            raw_ctx.framerate = raw::AVRational {
                num: cfg.fps_num as c_int,
                den: 1,
            };
            raw_ctx.gop_size = gop_frames;
            raw_ctx.max_b_frames = 0;
            raw_ctx.bit_rate = bit_rate;
            raw_ctx.rc_max_rate = bit_rate;
            raw_ctx.rc_buffer_size = (bit_rate / 2).clamp(256_000, i64::from(c_int::MAX)) as c_int;
            raw_ctx.colorspace = raw::AVColorSpace_AVCOL_SPC_BT709;
            raw_ctx.color_range = raw::AVColorRange_AVCOL_RANGE_MPEG;
            raw_ctx.pix_fmt = if cand.uses_vaapi_frames {
                raw::AVPixelFormat_AV_PIX_FMT_VAAPI
            } else {
                cand.sw_pix_fmt
            };
        }

        let mut hw_device_ctx = None;
        let mut hw_frames_ctx = None;

        if cand.uses_vaapi_frames {
            let dev = AvBufferRef::create_hw_device(
                raw::AVHWDeviceType_AV_HWDEVICE_TYPE_VAAPI,
                Some("/dev/dri/renderD128"),
            )
            .or_else(|_| {
                AvBufferRef::create_hw_device(raw::AVHWDeviceType_AV_HWDEVICE_TYPE_VAAPI, None)
            })?;

            // SAFETY: Allocates an uninitialized `AVHWFramesContext` bound to `dev`.
            let frames_ref =
                AvBufferRef::from_raw(unsafe { raw::av_hwframe_ctx_alloc(dev.as_ptr()) })?;
            // SAFETY: `frames_ref.as_ptr().data` points to `AVHWFramesContext`.
            unsafe {
                let fctx = (*frames_ref.as_ptr()).data as *mut raw::AVHWFramesContext;
                (*fctx).format = raw::AVPixelFormat_AV_PIX_FMT_VAAPI;
                (*fctx).sw_format = cand.sw_pix_fmt;
                (*fctx).width = cfg.width as c_int;
                (*fctx).height = cfg.height as c_int;
                (*fctx).initial_pool_size = 8;
                let rc = raw::av_hwframe_ctx_init(frames_ref.as_ptr());
                check_av(rc, "av_hwframe_ctx_init")?;
            }
            ctx.as_mut().hw_frames_ctx = frames_ref.clone_raw_ref()?;
            hw_device_ctx = Some(dev);
            hw_frames_ctx = Some(frames_ref);
        }

        let mut opts = AvDictionary::new();
        configure_backend_options(
            &mut ctx,
            &mut opts,
            cand.backend,
            cand.ffmpeg_name,
            gop_frames,
        );

        // SAFETY: `ctx` and `codec_ptr` are valid; `opts` is a valid dictionary pointer.
        let rc = unsafe { raw::avcodec_open2(ctx.as_ptr(), codec_ptr, opts.as_mut_ptr()) };
        check_av(rc, "avcodec_open2")?;

        let unrecognized_options = opts.leftover_keys();
        if !unrecognized_options.is_empty() {
            warn!(
                ffmpeg_name = cand.ffmpeg_name,
                options = ?unrecognized_options,
                "FFmpeg encoder ignored unrecognized option(s)"
            );
        }

        let mut sw_frame = AvFrame::alloc()?;
        {
            let raw_f = sw_frame.as_mut();
            raw_f.width = cfg.width as c_int;
            raw_f.height = cfg.height as c_int;
            raw_f.format = cand.sw_pix_fmt;
        }
        sw_frame.alloc_buffer(32)?;

        let hw_frame = if cand.uses_vaapi_frames {
            Some(AvFrame::alloc()?)
        } else {
            None
        };
        let packet = AvPacket::alloc()?;

        Ok(Self {
            cfg,
            candidate: *cand,
            backend: cand.backend,
            ffmpeg_name: cand.ffmpeg_name,
            ctx,
            _hw_device_ctx: hw_device_ctx,
            hw_frames_ctx,
            sw_pix_fmt: cand.sw_pix_fmt,
            sw_frame,
            hw_frame,
            packet,
            sws: SwsConverter::new(),
            next_frame_idx: 0,
            pending_pts_us: VecDeque::with_capacity(8),
            force_keyframe: true,
            unrecognized_options,
            last_stage_times: EncodeStageTimes::default(),
        })
    }

    fn copy_or_convert_into_sw_frame(&mut self, frame: &VideoFrame) -> Result<(), VideoError> {
        self.sw_frame.make_writable()?;

        let src_fmt = pixel_format_to_av(frame.format);
        let needs_convert = src_fmt != self.sw_pix_fmt
            || frame.width != self.cfg.width
            || frame.height != self.cfg.height;

        if !needs_convert {
            copy_matching_planes(frame, self.sw_frame.as_mut());
            return Ok(());
        }

        let mut src_data = [ptr::null::<u8>(); 4];
        let mut src_strides = [0 as c_int; 4];
        for (idx, (plane, &stride)) in frame.planes.iter().zip(&frame.strides).enumerate().take(4) {
            src_data[idx] = plane.as_ptr();
            src_strides[idx] = stride as c_int;
        }

        let raw_dst = self.sw_frame.as_ref();
        let mut dst_data = [ptr::null_mut::<u8>(); 4];
        let mut dst_strides = [0 as c_int; 4];
        dst_data.copy_from_slice(&raw_dst.data[..4]);
        dst_strides.copy_from_slice(&raw_dst.linesize[..4]);

        self.sws.convert(
            &SwsPlanes {
                width: frame.width,
                height: frame.height,
                format: src_fmt,
                data: &src_data,
                strides: &src_strides,
            },
            &SwsPlanesMut {
                width: self.cfg.width,
                height: self.cfg.height,
                format: self.sw_pix_fmt,
                data: &dst_data,
                strides: &dst_strides,
            },
        )
    }

    fn drain_packets(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError> {
        loop {
            self.packet.unref();
            // SAFETY: Valid open encoder context and allocated packet.
            let rc =
                unsafe { raw::avcodec_receive_packet(self.ctx.as_ptr(), self.packet.as_ptr()) };
            if rc == AVERROR_EAGAIN || rc == AVERROR_EOF {
                return Ok(());
            }
            check_av(rc, "avcodec_receive_packet")?;

            let raw_pkt = self.packet.as_ref();
            if raw_pkt.data.is_null() || raw_pkt.size <= 0 {
                continue;
            }
            // SAFETY: `raw_pkt.data` is valid for `raw_pkt.size` bytes until `packet.unref()`.
            let bytes = unsafe {
                Bytes::copy_from_slice(std::slice::from_raw_parts(
                    raw_pkt.data,
                    raw_pkt.size as usize,
                ))
            };
            let is_keyframe = (raw_pkt.flags & raw::AV_PKT_FLAG_KEY as c_int) != 0;
            let pts_us =
                packet_capture_pts_us(&mut self.pending_pts_us, raw_pkt.pts, self.cfg.fps_num);

            out.push(EncodedVideoPacket {
                data: bytes,
                pts_us,
                is_keyframe,
            });
        }
    }
}

impl VideoEncoder for FfmpegVideoEncoder {
    fn codec(&self) -> VideoCodecId {
        self.cfg.codec
    }

    fn backend_label(&self) -> String {
        format!("{} ({})", self.ffmpeg_name, self.backend)
    }

    fn is_hardware(&self) -> bool {
        self.backend.is_hardware()
    }

    fn request_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError> {
        let clamped = bitrate_kbps.clamp(200, 150_000);
        if clamped == self.cfg.bitrate_kbps {
            return Ok(());
        }
        let mut new_cfg = self.cfg;
        new_cfg.bitrate_kbps = clamped;

        let supports_live_update =
            self.backend == EncoderBackendKind::Nvenc || self.ffmpeg_name == "libx264";
        if supports_live_update {
            self.cfg = new_cfg;
            let bit_rate = i64::from(clamped) * 1_000;
            let raw_ctx = self.ctx.as_mut();
            raw_ctx.bit_rate = bit_rate;
            raw_ctx.rc_max_rate = bit_rate;
            raw_ctx.rc_buffer_size = (bit_rate / 2).clamp(256_000, i64::from(c_int::MAX)) as c_int;
            return Ok(());
        }

        // Backends such as VA-API, libx265, libsvtav1, AMF, and QSV ignore post-open `bit_rate`
        // changes; reopen the active candidate at the new bitrate and start a fresh IDR GOP.
        let mut reopened = Self::try_open_candidate(new_cfg, &self.candidate)?;
        reopened.next_frame_idx = self.next_frame_idx;
        reopened.force_keyframe = true;
        *self = reopened;
        info!(
            codec = ?self.cfg.codec,
            ffmpeg_name = self.ffmpeg_name,
            bitrate_kbps = clamped,
            "reopened video encoder to apply updated bitrate"
        );
        Ok(())
    }

    fn set_dimensions(&mut self, width: u32, height: u32) -> Result<(), VideoError> {
        if (width, height) == (self.cfg.width, self.cfg.height) {
            return Ok(());
        }
        let new_cfg = VideoEncoderConfig {
            width,
            height,
            ..self.cfg
        };
        new_cfg.validate()?;

        // No backend changes frame size in place: start a fresh encoder and IDR GOP.
        let mut reopened = Self::try_open_candidate(new_cfg, &self.candidate)?;
        reopened.next_frame_idx = self.next_frame_idx;
        reopened.force_keyframe = true;
        *self = reopened;
        info!(
            codec = ?self.cfg.codec,
            ffmpeg_name = self.ffmpeg_name,
            width,
            height,
            "reopened video encoder at new frame size"
        );
        Ok(())
    }

    fn encode(
        &mut self,
        frame: &VideoFrame,
        out: &mut Vec<EncodedVideoPacket>,
    ) -> Result<(), VideoError> {
        frame.validate()?;
        let started = Instant::now();
        self.copy_or_convert_into_sw_frame(frame)?;
        let converted = Instant::now();
        let mut uploaded = converted;

        // Nothing is committed until the encoder takes the frame, so a failed upload or send
        // keeps a pending keyframe request for the next frame.
        let frame_pts = self.next_frame_idx;
        let force_idr = self.force_keyframe;
        set_frame_type(self.sw_frame.as_mut(), frame_pts, force_idr);

        let input = if let (Some(hw_frames), Some(hw_frame)) =
            (self.hw_frames_ctx.as_ref(), self.hw_frame.as_mut())
        {
            hw_frame.unref();
            // SAFETY: Allocates a GPU surface from `hw_frames` and uploads `sw_frame` into VRAM.
            let get_rc =
                unsafe { raw::av_hwframe_get_buffer(hw_frames.as_ptr(), hw_frame.as_ptr(), 0) };
            check_av(get_rc, "av_hwframe_get_buffer")?;
            let xfer_rc = unsafe {
                raw::av_hwframe_transfer_data(hw_frame.as_ptr(), self.sw_frame.as_ptr(), 0)
            };
            check_av(xfer_rc, "av_hwframe_transfer_data")?;
            uploaded = Instant::now();
            set_frame_type(hw_frame.as_mut(), frame_pts, force_idr);
            hw_frame.as_ptr()
        } else {
            self.sw_frame.as_ptr()
        };

        // SAFETY: `input` is the VA-API surface uploaded above or the software frame, matching
        // `self.ctx.pix_fmt`; FFmpeg takes its own reference to it.
        let mut send_rc = unsafe { raw::avcodec_send_frame(self.ctx.as_ptr(), input) };
        if send_rc == AVERROR_EAGAIN {
            // The encoder wants its finished packets read before it takes another frame.
            self.drain_packets(out)?;
            // SAFETY: As above; the rejected send took no reference.
            send_rc = unsafe { raw::avcodec_send_frame(self.ctx.as_ptr(), input) };
        }
        if let Err(e) = check_av(send_rc, "avcodec_send_frame") {
            warn!(error = %e, backend = %self.backend, "video encoder rejected frame");
            return Err(e);
        }
        self.next_frame_idx += 1;
        self.force_keyframe = false;
        self.pending_pts_us.push_back((frame_pts, frame.pts_us));

        self.drain_packets(out)?;
        self.last_stage_times = EncodeStageTimes {
            convert: converted - started,
            upload: uploaded - converted,
            encode: uploaded.elapsed(),
        };
        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError> {
        // SAFETY: Passing NULL triggers FFmpeg encoder flush.
        let rc = unsafe { raw::avcodec_send_frame(self.ctx.as_ptr(), ptr::null()) };
        if rc != AVERROR_EOF {
            check_av(rc, "avcodec_send_frame(flush)")?;
        }
        self.drain_packets(out)
    }

    fn poll(&mut self, out: &mut Vec<EncodedVideoPacket>) -> Result<(), VideoError> {
        self.drain_packets(out)
    }

    fn last_stage_times(&self) -> EncodeStageTimes {
        self.last_stage_times
    }
}

/// Sets `frame`'s codec pts and whether it must be encoded as a keyframe.
fn set_frame_type(frame: &mut raw::AVFrame, pts: i64, keyframe: bool) {
    frame.pts = pts;
    if keyframe {
        frame.pict_type = raw::AVPictureType_AV_PICTURE_TYPE_I;
        frame.flags |= raw::AV_FRAME_FLAG_KEY as c_int;
    } else {
        frame.pict_type = raw::AVPictureType_AV_PICTURE_TYPE_NONE;
        frame.flags &= !(raw::AV_FRAME_FLAG_KEY as c_int);
    }
}

/// FFmpeg's `AV_NOPTS_VALUE`: the packet carries no pts.
const NO_PTS: i64 = i64::MIN;

/// Capture timestamp of the frame that a packet with codec pts `pkt_pts` was encoded from,
/// taken from `pending` (codec pts, capture µs of each frame sent, in order).
///
/// A frame older than the packet was dropped by the encoder (rate control may skip one) and will
/// never get a packet, so its entry is discarded instead of shifting every later timestamp.
fn packet_capture_pts_us(pending: &mut VecDeque<(i64, u64)>, pkt_pts: i64, fps: u32) -> u64 {
    if pkt_pts == NO_PTS {
        // Nothing to match on: assume one packet per frame, in order.
        return pending.pop_front().map_or(0, |(_, us)| us);
    }
    while pending.front().is_some_and(|&(pts, _)| pts < pkt_pts) {
        pending.pop_front();
    }
    match pending.front() {
        Some(&(pts, us)) if pts == pkt_pts => {
            pending.pop_front();
            us
        }
        _ => {
            u64::try_from(pkt_pts)
                .unwrap_or(0)
                .saturating_mul(1_000_000)
                / u64::from(fps.max(1))
        }
    }
}

/// Whether this FFmpeg's `libsvtav1` returns each frame's packet from its `encode` call and
/// honours keyframe requests. Checked once per process, on a tiny stream.
///
/// Older builds (FFmpeg 6.1 with SVT-AV1 1.7, as on Ubuntu 24.04) hold two frames back and
/// ignore forced keyframes, so a new viewer of a static screen never gets a picture. Software
/// HEVC or H.264 is used instead there.
fn svt_av1_streams_in_real_time() -> bool {
    static CHECKED: OnceLock<bool> = OnceLock::new();
    *CHECKED.get_or_init(|| {
        let ok = check_svt_av1_real_time().unwrap_or_else(|e| {
            debug!(error = %e, "libsvtav1 real-time check failed to run");
            false
        });
        if !ok {
            warn!(
                "software AV1 encoder (libsvtav1) holds frames back or ignores keyframe \
                 requests; software HEVC or H.264 is used instead"
            );
        }
        ok
    })
}

fn check_svt_av1_real_time() -> Result<bool, VideoError> {
    let cfg = VideoEncoderConfig {
        codec: VideoCodecId::Av1,
        width: 320,
        height: 180,
        fps_num: 30,
        bitrate_kbps: 1_000,
        gop_secs: 2,
        chroma_444: false,
        prefer_hardware: false,
    };
    let cand = EncoderCandidate {
        ffmpeg_name: "libsvtav1",
        backend: EncoderBackendKind::Software,
        sw_pix_fmt: raw::AVPixelFormat_AV_PIX_FMT_YUV420P,
        uses_vaapi_frames: false,
    };
    let mut enc = FfmpegVideoEncoder::open_candidate(cfg, &cand)?;
    let mut out = Vec::new();
    for idx in 0..2 {
        if idx == 1 {
            enc.request_keyframe();
        }
        enc.encode(
            &VideoFrame::new_bgra(cfg.width, cfg.height, idx as u64 * 33_333),
            &mut out,
        )?;
        // A packet that takes a moment longer is fine; one that waits for later frames isn't.
        let deadline = Instant::now() + Duration::from_millis(100);
        while out.len() <= idx && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
            enc.poll(&mut out)?;
        }
        if out.len() != idx + 1 {
            return Ok(false);
        }
    }
    Ok(out[1].is_keyframe)
}

fn configure_backend_options(
    ctx: &mut AvCodecContext,
    opts: &mut AvDictionary,
    backend: EncoderBackendKind,
    ffmpeg_name: &str,
    gop_frames: c_int,
) {
    match backend {
        EncoderBackendKind::Nvenc => {
            opts.set("preset", "p4");
            opts.set("tune", "ull");
            opts.set("rc", "cbr");
            opts.set("zerolatency", "1");
            // FFmpeg's NVENC wrapper defaults `output_delay` to >0 frames even with
            // `zerolatency=1`, holding packets until later frames arrive (breaking static-screen
            // PLI re-encodes and adding latency). `delay=0` flushes each encoded frame at once.
            opts.set("delay", "0");
            opts.set("forced-idr", "1");
            if ffmpeg_name != "av1_nvenc" {
                opts.set("aud", "1");
            }
        }
        EncoderBackendKind::Vaapi => {
            opts.set("rc_mode", "CBR");
            opts.set("async_depth", "1");
        }
        EncoderBackendKind::Amf => {
            // Makes FFmpeg's AMF wrapper wait for the GPU to finish each frame. Without it, every
            // packet surfaces one `encode` call late, so a PLI re-encode of a static screen is
            // never emitted.
            ctx.as_mut().flags |= raw::AV_CODEC_FLAG_LOW_DELAY as c_int;
            if ffmpeg_name == "av1_amf" {
                opts.set("usage", "lowlatency_high_quality");
            } else {
                opts.set("usage", "ultralowlatency");
            }
            // Without this, AMF turns a forced I-frame into a non-IDR frame that is not flagged
            // as a keyframe, so PLI requests never yield a decodable entry point.
            opts.set("forced_idr", "1");
            opts.set("quality", "speed");
            opts.set("rc", "cbr");
            if ffmpeg_name == "hevc_amf" {
                opts.set("header_insertion_mode", "idr");
            }
        }
        EncoderBackendKind::Qsv => {
            opts.set("preset", "veryfast");
            opts.set("async_depth", "1");
            opts.set("forced_idr", "1");
            if ffmpeg_name == "h264_qsv" {
                opts.set("look_ahead", "0");
            } else {
                opts.set("look_ahead_depth", "0");
            }
        }
        EncoderBackendKind::Software => match ffmpeg_name {
            "libx264" => {
                opts.set("preset", "ultrafast");
                opts.set("tune", "zerolatency");
                opts.set("forced-idr", "1");
                opts.set(
                    "x264-params",
                    &format!("repeat-headers=1:annexb=1:bframes=0:keyint={gop_frames}"),
                );
            }
            "libx265" => {
                opts.set("preset", "ultrafast");
                opts.set("tune", "zerolatency");
                opts.set("forced-idr", "1");
                opts.set(
                    "x265-params",
                    &format!("repeat-headers=1:bframes=0:keyint={gop_frames}:log-level=error"),
                );
            }
            "libsvtav1" => {
                ctx.as_mut().thread_count = 4;
                opts.set("preset", "10");
                // `rc_max_rate == bit_rate` makes FFmpeg pick CBR, but it also passes the max on
                // to SVT, which only uses it for capped CRF. SVT-AV1 1.x refuses a max equal to
                // the target, and FFmpeg 6.1 then crashes freeing the half-open encoder (Ubuntu
                // 24.04); `mbr=0` clears it. Newer SVT ignores it with a warning.
                opts.set(
                    "svtav1-params",
                    &format!(
                        "pred-struct=1:lookahead=0:enable-overlays=0:force-key-frames=1:mbr=0:keyint={gop_frames}"
                    ),
                );
            }
            _ => {
                ctx.set_priv_opt("preset", "ultrafast");
            }
        },
    }
}

fn copy_matching_planes(src: &VideoFrame, dst: &mut raw::AVFrame) {
    let h = src.height as usize;
    let w = src.width as usize;
    match src.format {
        PixelFormat::Nv12 => {
            copy_plane(
                &src.planes[0],
                src.strides[0],
                dst.data[0],
                dst.linesize[0] as usize,
                w,
                h,
            );
            copy_plane(
                &src.planes[1],
                src.strides[1],
                dst.data[1],
                dst.linesize[1] as usize,
                w,
                h / 2,
            );
        }
        PixelFormat::Yuv420p => {
            copy_plane(
                &src.planes[0],
                src.strides[0],
                dst.data[0],
                dst.linesize[0] as usize,
                w,
                h,
            );
            copy_plane(
                &src.planes[1],
                src.strides[1],
                dst.data[1],
                dst.linesize[1] as usize,
                w / 2,
                h / 2,
            );
            copy_plane(
                &src.planes[2],
                src.strides[2],
                dst.data[2],
                dst.linesize[2] as usize,
                w / 2,
                h / 2,
            );
        }
        PixelFormat::Yuv444p => {
            for idx in 0..3 {
                copy_plane(
                    &src.planes[idx],
                    src.strides[idx],
                    dst.data[idx],
                    dst.linesize[idx] as usize,
                    w,
                    h,
                );
            }
        }
        PixelFormat::Yuyv => {
            copy_plane(
                &src.planes[0],
                src.strides[0],
                dst.data[0],
                dst.linesize[0] as usize,
                w * 2,
                h,
            );
        }
        PixelFormat::Bgra | PixelFormat::Rgba => {
            copy_plane(
                &src.planes[0],
                src.strides[0],
                dst.data[0],
                dst.linesize[0] as usize,
                w * 4,
                h,
            );
        }
    }
}

fn copy_plane(
    src: &[u8],
    src_stride: usize,
    dst_ptr: *mut u8,
    dst_stride: usize,
    row_bytes: usize,
    rows: usize,
) {
    for y in 0..rows {
        let src_row = &src[y * src_stride..y * src_stride + row_bytes];
        // SAFETY: `dst_ptr` points to a valid `AVFrame` plane with `dst_stride >= row_bytes` for
        // `rows` rows.
        unsafe {
            ptr::copy_nonoverlapping(src_row.as_ptr(), dst_ptr.add(y * dst_stride), row_bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_timestamps_survive_a_dropped_frame() {
        let mut pending: VecDeque<(i64, u64)> = (0..4).map(|i| (i, 1_000 + i as u64)).collect();
        assert_eq!(packet_capture_pts_us(&mut pending, 0, 60), 1_000);
        // The encoder skipped frame 1: frame 2's packet still gets frame 2's timestamp.
        assert_eq!(packet_capture_pts_us(&mut pending, 2, 60), 1_002);
        assert_eq!(packet_capture_pts_us(&mut pending, NO_PTS, 60), 1_003);
        assert!(pending.is_empty());
        // Unknown frame: derived from the codec pts (frame 60 at 60 fps is 1 s).
        assert_eq!(packet_capture_pts_us(&mut pending, 60, 60), 1_000_000);
    }
}
