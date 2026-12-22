//! Low-latency hardware & software video decoding via `libavcodec` behind the [`VideoDecoder`]
//! trait boundary, normalizing all decoded frames to tightly packed [`PixelFormat::Nv12`].

use std::ffi::{CString, c_int};
use std::ptr;
use std::sync::OnceLock;

use entmoot_proto::media::VideoCodecId;
use tracing::{debug, info, warn};

use crate::ffi::{
    AVERROR_EAGAIN, AVERROR_EOF, AvBufferRef, AvCodecContext, AvDictionary, AvFrame, AvPacket,
    check_av, codec_id_to_av, init_ffmpeg_logging, is_hw_pix_fmt, raw,
};
use crate::probe::DecoderBackendKind;
use crate::swscale::{SwsConverter, SwsPlanes, SwsPlanesMut};
use crate::{PixelFormat, VideoError, VideoFrame};

/// Largest picture, in pixels, that a decoder accepts: the encoder's 7680×4320 limit, with room
/// for the rows and columns hardware encoders pad it with (AV1 on AMD rounds heights up to a
/// multiple of 64).
///
/// The SFU forwards streams without looking inside them, so without a limit a publisher could
/// make every viewer allocate frames of any size the codec allows, up to about 16k × 16k.
const MAX_DECODED_PIXELS: i64 = 8192 * 4352;

/// Abstract low-latency video decoder seam, implemented with FFmpeg `libavcodec` and optionally with
/// `ffmpeg_rs`. [`open_decoder`](crate::open_decoder) picks one.
///
/// Implementations always emit tightly packed [`PixelFormat::Nv12`] frames so the UI's `wgpu`
/// NV12→sRGB fragment shader handles hardware and software decodes uniformly.
pub trait VideoDecoder: Send {
    /// Bitstream codec consumed by this decoder.
    fn codec(&self) -> VideoCodecId;

    /// Exact FFmpeg decoder name (e.g. `"libdav1d"`, `"hevc"`, `"h264"`), or `"ffmpeg_rs"`.
    fn name(&self) -> &str;

    /// Acceleration backend.
    fn backend_kind(&self) -> DecoderBackendKind;

    /// Human-readable backend identifier (e.g. `"hevc (VA-API)"` or `"libdav1d (Software)"`).
    fn backend_label(&self) -> String;

    /// True if configured with a GPU hardware decoding device context.
    fn is_hardware(&self) -> bool {
        self.backend_kind().is_hardware()
    }

    /// Submits one encoded access unit (`packet`) and appends any decoded NV12 [`VideoFrame`]s to
    /// `out`.
    fn decode(
        &mut self,
        packet: &[u8],
        pts_us: u64,
        out: &mut Vec<VideoFrame>,
    ) -> Result<(), VideoError>;

    /// Flushes any buffered decoded frames at stream shutdown.
    fn flush(&mut self, out: &mut Vec<VideoFrame>) -> Result<(), VideoError>;

    /// Clears internal DPB/reorder buffers when jumping cleanly to a new IDR GOP after a reset.
    fn reset(&mut self);

    /// Hints the authoritative display dimensions from [`entmoot_proto::media::VideoGopHeader`]
    /// so hardware encoders that pad non-16-aligned heights in the bitstream (e.g. AMD VCN
    /// `av1_vaapi` padding `1080 -> 1088` or `180 -> 192`) are cropped cleanly back to exact
    /// display size before GPU upload.
    fn set_display_dimensions(&mut self, width: u32, height: u32);
}

/// FFmpeg `libavcodec` video decoder supporting VA-API, CUDA/NVDEC, D3D11VA, and fast CPU
/// fallbacks (`libdav1d` for AV1, native multi-threaded HEVC/H.264).
pub struct FfmpegVideoDecoder {
    codec: VideoCodecId,
    backend: DecoderBackendKind,
    ffmpeg_name: String,
    ctx: AvCodecContext,
    _hw_device_ctx: Option<AvBufferRef>,
    packet: AvPacket,
    raw_frame: AvFrame,
    sw_frame: AvFrame,
    sws: SwsConverter,
    display_override: Option<(u32, u32)>,
    last_decoded_size: Option<(u32, u32)>,
    pending_reopen: bool,
    unrecognized_options: Vec<String>,
}

impl FfmpegVideoDecoder {
    /// Opens a decoder for `codec`, probing hardware acceleration first when `prefer_hardware` is
    /// true and falling back cleanly to software decoding.
    pub fn open(codec: VideoCodecId, prefer_hardware: bool) -> Result<Self, VideoError> {
        init_ffmpeg_logging();

        if prefer_hardware
            && crate::hardware_enabled()
            && let Ok(dec) = Self::try_open_hw(codec)
        {
            info!(
                ?codec,
                backend = %dec.backend,
                ffmpeg_name = %dec.ffmpeg_name,
                "opened hardware-accelerated video decoder"
            );
            return Ok(dec);
        }

        let dec = Self::open_software(codec)?;
        info!(
            ?codec,
            backend = %dec.backend,
            ffmpeg_name = %dec.ffmpeg_name,
            "opened software video decoder"
        );
        Ok(dec)
    }

    /// Like [`Self::open`], but only tries hardware decoders or only software ones.
    #[cfg(feature = "ffmpeg-rs")]
    pub(crate) fn open_kind(codec: VideoCodecId, hardware: bool) -> Result<Self, VideoError> {
        init_ffmpeg_logging();
        if hardware {
            Self::try_open_hw(codec)
        } else {
            Self::open_software(codec)
        }
    }

    /// Returns the selected decoder acceleration backend.
    pub const fn backend_kind(&self) -> DecoderBackendKind {
        self.backend
    }

    /// Returns the exact FFmpeg decoder name (e.g. `"libdav1d"`, `"hevc"`, `"h264"`).
    pub fn ffmpeg_name(&self) -> &str {
        &self.ffmpeg_name
    }

    /// Returns any FFmpeg option keys that were left unconsumed when opening this decoder.
    pub fn unrecognized_options(&self) -> &[String] {
        &self.unrecognized_options
    }

    fn try_open_hw(codec: VideoCodecId) -> Result<Self, VideoError> {
        let hw_candidates: &[(DecoderBackendKind, raw::AVHWDeviceType, Option<&str>)] = {
            #[cfg(target_os = "linux")]
            {
                &[
                    (
                        DecoderBackendKind::Vaapi,
                        raw::AVHWDeviceType_AV_HWDEVICE_TYPE_VAAPI,
                        Some("/dev/dri/renderD128"),
                    ),
                    (
                        DecoderBackendKind::Cuda,
                        raw::AVHWDeviceType_AV_HWDEVICE_TYPE_CUDA,
                        None,
                    ),
                ]
            }
            #[cfg(target_os = "windows")]
            {
                &[
                    (
                        DecoderBackendKind::D3d11va,
                        raw::AVHWDeviceType_AV_HWDEVICE_TYPE_D3D11VA,
                        None,
                    ),
                    (
                        DecoderBackendKind::Cuda,
                        raw::AVHWDeviceType_AV_HWDEVICE_TYPE_CUDA,
                        None,
                    ),
                ]
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows")))]
            {
                &[]
            }
        };

        // Native decoders support FFmpeg's hwaccel framework (`av1`, `hevc`, `h264`).
        let native_name = match codec {
            VideoCodecId::Av1 => "av1",
            VideoCodecId::Hevc => "hevc",
            VideoCodecId::H264 => "h264",
        };
        let c_name = CString::new(native_name).expect("static ASCII name");
        // SAFETY: Valid null-terminated static name.
        let mut codec_ptr = unsafe { raw::avcodec_find_decoder_by_name(c_name.as_ptr()) };
        if codec_ptr.is_null() {
            // SAFETY: Valid `AVCodecID` enum value.
            codec_ptr = unsafe { raw::avcodec_find_decoder(codec_id_to_av(codec)) };
        }
        if codec_ptr.is_null() {
            return Err(VideoError::NoDecoderAvailable(codec));
        }

        for &(backend, dev_type, dev_path) in hw_candidates {
            if codec == VideoCodecId::Av1
                && hw_av1_cache(backend).and_then(|c| c.get().copied()) == Some(false)
            {
                continue;
            }

            let Ok(dev) = AvBufferRef::create_hw_device(dev_type, dev_path)
                .or_else(|_| AvBufferRef::create_hw_device(dev_type, None))
            else {
                debug!(?codec, %backend, "HW decode device unavailable");
                continue;
            };

            if codec == VideoCodecId::Av1
                && let Some(cache) = hw_av1_cache(backend)
            {
                let supported = *cache.get_or_init(|| {
                    let ok = Self::probe_hw_av1_decode(codec_ptr, backend, &dev);
                    if !ok {
                        debug!(
                            %backend,
                            "hardware AV1 decode unsupported on this GPU; falling back"
                        );
                    }
                    ok
                });
                if !supported {
                    continue;
                }
            }

            match Self::open_with_hw_device(codec, native_name, codec_ptr, backend, dev) {
                Ok(dec) => return Ok(dec),
                Err(e) => {
                    debug!(?codec, %backend, error = %e, "avcodec_open2 failed for HW decoder");
                }
            }
        }

        Err(VideoError::NoDecoderAvailable(codec))
    }

    fn open_with_hw_device(
        codec: VideoCodecId,
        native_name: &str,
        codec_ptr: *const raw::AVCodec,
        backend: DecoderBackendKind,
        dev: AvBufferRef,
    ) -> Result<Self, VideoError> {
        let mut ctx = AvCodecContext::alloc(codec_ptr)?;
        ctx.as_mut().hw_device_ctx = dev.clone_raw_ref()?;
        ctx.as_mut().max_pixels = MAX_DECODED_PIXELS;
        // Use single-threaded low-delay mode for hardware decode to keep frame latency at 0.
        ctx.as_mut().thread_count = 1;
        ctx.as_mut().flags |= raw::AV_CODEC_FLAG_LOW_DELAY as c_int;

        // SAFETY: `ctx` and `codec_ptr` are valid.
        let rc = unsafe { raw::avcodec_open2(ctx.as_ptr(), codec_ptr, ptr::null_mut()) };
        check_av(rc, "avcodec_open2(hw decoder)")?;

        Ok(Self {
            codec,
            backend,
            ffmpeg_name: native_name.to_string(),
            ctx,
            _hw_device_ctx: Some(dev),
            packet: AvPacket::alloc()?,
            raw_frame: AvFrame::alloc()?,
            sw_frame: AvFrame::alloc()?,
            sws: SwsConverter::new(),
            display_override: None,
            last_decoded_size: None,
            pending_reopen: false,
            unrecognized_options: Vec::new(),
        })
    }

    /// Verifies that `backend` can actually decode an AV1 bitstream on this GPU.
    ///
    /// Uses a disposable decoder so the real decoder starts with an uninitialized frame pool.
    fn probe_hw_av1_decode(
        codec_ptr: *const raw::AVCodec,
        backend: DecoderBackendKind,
        dev: &AvBufferRef,
    ) -> bool {
        let Ok(dev_ref) = dev.clone_raw_ref().and_then(AvBufferRef::from_raw) else {
            return false;
        };
        let Ok(mut dec) =
            Self::open_with_hw_device(VideoCodecId::Av1, "av1", codec_ptr, backend, dev_ref)
        else {
            return false;
        };
        let mut out = Vec::new();
        dec.decode(AV1_PROBE_KEYFRAME, 0, &mut out).is_ok() && !out.is_empty()
    }

    fn open_software(codec: VideoCodecId) -> Result<Self, VideoError> {
        let (codec_ptr, ffmpeg_name) = match codec {
            VideoCodecId::Av1 => {
                let dav1d = CString::new("libdav1d").expect("static ASCII");
                // SAFETY: Valid null-terminated string.
                let ptr = unsafe { raw::avcodec_find_decoder_by_name(dav1d.as_ptr()) };
                if !ptr.is_null() {
                    (ptr, "libdav1d".to_string())
                } else {
                    // SAFETY: Valid `AVCodecID`.
                    (
                        unsafe { raw::avcodec_find_decoder(codec_id_to_av(codec)) },
                        "av1".to_string(),
                    )
                }
            }
            VideoCodecId::Hevc => (
                // SAFETY: Valid `AVCodecID`.
                unsafe { raw::avcodec_find_decoder(codec_id_to_av(codec)) },
                "hevc".to_string(),
            ),
            VideoCodecId::H264 => (
                // SAFETY: Valid `AVCodecID`.
                unsafe { raw::avcodec_find_decoder(codec_id_to_av(codec)) },
                "h264".to_string(),
            ),
        };

        if codec_ptr.is_null() {
            return Err(VideoError::NoDecoderAvailable(codec));
        }

        let mut ctx = AvCodecContext::alloc(codec_ptr)?;
        // `libdav1d` takes this as its frame size limit too.
        ctx.as_mut().max_pixels = MAX_DECODED_PIXELS;
        // Slice-only threading + low-delay flag avoids the 2-3 frame buffering lag introduced
        // by FFmpeg's default frame-level threading on live zero-B-frame streams.
        ctx.as_mut().thread_count = 4;
        ctx.as_mut().thread_type = raw::FF_THREAD_SLICE as c_int;
        ctx.as_mut().flags |= raw::AV_CODEC_FLAG_LOW_DELAY as c_int;

        let mut opts = AvDictionary::new();
        if ffmpeg_name == "libdav1d" {
            opts.set("max_frame_delay", "1");
        }

        // SAFETY: Valid allocated context, codec, and options dictionary.
        let rc = unsafe { raw::avcodec_open2(ctx.as_ptr(), codec_ptr, opts.as_mut_ptr()) };
        check_av(rc, "avcodec_open2(decoder)")?;

        let unrecognized_options = opts.leftover_keys();
        if !unrecognized_options.is_empty() {
            warn!(
                ffmpeg_name = %ffmpeg_name,
                options = ?unrecognized_options,
                "FFmpeg decoder ignored unrecognized option(s)"
            );
        }

        Ok(Self {
            codec,
            backend: DecoderBackendKind::Software,
            ffmpeg_name,
            ctx,
            _hw_device_ctx: None,
            packet: AvPacket::alloc()?,
            raw_frame: AvFrame::alloc()?,
            sw_frame: AvFrame::alloc()?,
            sws: SwsConverter::new(),
            display_override: None,
            last_decoded_size: None,
            pending_reopen: false,
            unrecognized_options,
        })
    }

    /// Opens a fresh decoder to continue `self`'s stream at a new resolution: in hardware again
    /// if possible, else in software.
    ///
    /// Falling back matters: the viewer keeps its decoder for as long as the codec stays the
    /// same, so a hardware decoder that can't be reopened would fail every later keyframe, and
    /// each failure asks the publisher for yet another one.
    fn reopen(&self) -> Result<Self, VideoError> {
        let mut fresh = Self::try_open_hw(self.codec).or_else(|e| {
            warn!(
                codec = ?self.codec,
                error = %e,
                "failed to reopen hardware video decoder; decoding in software"
            );
            Self::open_software(self.codec)
        })?;
        fresh.display_override = self.display_override;
        Ok(fresh)
    }

    /// Appends every frame the decoder has ready to `out`.
    ///
    /// Returns `true` if a hardware frame was larger than the GPU frame pool it was decoded into
    /// (FFmpeg's AV1 decoder keeps its first pool across a resolution change). Such frames hold
    /// garbage and copying them would read past their buffers, so they are dropped, and the
    /// caller should reopen the decoder.
    fn drain_frames(&mut self, out: &mut Vec<VideoFrame>) -> Result<bool, VideoError> {
        let mut stale_pool = false;
        loop {
            self.raw_frame.unref();
            // SAFETY: Valid open decoder context and allocated `AVFrame`.
            let rc =
                unsafe { raw::avcodec_receive_frame(self.ctx.as_ptr(), self.raw_frame.as_ptr()) };
            if rc == AVERROR_EAGAIN || rc == AVERROR_EOF {
                return Ok(stale_pool);
            }
            check_av(rc, "avcodec_receive_frame")?;

            let raw_ref = self.raw_frame.as_ref();
            let raw_fmt = raw_ref.format;
            if !raw_ref.hw_frames_ctx.is_null() {
                // SAFETY: A hardware frame's `hw_frames_ctx` buffer holds its `AVHWFramesContext`.
                let pool =
                    unsafe { &*((*raw_ref.hw_frames_ctx).data as *const raw::AVHWFramesContext) };
                if raw_ref.width > pool.width || raw_ref.height > pool.height {
                    stale_pool = true;
                    continue;
                }
            }
            let pts_us = raw_ref.pts.max(0) as u64;
            // Preserve the true cropped display dimensions from `raw_frame` (e.g. 1920x1080)
            // rather than the 16px-aligned GPU surface height (e.g. 1920x1088) returned on
            // `sw_frame` after `av_hwframe_transfer_data`.
            let display_w = (raw_ref.width as usize)
                .saturating_sub(raw_ref.crop_left + raw_ref.crop_right)
                as u32;
            let display_h = (raw_ref.height as usize)
                .saturating_sub(raw_ref.crop_top + raw_ref.crop_bottom)
                as u32;

            let cpu_frame_ptr = if is_hw_pix_fmt(raw_fmt) {
                self.sw_frame.unref();
                // SAFETY: Transfers GPU decoded surface into CPU memory (`sw_frame`).
                let xfer = unsafe {
                    raw::av_hwframe_transfer_data(
                        self.sw_frame.as_ptr(),
                        self.raw_frame.as_ptr(),
                        0,
                    )
                };
                check_av(xfer, "av_hwframe_transfer_data(decode)")?;
                self.sw_frame.as_ptr()
            } else {
                self.raw_frame.as_ptr()
            };

            // SAFETY: `cpu_frame_ptr` points to either `self.sw_frame` or `self.raw_frame`, valid
            // until the next `unref()`.
            let cpu_ref = unsafe { &*cpu_frame_ptr };
            let mut width = display_w.min(cpu_ref.width as u32);
            let mut height = display_h.min(cpu_ref.height as u32);
            if let Some((ov_w, ov_h)) = self.display_override {
                if ov_w >= 2 && ov_w.is_multiple_of(2) && ov_w <= width {
                    width = ov_w;
                }
                if ov_h >= 2 && ov_h.is_multiple_of(2) && ov_h <= height {
                    height = ov_h;
                }
            }
            if width < 2 || height < 2 {
                continue;
            }

            let nv12 = extract_as_nv12(&mut self.sws, cpu_ref, width, height, pts_us)?;
            self.last_decoded_size = Some((width, height));
            out.push(nv12);
        }
    }
}

impl VideoDecoder for FfmpegVideoDecoder {
    fn codec(&self) -> VideoCodecId {
        self.codec
    }

    fn backend_label(&self) -> String {
        format!("{} ({})", self.ffmpeg_name, self.backend)
    }

    fn name(&self) -> &str {
        &self.ffmpeg_name
    }

    fn backend_kind(&self) -> DecoderBackendKind {
        self.backend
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
        let len = c_int::try_from(packet.len())
            .map_err(|_| VideoError::InvalidConfig("packet exceeds c_int::MAX"))?;

        if self.pending_reopen && self.is_hardware() {
            // Reopen the hardware decoder BEFORE feeding a keyframe at a new resolution.
            // Reusing an open VA-API / D3D11VA context across a resolution change can decode into
            // a stale smaller surface pool or corrupt reference surfaces / GPU VCN state.
            self.raw_frame.unref();
            self.sw_frame.unref();
            *self = self.reopen()?;
            info!(
                codec = ?self.codec,
                backend = %self.backend,
                size = ?self.display_override,
                "reopened video decoder for resolution change"
            );
        }

        self.packet.unref();
        // SAFETY: Allocates an FFmpeg-owned padded packet buffer (`AV_INPUT_BUFFER_PADDING_SIZE`).
        let rc = unsafe { raw::av_new_packet(self.packet.as_ptr(), len) };
        check_av(rc, "av_new_packet")?;

        // SAFETY: `av_new_packet` allocated at least `packet.len()` writable bytes at `data`.
        unsafe {
            let raw_pkt = &mut *self.packet.as_ptr();
            ptr::copy_nonoverlapping(packet.as_ptr(), raw_pkt.data, packet.len());
            raw_pkt.pts = pts_us as i64;
            raw_pkt.dts = pts_us as i64;
        }

        // SAFETY: Valid open decoder context and populated packet.
        let send_rc = unsafe { raw::avcodec_send_packet(self.ctx.as_ptr(), self.packet.as_ptr()) };
        check_av(send_rc, "avcodec_send_packet")?;

        if self.drain_frames(out)? {
            // A resolution change only starts at a keyframe, so a fresh decoder can take this
            // same packet.
            info!(
                codec = ?self.codec,
                backend = %self.backend,
                "hardware decoder kept its frame pool across a resolution change; reopening"
            );
            let fresh = self.reopen()?;
            // SAFETY: Valid open decoder context; `self.packet` still holds this packet.
            let rc = unsafe { raw::avcodec_send_packet(fresh.ctx.as_ptr(), self.packet.as_ptr()) };
            self.packet.unref();
            *self = fresh;
            check_av(rc, "avcodec_send_packet(reopened)")?;
            if self.drain_frames(out)? {
                warn!(
                    codec = ?self.codec,
                    "reopened hardware decoder still produced frames larger than its frame pool"
                );
            }
        }
        self.packet.unref();
        Ok(())
    }

    fn flush(&mut self, out: &mut Vec<VideoFrame>) -> Result<(), VideoError> {
        // SAFETY: Passing NULL triggers FFmpeg decoder flush.
        let rc = unsafe { raw::avcodec_send_packet(self.ctx.as_ptr(), ptr::null()) };
        if rc != AVERROR_EOF {
            check_av(rc, "avcodec_send_packet(flush)")?;
        }
        self.drain_frames(out).map(|_| ())
    }

    fn reset(&mut self) {
        // SAFETY: Clears internal decoder DPB cleanly on GOP discontinuity.
        unsafe { raw::avcodec_flush_buffers(self.ctx.as_ptr()) };
    }

    fn set_display_dimensions(&mut self, width: u32, height: u32) {
        if width >= 2 && height >= 2 && width.is_multiple_of(2) && height.is_multiple_of(2) {
            self.pending_reopen = self.is_hardware()
                && self
                    .last_decoded_size
                    .is_some_and(|prev| prev != (width, height));
            self.display_override = Some((width, height));
        } else {
            self.display_override = None;
        }
    }
}

fn extract_as_nv12(
    sws: &mut SwsConverter,
    frame: &raw::AVFrame,
    width: u32,
    height: u32,
    pts_us: u64,
) -> Result<VideoFrame, VideoError> {
    let mut out = VideoFrame::new_nv12(width, height, pts_us);
    let w = width as usize;
    let h = height as usize;

    if frame.format == raw::AVPixelFormat_AV_PIX_FMT_NV12 {
        let y_stride = frame.linesize[0] as usize;
        let uv_stride = frame.linesize[1] as usize;
        // SAFETY: FFmpeg guarantees valid NV12 plane pointers for `h` and `h / 2` rows.
        unsafe {
            for row in 0..h {
                ptr::copy_nonoverlapping(
                    frame.data[0].add(row * y_stride),
                    out.planes[0].as_mut_ptr().add(row * w),
                    w,
                );
            }
            for row in 0..(h / 2) {
                ptr::copy_nonoverlapping(
                    frame.data[1].add(row * uv_stride),
                    out.planes[1].as_mut_ptr().add(row * w),
                    w,
                );
            }
        }
        return Ok(out);
    }

    let src_data = [
        frame.data[0] as *const u8,
        frame.data[1] as *const u8,
        frame.data[2] as *const u8,
        frame.data[3] as *const u8,
    ];
    let src_strides = [
        frame.linesize[0],
        frame.linesize[1],
        frame.linesize[2],
        frame.linesize[3],
    ];

    let (y_plane, uv_slice) = out.planes.split_at_mut(1);
    let dst_data = [
        y_plane[0].as_mut_ptr(),
        uv_slice[0].as_mut_ptr(),
        ptr::null_mut(),
        ptr::null_mut(),
    ];
    let dst_strides = [w as c_int, w as c_int, 0, 0];

    sws.convert(
        &SwsPlanes {
            width,
            height,
            format: frame.format,
            data: &src_data,
            strides: &src_strides,
        },
        &SwsPlanesMut {
            width,
            height,
            format: raw::AVPixelFormat_AV_PIX_FMT_NV12,
            data: &dst_data,
            strides: &dst_strides,
        },
    )?;

    debug_assert_eq!(out.format, PixelFormat::Nv12);
    Ok(out)
}

/// Minimal 8-bit 4:2:0 Main Profile 320×184 AV1 keyframe OBU (TD + Sequence Header + Frame).
///
/// FFmpeg's built-in `av1` hwaccel decoder has no software fallback and defers GPU capability
/// checks until the first frame arrives: `avcodec_open2` succeeds on GPUs without AV1 decode
/// (e.g. NVIDIA Pascal/Turing), then fails with `ENOSYS` on packet 0. Probing with this frame
/// once per hardware backend lets [`FfmpegVideoDecoder::open`] fall back to `libdav1d`.
const AV1_PROBE_KEYFRAME: &[u8] = &[
    0x12, 0x00, 0x0a, 0x0e, 0x00, 0x00, 0x00, 0x04, 0x3c, 0xfe, 0xcc, 0x6a, 0xf9, 0x10, 0x20, 0x20,
    0x10, 0x40, 0x32, 0x15, 0x10, 0x00, 0x83, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x28, 0xd1,
    0xd5, 0x1b, 0x00, 0xe5, 0x6a, 0x19, 0x17, 0x53, 0xc4,
];

fn hw_av1_cache(backend: DecoderBackendKind) -> Option<&'static OnceLock<bool>> {
    static CUDA: OnceLock<bool> = OnceLock::new();
    static VAAPI: OnceLock<bool> = OnceLock::new();
    static D3D11VA: OnceLock<bool> = OnceLock::new();
    static QSV: OnceLock<bool> = OnceLock::new();
    match backend {
        DecoderBackendKind::Cuda => Some(&CUDA),
        DecoderBackendKind::Vaapi => Some(&VAAPI),
        DecoderBackendKind::D3d11va => Some(&D3D11VA),
        DecoderBackendKind::Qsv => Some(&QSV),
        // Vulkan Video is only used by `ffmpeg_rs`.
        DecoderBackendKind::Vulkan | DecoderBackendKind::Software => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FfmpegVideoEncoder, VideoEncoder, VideoEncoderConfig};

    /// The encoder can't make a stream over the limit, so the test lowers a decoder's limit
    /// below a small stream's size instead: FFmpeg checks it as the stream sets its size.
    #[test]
    fn decoder_refuses_pictures_over_its_pixel_limit() {
        let cfg = VideoEncoderConfig {
            width: 320,
            height: 180,
            prefer_hardware: false,
            ..VideoEncoderConfig::preset_1080p60(VideoCodecId::H264)
        };
        let Ok(mut enc) = FfmpegVideoEncoder::open(cfg) else {
            return;
        };
        let mut packets = Vec::new();
        enc.encode(&VideoFrame::new_bgra(320, 180, 0), &mut packets)
            .expect("encode");
        let keyframe = packets.first().expect("a keyframe");

        let decoded_frames = |max_pixels: Option<i64>| {
            let mut dec = FfmpegVideoDecoder::open(VideoCodecId::H264, false).expect("decoder");
            assert_eq!(dec.ctx.as_mut().max_pixels, MAX_DECODED_PIXELS);
            if let Some(max_pixels) = max_pixels {
                dec.ctx.as_mut().max_pixels = max_pixels;
            }
            let mut out = Vec::new();
            let _ = dec.decode(&keyframe.data, keyframe.pts_us, &mut out);
            out.len()
        };
        assert_eq!(decoded_frames(None), 1);
        assert_eq!(decoded_frames(Some(320 * 180 - 1)), 0);
    }

    #[test]
    fn av1_decoder_with_prefer_hardware_decodes_keyframe_or_falls_back_to_software() {
        let Ok(mut dec) = FfmpegVideoDecoder::open(VideoCodecId::Av1, true) else {
            return;
        };
        dec.set_display_dimensions(320, 180);
        let mut decoded = Vec::new();
        dec.decode(AV1_PROBE_KEYFRAME, 0, &mut decoded)
            .unwrap_or_else(|e| {
                panic!(
                    "opened AV1 decoder ({}) failed on a valid keyframe: {e}",
                    dec.backend_label()
                )
            });
        assert_eq!(decoded.len(), 1);
        assert_eq!((decoded[0].width, decoded[0].height), (320, 180));
        assert_eq!(decoded[0].format, PixelFormat::Nv12);
    }
}
