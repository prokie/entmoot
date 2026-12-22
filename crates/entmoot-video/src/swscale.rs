//! Safe `libswscale` pixel-format conversion and scaling (BT.709 color space).

use std::ffi::{CStr, c_int, c_void};
use std::ptr::{self, NonNull};

use tracing::{debug, warn};

use crate::capture::CapturedFrame;
use crate::ffi::{AvFrame, check_av, pixel_format_to_av, raw};
use crate::gpu::Nv12Downloader;
use crate::{VideoError, VideoFrame};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SwsKey {
    src_w: u32,
    src_h: u32,
    src_fmt: raw::AVPixelFormat,
    dst_w: u32,
    dst_h: u32,
    dst_fmt: raw::AVPixelFormat,
}

/// Source plane pointers and row strides for [`SwsConverter::convert`].
pub(crate) struct SwsPlanes<'a> {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: raw::AVPixelFormat,
    pub(crate) data: &'a [*const u8; 4],
    pub(crate) strides: &'a [c_int; 4],
}

/// Destination plane pointers and row strides for [`SwsConverter::convert`].
pub(crate) struct SwsPlanesMut<'a> {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) format: raw::AVPixelFormat,
    pub(crate) data: &'a [*mut u8; 4],
    pub(crate) strides: &'a [c_int; 4],
}

/// Cached RAII `SwsContext` automatically rebuilt only when dimensions or pixel formats change.
pub(crate) struct SwsConverter {
    key: Option<SwsKey>,
    ctx: Option<NonNull<raw::SwsContext>>,
    /// Frames pointed at the caller's planes for the length of one [`Self::convert`] call;
    /// allocated on first use.
    frames: Option<(AvFrame, AvFrame)>,
}

// SAFETY: `SwsContext` is exclusively owned (`&mut self`) and never shared across threads.
unsafe impl Send for SwsConverter {}

impl SwsConverter {
    pub(crate) fn new() -> Self {
        Self {
            key: None,
            ctx: None,
            frames: None,
        }
    }

    /// Converts and/or scales `src` planes into `dst` planes using BT.709 coefficients.
    pub(crate) fn convert(
        &mut self,
        src: &SwsPlanes<'_>,
        dst: &SwsPlanesMut<'_>,
    ) -> Result<(), VideoError> {
        let key = SwsKey {
            src_w: src.width,
            src_h: src.height,
            src_fmt: src.format,
            dst_w: dst.width,
            dst_h: dst.height,
            dst_fmt: dst.format,
        };
        if self.key != Some(key) {
            self.rebuild(key)?;
        }

        let ctx = self
            .ctx
            .ok_or(VideoError::Allocation("SwsContext"))?
            .as_ptr();
        if self.frames.is_none() {
            self.frames = Some((AvFrame::alloc()?, AvFrame::alloc()?));
        }
        let Some((src_frame, dst_frame)) = self.frames.as_mut() else {
            return Err(VideoError::Allocation("AVFrame"));
        };

        // `sws_scale_frame` is the call that spreads the work over the context's threads;
        // `sws_scale` always runs on the calling thread.
        // SAFETY: The caller guarantees valid plane pointers and strides for `src.height` and
        // `dst.height` rows, and `ctx` was built for exactly these sizes and formats. The frames
        // only borrow the planes: both are unreferenced below, before this call returns, and
        // `sws_scale_frame` keeps no reference to either frame after it returns.
        let rc = unsafe {
            let mut src_data = [ptr::null_mut::<u8>(); 4];
            for (out, &plane) in src_data.iter_mut().zip(src.data) {
                *out = plane.cast_mut();
            }
            let borrowed = borrow_planes(
                src_frame,
                src.width,
                src.height,
                src.format,
                &src_data,
                src.strides,
                true,
            )
            .and_then(|()| {
                borrow_planes(
                    dst_frame,
                    dst.width,
                    dst.height,
                    dst.format,
                    dst.data,
                    dst.strides,
                    false,
                )
            });
            let rc = match borrowed {
                Ok(()) => raw::sws_scale_frame(ctx, dst_frame.as_ptr(), src_frame.as_ptr()),
                Err(e) => {
                    src_frame.unref();
                    dst_frame.unref();
                    return Err(e);
                }
            };
            src_frame.unref();
            dst_frame.unref();
            rc
        };
        if rc < 0 {
            return Err(VideoError::ColorConversionFailed);
        }
        Ok(())
    }

    fn rebuild(&mut self, key: SwsKey) -> Result<(), VideoError> {
        if let Some(old) = self.ctx.take() {
            // SAFETY: Frees previous `SwsContext`.
            unsafe { raw::sws_freeContext(old.as_ptr()) };
        }

        // Set up like `sws_getContext` does, plus a thread count, which only the options can set.
        // SAFETY: Allocates an unconfigured `SwsContext`.
        let ctx = NonNull::new(unsafe { raw::sws_alloc_context() })
            .ok_or(VideoError::Allocation("SwsContext"))?;
        let threads = conversion_threads();
        let opts: [(&CStr, i64); 8] = [
            (c"srcw", i64::from(key.src_w)),
            (c"srch", i64::from(key.src_h)),
            (c"src_format", i64::from(key.src_fmt)),
            (c"dstw", i64::from(key.dst_w)),
            (c"dsth", i64::from(key.dst_h)),
            (c"dst_format", i64::from(key.dst_fmt)),
            (c"sws_flags", i64::from(raw::ENTMOOT_SWS_FAST_BILINEAR)),
            (c"threads", threads),
        ];
        for (name, value) in opts {
            // SAFETY: `ctx` is a live `SwsContext` and `name` one of its option names.
            let rc = unsafe { raw::av_opt_set_int(ctx.as_ptr().cast(), name.as_ptr(), value, 0) };
            if let Err(e) = check_av(rc, "av_opt_set_int") {
                // SAFETY: Frees the context allocated above.
                unsafe { raw::sws_freeContext(ctx.as_ptr()) };
                return Err(e);
            }
        }
        // SAFETY: `ctx` is fully configured; no filters.
        let rc = unsafe { raw::sws_init_context(ctx.as_ptr(), ptr::null_mut(), ptr::null_mut()) };
        if rc < 0 {
            // SAFETY: Frees the context allocated above.
            unsafe { raw::sws_freeContext(ctx.as_ptr()) };
            return Err(VideoError::ColorConversionFailed);
        }

        // Configure BT.709 color conversion coefficients for accurate HD/QHD/4K desktop text colors.
        // SAFETY: `sws_getCoefficients` returns a static 4-element table for `SWS_CS_ITU709`.
        unsafe {
            let table = raw::sws_getCoefficients(raw::SWS_CS_ITU709 as c_int);
            let src_full = c_int::from(matches!(
                key.src_fmt,
                raw::AVPixelFormat_AV_PIX_FMT_BGRA | raw::AVPixelFormat_AV_PIX_FMT_RGBA
            ));
            let dst_full = c_int::from(matches!(
                key.dst_fmt,
                raw::AVPixelFormat_AV_PIX_FMT_BGRA | raw::AVPixelFormat_AV_PIX_FMT_RGBA
            ));
            raw::sws_setColorspaceDetails(
                ctx.as_ptr(),
                table,
                src_full,
                table,
                dst_full,
                0,
                1 << 16,
                1 << 16,
            );
        }

        debug!(
            src_w = key.src_w,
            src_h = key.src_h,
            dst_w = key.dst_w,
            dst_h = key.dst_h,
            threads,
            "built colour conversion context"
        );
        self.ctx = Some(ctx);
        self.key = Some(key);
        Ok(())
    }
}

/// Threads each conversion is split across: up to 4, and at most half the logical CPUs.
///
/// Four cut a 1440p BGRA → NV12 conversion from 4.1 to 1.3 ms (2160p: 9.2 to 2.6 ms); more save
/// well under a millisecond and take cores from what is being shared, such as a game. Every
/// converter (encoder, preview, each watched stream's decoder) has threads of its own.
fn conversion_threads() -> i64 {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    (cpus / 2).clamp(1, 4) as i64
}

/// Points `frame` at caller-owned planes without copying them, through buffers whose free
/// callback does nothing, so FFmpeg can take references to them during one call. Without buffers
/// FFmpeg would copy the planes into ones of its own first.
///
/// # Safety
/// `data` and `strides` must describe valid planes of a `width` × `height` frame in `format`,
/// and the caller must unreference `frame` before the planes are freed or reused.
unsafe fn borrow_planes(
    frame: &mut AvFrame,
    width: u32,
    height: u32,
    format: raw::AVPixelFormat,
    data: &[*mut u8; 4],
    strides: &[c_int; 4],
    read_only: bool,
) -> Result<(), VideoError> {
    unsafe extern "C" fn keep_plane(_opaque: *mut c_void, _data: *mut u8) {}

    frame.unref();
    let height = c_int::try_from(height).map_err(|_| VideoError::InvalidFrameLayout("height"))?;
    let mut sizes = [0usize; 4];
    let linesizes = strides.map(|s| s as isize);
    // SAFETY: Computes plane byte sizes from the format, height and strides.
    let rc = unsafe {
        raw::av_image_fill_plane_sizes(sizes.as_mut_ptr(), format, height, linesizes.as_ptr())
    };
    check_av(rc, "av_image_fill_plane_sizes")?;

    let raw_frame = frame.as_mut();
    raw_frame.width =
        c_int::try_from(width).map_err(|_| VideoError::InvalidFrameLayout("width"))?;
    raw_frame.height = height;
    raw_frame.format = format;
    let flags = if read_only {
        raw::AV_BUFFER_FLAG_READONLY as c_int
    } else {
        0
    };
    for (idx, (&plane, &size)) in data.iter().zip(&sizes).enumerate() {
        if plane.is_null() || size == 0 {
            break;
        }
        // SAFETY: `plane` stays valid until the caller unreferences `frame`; `keep_plane` leaves
        // it to its owner.
        let buf =
            unsafe { raw::av_buffer_create(plane, size, Some(keep_plane), ptr::null_mut(), flags) };
        if buf.is_null() {
            return Err(VideoError::Allocation("AVBufferRef"));
        }
        raw_frame.buf[idx] = buf;
        raw_frame.data[idx] = plane;
        raw_frame.linesize[idx] = strides[idx];
    }
    Ok(())
}

impl Drop for SwsConverter {
    fn drop(&mut self) {
        if let Some(ctx) = self.ctx.take() {
            // SAFETY: Frees owned `SwsContext` once.
            unsafe { raw::sws_freeContext(ctx.as_ptr()) };
        }
    }
}

/// Converts and scales [`VideoFrame`]s of any [`PixelFormat`](crate::PixelFormat) into new,
/// tightly packed [`PixelFormat::Nv12`](crate::PixelFormat::Nv12) frames (BT.709, limited
/// range), e.g. for a local screen-share preview.
///
/// The `SwsContext` is cached and rebuilt only when the sizes or formats change.
pub struct Nv12Scaler {
    sws: SwsConverter,
    /// Used instead of `sws` unless only FFmpeg is to be used.
    #[cfg(feature = "ffmpeg-rs")]
    native: Option<ffmpeg_rs::CpuScaler>,
    /// Scales frames that are in GPU memory; created on the first one.
    gpu: Option<Nv12Downloader>,
    /// Set once scaling on the GPU has failed: GPU frames are then read back and scaled here.
    gpu_failed: bool,
}

impl Default for Nv12Scaler {
    fn default() -> Self {
        Self::new()
    }
}

impl Nv12Scaler {
    /// Creates a scaler; the conversion context is built on first use.
    pub fn new() -> Self {
        Self {
            sws: SwsConverter::new(),
            #[cfg(feature = "ffmpeg-rs")]
            native: crate::backend::native_enabled().then(ffmpeg_rs::CpuScaler::default),
            gpu: None,
            gpu_failed: false,
        }
    }

    /// Like [`Self::to_nv12`], for a frame that may still be on the GPU that captured it. Such a
    /// frame is scaled there, so that only the result is copied into CPU memory.
    ///
    /// # Errors
    /// As [`Self::to_nv12`], or [`VideoError::Gpu`] if a GPU frame can't be read at all.
    pub fn captured_to_nv12(
        &mut self,
        src: &CapturedFrame,
        width: u32,
        height: u32,
    ) -> Result<VideoFrame, VideoError> {
        if let CapturedFrame::Gpu(frame) = src
            && !self.gpu_failed
            && crate::gpu_input_enabled()
        {
            check_nv12_size(width, height)?;
            let scaled = self
                .gpu
                .get_or_insert_with(|| Nv12Downloader::new(frame.device().clone()))
                .download(frame, width, height);
            match scaled {
                Ok(out) => return Ok(out),
                Err(e) => {
                    warn!(error = %e, "scaling a captured frame on the GPU failed; using the CPU");
                    self.gpu_failed = true;
                    self.gpu = None;
                }
            }
        }
        self.to_nv12(&*src.to_cpu()?, width, height)
    }

    /// Returns `src` converted to a new `width` × `height` NV12 frame with the same timestamp.
    ///
    /// # Errors
    /// [`VideoError::InvalidDimensions`] or [`VideoError::InvalidFrameLayout`] if `src` or the
    /// output size is invalid (sizes must be even and at least 2), or
    /// [`VideoError::ColorConversionFailed`] if `libswscale` fails.
    pub fn to_nv12(
        &mut self,
        src: &VideoFrame,
        width: u32,
        height: u32,
    ) -> Result<VideoFrame, VideoError> {
        src.validate()?;
        check_nv12_size(width, height)?;
        #[cfg(feature = "ffmpeg-rs")]
        if let Some(scaler) = &mut self.native {
            return crate::native::to_nv12(scaler, src, width, height);
        }
        let dst_stride =
            c_int::try_from(width).map_err(|_| VideoError::InvalidDimensions { width, height })?;

        let mut src_data = [ptr::null::<u8>(); 4];
        let mut src_strides = [0 as c_int; 4];
        for (idx, (plane, &stride)) in src.planes.iter().zip(&src.strides).enumerate().take(4) {
            src_data[idx] = plane.as_ptr();
            src_strides[idx] = c_int::try_from(stride)
                .map_err(|_| VideoError::InvalidFrameLayout("plane stride exceeds c_int"))?;
        }

        let mut out = VideoFrame::new_nv12(width, height, src.pts_us);
        let (y_plane, uv_plane) = out.planes.split_at_mut(1);
        let dst_data = [
            y_plane[0].as_mut_ptr(),
            uv_plane[0].as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
        ];
        let dst_strides = [dst_stride, dst_stride, 0, 0];

        // `validate` guarantees every source plane covers `stride * rows`, and `out` is a
        // tightly packed NV12 frame of exactly `width` × `height`.
        self.sws.convert(
            &SwsPlanes {
                width: src.width,
                height: src.height,
                format: pixel_format_to_av(src.format),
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
        Ok(out)
    }
}

/// Refuses output sizes that 4:2:0 chroma can't have.
fn check_nv12_size(width: u32, height: u32) -> Result<(), VideoError> {
    if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(VideoError::InvalidDimensions { width, height });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PixelFormat;

    fn solid_bgra(width: u32, height: u32, [b, g, r]: [u8; 3]) -> VideoFrame {
        let mut frame = VideoFrame::new_bgra(width, height, 42);
        for (i, byte) in frame.planes[0].iter_mut().enumerate() {
            *byte = [b, g, r, 255][i % 4];
        }
        frame
    }

    #[test]
    fn nv12_scaler_downscales_bgra_to_limited_range_bt709() {
        let mut scaler = Nv12Scaler::new();
        // (BGRA colour, expected limited-range BT.709 Y, Cb, Cr)
        let cases = [
            ([255, 255, 255], (235, 128, 128)),
            ([0, 0, 0], (16, 128, 128)),
            ([0, 0, 255], (63, 102, 240)),
            ([255, 0, 0], (32, 240, 118)),
        ];
        for (bgr, (y, cb, cr)) in cases {
            let out = scaler
                .to_nv12(&solid_bgra(64, 32, bgr), 32, 16)
                .expect("convert");
            assert_eq!((out.width, out.height, out.pts_us), (32, 16, 42));
            assert_eq!(out.format, PixelFormat::Nv12);
            out.validate().expect("valid NV12 output");
            let close = |got: u8, want: u8| got.abs_diff(want) <= 2;
            // Sample the centre, away from any edge filtering.
            let y_px = out.planes[0][8 * 32 + 16];
            let uv = &out.planes[1][4 * 32 + 16..4 * 32 + 18];
            assert!(
                close(y_px, y) && close(uv[0], cb) && close(uv[1], cr),
                "{bgr:?}: got Y {y_px} Cb {} Cr {}, want {y} {cb} {cr}",
                uv[0],
                uv[1]
            );
        }
    }

    #[test]
    fn nv12_scaler_rejects_odd_or_tiny_output_sizes() {
        let mut scaler = Nv12Scaler::new();
        let src = solid_bgra(64, 32, [0, 0, 0]);
        for (w, h) in [(31, 16), (32, 15), (0, 16), (32, 0)] {
            assert!(matches!(
                scaler.to_nv12(&src, w, h),
                Err(VideoError::InvalidDimensions { .. })
            ));
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn captured_frames_the_gpu_cannot_scale_are_scaled_on_the_cpu() {
        use crate::d3d11::tests::{test_device, upload};
        let (Some(device), Some(other)) = (test_device(), test_device()) else {
            return;
        };
        let mut scaler = Nv12Scaler::new();
        let red = solid_bgra(640, 360, [0, 0, 255]);
        // The scaler is set up on the first frame's device, which can't read the other's.
        for device in [&device, &other, &device] {
            let frame = CapturedFrame::from(upload(device, &red));
            let out = scaler.captured_to_nv12(&frame, 320, 180).expect("convert");
            assert_eq!((out.width, out.height, out.pts_us), (320, 180, 42));
            assert!(out.planes[0][180 * 320 / 2].abs_diff(63) <= 2);
        }
        assert!(scaler.gpu_failed);
    }
}
