//! Lossy animated WebP encoding through libwebp's `WebPAnimEncoder`.
//!
//! The `webp` crate wraps the same encoder but always ends the animation at timestamp 0, which
//! libwebp rejects, so the last frame gets the average duration instead of its own.

use std::ffi::{CStr, c_int};
use std::ptr;

use libwebp_sys as sys;

/// One frame to encode.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// `width * height` RGBA pixels, row by row.
    pub rgba: &'a [u8],
    /// How long the frame shows, in milliseconds.
    pub duration_ms: u32,
}

/// Why an animation could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("animated WebP encoding failed: {0}")]
pub struct EncodeError(String);

/// Owns a `WebPAnimEncoder`.
struct Encoder(*mut sys::WebPAnimEncoder);

impl Encoder {
    fn error(&self) -> EncodeError {
        // SAFETY: the encoder is live; the message it returns lives as long as the encoder.
        let message = unsafe { sys::WebPAnimEncoderGetError(self.0) };
        if message.is_null() {
            return EncodeError("unknown error".into());
        }
        // SAFETY: libwebp returns a NUL-terminated string.
        EncodeError(
            unsafe { CStr::from_ptr(message) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: created by `WebPAnimEncoderNewInternal` and deleted only here.
        unsafe { sys::WebPAnimEncoderDelete(self.0) }
    }
}

/// Owns a `WebPPicture`'s pixel buffers.
struct Picture(sys::WebPPicture);

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: frees only what libwebp allocated for this picture.
        unsafe { sys::WebPPictureFree(&mut self.0) }
    }
}

/// Owns the bytes `WebPAnimEncoderAssemble` returns.
struct Data(sys::WebPData);

impl Drop for Data {
    fn drop(&mut self) {
        // SAFETY: `bytes` is null or was allocated by libwebp for this data.
        unsafe { sys::WebPDataClear(&mut self.0) }
    }
}

/// Encodes `frames` of `width` × `height` as a lossy WebP animation that loops forever.
/// `quality` is libwebp's `0..=100`.
pub fn encode(
    width: u32,
    height: u32,
    frames: &[Frame<'_>],
    quality: f32,
) -> Result<Vec<u8>, EncodeError> {
    let size = |side: u32| {
        c_int::try_from(side)
            .ok()
            .filter(|side| (1..=sys::WEBP_MAX_DIMENSION as c_int).contains(side))
            .ok_or_else(|| EncodeError(format!("bad size {width}×{height}")))
    };
    let (c_width, c_height) = (size(width)?, size(height)?);
    let frame_len = width as usize * height as usize * 4;
    if frames.is_empty() {
        return Err(EncodeError("no frames".into()));
    }
    if let Some(frame) = frames.iter().find(|f| f.rgba.len() != frame_len) {
        return Err(EncodeError(format!(
            "frame of {} bytes, expected {frame_len}",
            frame.rgba.len()
        )));
    }

    let config = sys::WebPConfig::new_with_preset(sys::WebPPreset::WEBP_PRESET_DEFAULT, quality)
        .map_err(|()| EncodeError("bad quality".into()))?;
    let mut options = std::mem::MaybeUninit::<sys::WebPAnimEncoderOptions>::uninit();
    // SAFETY: initialises every field of `options`.
    let ok = unsafe {
        sys::WebPAnimEncoderOptionsInitInternal(
            options.as_mut_ptr(),
            sys::WEBP_MUX_ABI_VERSION as c_int,
        )
    };
    if ok == 0 {
        return Err(EncodeError("libwebp version mismatch".into()));
    }
    // SAFETY: initialised above.
    let options = unsafe { options.assume_init() };
    // SAFETY: `options` is valid for the call; the encoder is owned by the guard.
    let encoder = Encoder(unsafe {
        sys::WebPAnimEncoderNewInternal(
            c_width,
            c_height,
            &options,
            sys::WEBP_MUX_ABI_VERSION as c_int,
        )
    });
    if encoder.0.is_null() {
        return Err(EncodeError("out of memory".into()));
    }

    let mut timestamp: c_int = 0;
    for frame in frames {
        let mut picture =
            Picture(sys::WebPPicture::new().map_err(|()| EncodeError("bad picture".into()))?);
        picture.0.use_argb = 1;
        picture.0.width = c_width;
        picture.0.height = c_height;
        // SAFETY: `rgba` holds `height` rows of `width * 4` bytes, checked above. libwebp copies
        // them into the picture.
        let imported =
            unsafe { sys::WebPPictureImportRGBA(&mut picture.0, frame.rgba.as_ptr(), c_width * 4) };
        if imported == 0 {
            return Err(EncodeError("out of memory".into()));
        }
        // SAFETY: the encoder copies the picture, which may be freed after the call.
        if unsafe { sys::WebPAnimEncoderAdd(encoder.0, &mut picture.0, timestamp, &config) } == 0 {
            return Err(encoder.error());
        }
        timestamp = c_int::try_from(frame.duration_ms)
            .ok()
            .and_then(|duration| timestamp.checked_add(duration))
            .ok_or_else(|| EncodeError("animation too long".into()))?;
    }
    // A null frame marks where the last frame ends.
    // SAFETY: libwebp accepts a null frame and config for this call.
    if unsafe { sys::WebPAnimEncoderAdd(encoder.0, ptr::null_mut(), timestamp, ptr::null()) } == 0 {
        return Err(encoder.error());
    }
    let mut data = Data(sys::WebPData::default());
    // SAFETY: `data` receives a buffer it owns from here on.
    if unsafe { sys::WebPAnimEncoderAssemble(encoder.0, &mut data.0) } == 0 {
        return Err(encoder.error());
    }
    // SAFETY: libwebp returned `size` valid bytes at `bytes`.
    Ok(unsafe { std::slice::from_raw_parts(data.0.bytes, data.0.size) }.to_vec())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use image::codecs::webp::WebPDecoder;
    use image::{AnimationDecoder, RgbaImage};

    use super::*;

    #[test]
    fn every_frame_keeps_its_duration_including_the_last() {
        let colors = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]];
        let images: Vec<RgbaImage> = colors
            .iter()
            .map(|c| RgbaImage::from_pixel(40, 30, image::Rgba(*c)))
            .collect();
        let frames: Vec<Frame<'_>> = images
            .iter()
            .zip([50, 100, 700])
            .map(|(image, duration_ms)| Frame {
                rgba: image.as_raw(),
                duration_ms,
            })
            .collect();
        let bytes = encode(40, 30, &frames, 80.0).unwrap();

        let decoded: Vec<image::Frame> = WebPDecoder::new(std::io::Cursor::new(bytes))
            .unwrap()
            .into_frames()
            .collect_frames()
            .unwrap();
        let delays: Vec<Duration> = decoded.iter().map(|f| f.delay().into()).collect();
        assert_eq!(
            delays,
            [50, 100, 700].map(Duration::from_millis),
            "frame durations"
        );
        for (frame, color) in decoded.iter().zip(colors) {
            let pixel = frame.buffer().get_pixel(20, 15).0;
            assert!(
                pixel.iter().zip(color).all(|(a, b)| a.abs_diff(b) < 8),
                "{pixel:?} is near {color:?}"
            );
        }
    }

    #[test]
    fn mismatched_frames_are_refused() {
        let rgba = [0u8; 16];
        let frame = Frame {
            rgba: &rgba,
            duration_ms: 10,
        };
        assert!(encode(2, 2, &[frame], 80.0).is_ok());
        assert!(encode(3, 2, &[frame], 80.0).is_err());
        assert!(encode(0, 2, &[], 80.0).is_err());
        assert!(encode(2, 2, &[], 80.0).is_err());
    }
}
