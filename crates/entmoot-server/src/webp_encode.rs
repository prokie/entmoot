//! Lossy WebP encoding through libwebp: still images with `WebPEncode`, animations with
//! `WebPAnimEncoder`. (`image` only encodes lossless still WebP, and the `webp` crate's
//! animation encoder drops the last frame's duration.)

use std::ffi::{CStr, c_int};
use std::mem::MaybeUninit;
use std::ptr;

use libwebp_sys as sys;

/// Pixels of an image to encode, row by row.
#[derive(Debug, Clone, Copy)]
pub enum Pixels<'a> {
    /// 3 bytes a pixel.
    Rgb(&'a [u8]),
    /// 4 bytes a pixel.
    Rgba(&'a [u8]),
}

/// One frame of an animation to encode.
#[derive(Debug, Clone, Copy)]
pub struct Frame<'a> {
    /// `width * height` RGBA pixels, row by row.
    pub rgba: &'a [u8],
    /// How long the frame shows, in milliseconds.
    pub duration_ms: u32,
}

/// Why an image could not be encoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("WebP encoding failed: {0}")]
pub struct EncodeError(String);

/// Owns a `WebPPicture`'s pixel buffers.
struct Picture(sys::WebPPicture);

impl Picture {
    /// A picture holding a copy of `pixels`, which must be `width` × `height`.
    fn import(width: c_int, height: c_int, pixels: Pixels<'_>) -> Result<Self, EncodeError> {
        let (bytes, channels) = match pixels {
            Pixels::Rgb(bytes) => (bytes, 3),
            Pixels::Rgba(bytes) => (bytes, 4),
        };
        let expected = width as usize * height as usize * channels;
        if bytes.len() != expected {
            return Err(EncodeError(format!(
                "{} bytes of pixels, expected {expected}",
                bytes.len()
            )));
        }
        let picture = sys::WebPPicture::new().map_err(|()| EncodeError("bad picture".into()))?;
        let mut picture = Self(picture);
        picture.0.use_argb = 1;
        picture.0.width = width;
        picture.0.height = height;
        let stride = width * channels as c_int;
        // SAFETY: `bytes` holds `height` rows of `stride` bytes, checked above. libwebp copies
        // them into buffers the picture owns.
        let imported = unsafe {
            match pixels {
                Pixels::Rgb(_) => sys::WebPPictureImportRGB(&mut picture.0, bytes.as_ptr(), stride),
                Pixels::Rgba(_) => {
                    sys::WebPPictureImportRGBA(&mut picture.0, bytes.as_ptr(), stride)
                }
            }
        };
        if imported == 0 {
            return Err(EncodeError("out of memory".into()));
        }
        Ok(picture)
    }
}

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: frees only what libwebp allocated for this picture.
        unsafe { sys::WebPPictureFree(&mut self.0) }
    }
}

/// Owns a `WebPAnimEncoder`.
struct AnimEncoder(*mut sys::WebPAnimEncoder);

impl AnimEncoder {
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

impl Drop for AnimEncoder {
    fn drop(&mut self) {
        // SAFETY: created by `WebPAnimEncoderNewInternal` and deleted only here.
        unsafe { sys::WebPAnimEncoderDelete(self.0) }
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

/// Owns the output of `WebPEncode`.
struct MemoryWriter(sys::WebPMemoryWriter);

impl Drop for MemoryWriter {
    fn drop(&mut self) {
        // SAFETY: frees only what `WebPMemoryWrite` allocated.
        unsafe { sys::WebPMemoryWriterClear(&mut self.0) }
    }
}

/// `width` and `height` as libwebp takes them, if WebP can hold an image that size.
fn dimensions(width: u32, height: u32) -> Result<(c_int, c_int), EncodeError> {
    let side = |side: u32| {
        c_int::try_from(side)
            .ok()
            .filter(|side| (1..=sys::WEBP_MAX_DIMENSION as c_int).contains(side))
            .ok_or_else(|| EncodeError(format!("bad size {width}×{height}")))
    };
    Ok((side(width)?, side(height)?))
}

/// Lossy encoding settings at `quality` (`0..=100`).
fn lossy_config(quality: f32) -> Result<sys::WebPConfig, EncodeError> {
    sys::WebPConfig::new_with_preset(sys::WebPPreset::WEBP_PRESET_DEFAULT, quality)
        .map_err(|()| EncodeError(format!("bad quality {quality}")))
}

/// Encodes a `width` × `height` image as lossy WebP. `quality` is libwebp's `0..=100`.
pub fn encode_still(
    width: u32,
    height: u32,
    pixels: Pixels<'_>,
    quality: f32,
) -> Result<Vec<u8>, EncodeError> {
    let (width, height) = dimensions(width, height)?;
    let config = lossy_config(quality)?;
    let mut picture = Picture::import(width, height, pixels)?;
    let mut writer = MaybeUninit::<sys::WebPMemoryWriter>::uninit();
    // SAFETY: initialises every field of `writer`.
    unsafe { sys::WebPMemoryWriterInit(writer.as_mut_ptr()) };
    // SAFETY: initialised above.
    let mut writer = MemoryWriter(unsafe { writer.assume_init() });
    picture.0.writer = Some(sys::WebPMemoryWrite);
    picture.0.custom_ptr = (&raw mut writer.0).cast();
    // SAFETY: `picture` writes through `WebPMemoryWrite` into `writer`, which outlives the call.
    if unsafe { sys::WebPEncode(&config, &mut picture.0) } == 0 {
        return Err(EncodeError(format!("{:?}", picture.0.error_code)));
    }
    if writer.0.mem.is_null() {
        return Err(EncodeError("no output".into()));
    }
    // SAFETY: libwebp wrote `size` bytes at `mem`.
    Ok(unsafe { std::slice::from_raw_parts(writer.0.mem, writer.0.size) }.to_vec())
}

/// Encodes `frames` of `width` × `height` as a lossy WebP animation that loops forever.
/// `quality` is libwebp's `0..=100`.
pub fn encode_animation(
    width: u32,
    height: u32,
    frames: &[Frame<'_>],
    quality: f32,
) -> Result<Vec<u8>, EncodeError> {
    let (c_width, c_height) = dimensions(width, height)?;
    if frames.is_empty() {
        return Err(EncodeError("no frames".into()));
    }
    let config = lossy_config(quality)?;
    let mut options = MaybeUninit::<sys::WebPAnimEncoderOptions>::uninit();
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
    let encoder = AnimEncoder(unsafe {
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
        let mut picture = Picture::import(c_width, c_height, Pixels::Rgba(frame.rgba))?;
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
    use image::{AnimationDecoder, ImageDecoder, RgbImage, RgbaImage};

    use super::*;

    fn near(a: &[u8], b: &[u8]) -> bool {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) < 8)
    }

    #[test]
    fn still_images_encode_with_or_without_alpha() {
        let rgb = RgbImage::from_pixel(40, 30, image::Rgb([10, 200, 30]));
        let bytes = encode_still(40, 30, Pixels::Rgb(rgb.as_raw()), 80.0).unwrap();
        let decoder = WebPDecoder::new(std::io::Cursor::new(&bytes)).unwrap();
        assert!(!decoder.has_animation());
        assert_eq!(decoder.dimensions(), (40, 30));
        let image = image::load_from_memory(&bytes).unwrap().to_rgb8();
        assert!(near(&image.get_pixel(20, 15).0, &[10, 200, 30]));

        let rgba = RgbaImage::from_fn(40, 30, |x, _| {
            image::Rgba([0, 0, 0, if x < 20 { 0 } else { 255 }])
        });
        let bytes = encode_still(40, 30, Pixels::Rgba(rgba.as_raw()), 80.0).unwrap();
        let image = image::load_from_memory(&bytes).unwrap();
        assert!(image.color().has_alpha());
        assert_eq!(image.to_rgba8().get_pixel(5, 5).0[3], 0);
    }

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
        let bytes = encode_animation(40, 30, &frames, 80.0).unwrap();

        let decoded: Vec<image::Frame> = WebPDecoder::new(std::io::Cursor::new(bytes))
            .unwrap()
            .into_frames()
            .collect_frames()
            .unwrap();
        let delays: Vec<Duration> = decoded.iter().map(|f| f.delay().into()).collect();
        assert_eq!(delays, [50, 100, 700].map(Duration::from_millis));
        for (frame, color) in decoded.iter().zip(colors) {
            let pixel = frame.buffer().get_pixel(20, 15).0;
            assert!(near(&pixel, &color), "{pixel:?} is near {color:?}");
        }
    }

    #[test]
    fn wrong_sizes_are_refused() {
        let rgba = [0u8; 16];
        let frame = Frame {
            rgba: &rgba,
            duration_ms: 10,
        };
        assert!(encode_animation(2, 2, &[frame], 80.0).is_ok());
        assert!(encode_animation(3, 2, &[frame], 80.0).is_err());
        assert!(encode_animation(0, 2, &[], 80.0).is_err());
        assert!(encode_animation(2, 2, &[], 80.0).is_err());
        assert!(encode_still(2, 2, Pixels::Rgb(&rgba), 80.0).is_err());
        assert!(encode_still(20_000, 1, Pixels::Rgb(&rgba), 80.0).is_err());
    }
}
