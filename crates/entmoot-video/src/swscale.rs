//! Safe `libswscale` pixel-format conversion and scaling (BT.709 color space).

use std::ffi::c_int;
use std::ptr::{self, NonNull};

use crate::ffi::{pixel_format_to_av, raw};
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
}

// SAFETY: `SwsContext` is exclusively owned (`&mut self`) and never shared across threads.
unsafe impl Send for SwsConverter {}

impl SwsConverter {
    pub(crate) fn new() -> Self {
        Self {
            key: None,
            ctx: None,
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
        // SAFETY: `ctx` matches exact source/dest geometry & pixel formats; caller guarantees valid
        // plane pointers & strides for `src.height` and `dst.height` rows.
        let out_h = unsafe {
            raw::sws_scale(
                ctx,
                src.data.as_ptr(),
                src.strides.as_ptr(),
                0,
                src.height as c_int,
                dst.data.as_ptr(),
                dst.strides.as_ptr(),
            )
        };
        if out_h <= 0 {
            return Err(VideoError::ColorConversionFailed);
        }
        Ok(())
    }

    fn rebuild(&mut self, key: SwsKey) -> Result<(), VideoError> {
        if let Some(old) = self.ctx.take() {
            // SAFETY: Frees previous `SwsContext`.
            unsafe { raw::sws_freeContext(old.as_ptr()) };
        }

        // SAFETY: Valid dimensions and pixel format enum values.
        let ptr = unsafe {
            raw::sws_getContext(
                key.src_w as c_int,
                key.src_h as c_int,
                key.src_fmt,
                key.dst_w as c_int,
                key.dst_h as c_int,
                key.dst_fmt,
                raw::ENTMOOT_SWS_FAST_BILINEAR as c_int,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        let ctx = NonNull::new(ptr).ok_or(VideoError::Allocation("SwsContext"))?;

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

        self.ctx = Some(ctx);
        self.key = Some(key);
        Ok(())
    }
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
        }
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
        let invalid_size = || VideoError::InvalidDimensions { width, height };
        if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(invalid_size());
        }
        let dst_stride = c_int::try_from(width).map_err(|_| invalid_size())?;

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
}
