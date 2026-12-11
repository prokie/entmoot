//! Uploaded images: their format and size, the small WebP thumbnails chat shows in place of the
//! full image, and avatars. Animated GIFs and WebPs get animated thumbnails.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::{self, FilterType};
use image::metadata::Orientation;
use image::{
    AnimationDecoder, Delay, DynamicImage, Frames, ImageDecoder, ImageFormat, ImageReader, Limits,
    RgbaImage,
};
use tracing::debug;

use crate::webp_encode::{self, Pixels};

/// Thumbnails fit in a square this many pixels wide.
pub const THUMBNAIL_MAX_SIDE: u32 = 512;
/// Animated thumbnails fit in the box chat shows images in, so their many frames spend no
/// memory on pixels nobody sees.
pub const ANIMATED_THUMBNAIL_MAX: (u32, u32) = (400, 300);
/// Most memory an animated thumbnail's frames take decoded, as RGBA. Longer animations keep
/// every second frame (or fourth, …) to fit, each showing for the frames it stands for.
const MAX_ANIMATED_THUMBNAIL_BYTES: usize = 32 * 1024 * 1024;
/// Most pixels decoded for one animated thumbnail, which bounds the time it takes. An
/// animation longer than this is cut short.
const MAX_ANIMATION_DECODE_PIXELS: u64 = 512 * 1024 * 1024;
/// Animation frames asking to show this many milliseconds or fewer show for
/// [`SHORT_FRAME_MS`], as browsers (and the client's image viewer) show them.
const MIN_FRAME_MS: u32 = 10;
/// See [`MIN_FRAME_MS`].
const SHORT_FRAME_MS: u32 = 100;
/// libwebp quality (`0..=100`) of thumbnails.
const THUMBNAIL_QUALITY: f32 = 80.0;
/// Avatars are squares at most this many pixels wide.
pub const AVATAR_MAX_SIDE: u32 = 256;
/// libwebp quality (`0..=100`) of avatars, which are small and shown next to every message.
const AVATAR_QUALITY: f32 = 85.0;
/// Images wider or taller than this are not decoded (no thumbnail).
const MAX_DECODE_SIDE: u32 = 16_384;
/// Memory a decoder may allocate for one image.
const MAX_DECODE_ALLOC: u64 = 512 * 1024 * 1024;

/// What an uploaded image is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageInfo {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime_type: &'static str,
    /// Width as displayed, after applying the EXIF orientation.
    pub width: u32,
    /// Height as displayed, after applying the EXIF orientation.
    pub height: u32,
    /// Lossy WebP thumbnail fitting in [`THUMBNAIL_MAX_SIDE`] (animated, in
    /// [`ANIMATED_THUMBNAIL_MAX`]), or `None` if the image could not be decoded (corrupt, or
    /// too large to decode safely).
    pub thumbnail: Option<Vec<u8>>,
}

/// Reads the file at `path` as an image, if it is one in a supported format, and makes its
/// thumbnail. Blocks while decoding.
pub fn inspect_image(path: &Path) -> Option<ImageInfo> {
    let mut reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let format = reader.format()?;
    let mime_type = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        _ => return None,
    };
    reader.limits(decode_limits());

    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let (width, height) = displayed_size(decoder.dimensions(), orientation);
    let thumbnail = animated_thumbnail(path, format).or_else(|| {
        let mut image = DynamicImage::from_decoder(decoder).ok()?;
        image.apply_orientation(orientation);
        encode_thumbnail(&image)
            .inspect_err(|e| debug!(path = %path.display(), error = %e, "no thumbnail"))
            .ok()
    });
    Some(ImageInfo {
        mime_type,
        width,
        height,
        thumbnail,
    })
}

/// Makes an avatar of the PNG, JPEG, GIF or WebP image at `path`: its middle square (after
/// applying its EXIF orientation), scaled down to [`AVATAR_MAX_SIDE`], as a lossy WebP. An
/// animation's first frame is used. Returns `None` if it is not such an image or cannot be
/// decoded. Blocks while decoding.
pub fn make_avatar(path: &Path) -> Option<Vec<u8>> {
    let mut reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    if !matches!(
        reader.format()?,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        return None;
    }
    reader.limits(decode_limits());
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);

    let side = image.width().min(image.height());
    let square = image.crop_imm(
        (image.width() - side) / 2,
        (image.height() - side) / 2,
        side,
        side,
    );
    let square = if side > AVATAR_MAX_SIDE {
        square.resize_exact(AVATAR_MAX_SIDE, AVATAR_MAX_SIDE, FilterType::Lanczos3)
    } else {
        square
    };
    let side = square.width();
    let encoded = if square.color().has_alpha() {
        let rgba = square.to_rgba8();
        webp_encode::encode_still(side, side, Pixels::Rgba(&rgba), AVATAR_QUALITY)
    } else {
        let rgb = square.to_rgb8();
        webp_encode::encode_still(side, side, Pixels::Rgb(&rgb), AVATAR_QUALITY)
    };
    encoded
        .inspect_err(|e| debug!(path = %path.display(), error = %e, "no avatar"))
        .ok()
}

/// Bounds what decoding one image may take.
fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

/// An animated WebP thumbnail of the GIF or WebP at `path`, or `None` if it is not animated
/// (or no frame decodes).
fn animated_thumbnail(path: &Path, format: ImageFormat) -> Option<Vec<u8>> {
    let file = BufReader::new(File::open(path).ok()?);
    let frames: Frames<'_> = match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(file).ok()?;
            decoder.set_limits(decode_limits()).ok()?;
            decoder.into_frames()
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(file).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            decoder.set_limits(decode_limits()).ok()?;
            decoder.into_frames()
        }
        _ => return None,
    };

    let mut thumbnail = AnimatedThumbnail::new(MAX_ANIMATED_THUMBNAIL_BYTES);
    let mut decoded_pixels = 0;
    for frame in frames {
        // Like browsers, play a damaged or truncated animation up to where it breaks.
        let Ok(frame) = frame else { break };
        decoded_pixels += u64::from(frame.buffer().width()) * u64::from(frame.buffer().height());
        if decoded_pixels > MAX_ANIMATION_DECODE_PIXELS {
            debug!(path = %path.display(), "animated thumbnail cut short; too many pixels");
            break;
        }
        let delay = frame.delay();
        thumbnail.push(frame.into_buffer(), delay);
    }
    match thumbnail.encode() {
        Ok(encoded) => encoded,
        Err(e) => {
            debug!(path = %path.display(), error = %e, "no animated thumbnail; using a still one");
            None
        }
    }
}

/// An animated thumbnail's frames as they decode, thinned out to fit a memory budget.
struct AnimatedThumbnail {
    budget_bytes: usize,
    /// Size of every frame, set by the first.
    size: Option<(u32, u32)>,
    /// Frames kept, with how long each shows in milliseconds.
    frames: Vec<(RgbaImage, u32)>,
    /// Every `stride`th frame pushed is kept; the frames after it add their time to it.
    stride: usize,
    /// Frames pushed so far.
    pushed: usize,
}

impl AnimatedThumbnail {
    fn new(budget_bytes: usize) -> Self {
        Self {
            budget_bytes,
            size: None,
            frames: Vec::new(),
            stride: 1,
            pushed: 0,
        }
    }

    /// Adds the next frame of the animation, which shows for `delay`.
    fn push(&mut self, frame: RgbaImage, delay: Delay) {
        let duration_ms = frame_duration_ms(delay);
        let keep = self.pushed.is_multiple_of(self.stride);
        self.pushed += 1;
        if !keep {
            if let Some((_, duration)) = self.frames.last_mut() {
                *duration = duration.saturating_add(duration_ms);
            }
            return;
        }
        let (width, height) = *self
            .size
            .get_or_insert_with(|| fit_within(frame.dimensions(), ANIMATED_THUMBNAIL_MAX));
        let frame = if frame.dimensions() == (width, height) {
            frame
        } else {
            imageops::resize(&frame, width, height, FilterType::Triangle)
        };
        self.frames.push((frame, duration_ms));
        let frame_bytes = width as usize * height as usize * 4;
        while self.frames.len() > 1 && self.frames.len() * frame_bytes > self.budget_bytes {
            self.halve();
        }
    }

    /// Keeps every second frame, each showing for itself and the frame after it.
    fn halve(&mut self) {
        let mut frames = std::mem::take(&mut self.frames).into_iter();
        while let Some((frame, mut duration)) = frames.next() {
            if let Some((_, next)) = frames.next() {
                duration = duration.saturating_add(next);
            }
            self.frames.push((frame, duration));
        }
        self.stride *= 2;
    }

    /// The animation as lossy WebP, or `None` if it has fewer than two frames.
    fn encode(&self) -> Result<Option<Vec<u8>>, webp_encode::EncodeError> {
        let Some((width, height)) = self.size.filter(|_| self.frames.len() > 1) else {
            return Ok(None);
        };
        let frames: Vec<webp_encode::Frame<'_>> = self
            .frames
            .iter()
            .map(|(frame, duration_ms)| webp_encode::Frame {
                rgba: frame.as_raw(),
                duration_ms: *duration_ms,
            })
            .collect();
        webp_encode::encode_animation(width, height, &frames, THUMBNAIL_QUALITY).map(Some)
    }
}

/// How many milliseconds an animation frame asking for `delay` shows.
fn frame_duration_ms(delay: Delay) -> u32 {
    let (numer, denom) = delay.numer_denom_ms();
    let ms = (f64::from(numer) / f64::from(denom.max(1))).round() as u32;
    if ms <= MIN_FRAME_MS {
        SHORT_FRAME_MS
    } else {
        ms
    }
}

/// `size` scaled down to fit in `max`, keeping its shape (never scaled up).
fn fit_within((width, height): (u32, u32), (max_width, max_height): (u32, u32)) -> (u32, u32) {
    if width <= max_width && height <= max_height {
        return (width, height);
    }
    let scale = f64::min(
        f64::from(max_width) / f64::from(width),
        f64::from(max_height) / f64::from(height),
    );
    let side = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    (side(width), side(height))
}

/// The size an image of `stored` size is shown at once `orientation` is applied.
fn displayed_size(stored: (u32, u32), orientation: Orientation) -> (u32, u32) {
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (stored.1, stored.0),
        _ => stored,
    }
}

/// Scales `image` down to fit [`THUMBNAIL_MAX_SIDE`] (never up) and encodes it as lossy WebP.
fn encode_thumbnail(image: &DynamicImage) -> Result<Vec<u8>, webp_encode::EncodeError> {
    let scaled;
    let image = if image.width() > THUMBNAIL_MAX_SIDE || image.height() > THUMBNAIL_MAX_SIDE {
        scaled = image.thumbnail(THUMBNAIL_MAX_SIDE, THUMBNAIL_MAX_SIDE);
        &scaled
    } else {
        image
    };
    let (width, height) = (image.width(), image.height());
    if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        webp_encode::encode_still(width, height, Pixels::Rgba(&rgba), THUMBNAIL_QUALITY)
    } else {
        let rgb = image.to_rgb8();
        webp_encode::encode_still(width, height, Pixels::Rgb(&rgb), THUMBNAIL_QUALITY)
    }
}

#[cfg(test)]
mod tests {
    use image::{ImageBuffer, Rgb, Rgba};

    use super::*;

    fn decode_webp(bytes: &[u8]) -> DynamicImage {
        let image = image::load_from_memory(bytes).unwrap();
        assert_eq!(image::guess_format(bytes).unwrap(), ImageFormat::WebP);
        image
    }

    #[test]
    fn large_images_get_a_webp_thumbnail_that_keeps_their_shape() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo");
        ImageBuffer::from_fn(2000, 1000, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 90])
        })
        .save_with_format(&path, ImageFormat::Jpeg)
        .unwrap();

        let info = inspect_image(&path).unwrap();
        assert_eq!(
            (info.mime_type, info.width, info.height),
            ("image/jpeg", 2000, 1000)
        );
        let thumbnail = decode_webp(&info.thumbnail.unwrap());
        assert_eq!((thumbnail.width(), thumbnail.height()), (512, 256));
    }

    #[test]
    fn small_images_keep_their_size_and_transparency() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon");
        ImageBuffer::from_fn(40, 30, |x, _| {
            Rgba([200u8, 10, 10, if x < 20 { 0 } else { 255 }])
        })
        .save_with_format(&path, ImageFormat::Png)
        .unwrap();

        let info = inspect_image(&path).unwrap();
        assert_eq!(
            (info.mime_type, info.width, info.height),
            ("image/png", 40, 30)
        );
        let thumbnail = decode_webp(&info.thumbnail.unwrap());
        assert_eq!((thumbnail.width(), thumbnail.height()), (40, 30));
        assert!(thumbnail.color().has_alpha());
    }

    #[test]
    fn broken_images_have_a_size_but_no_thumbnail_and_other_files_are_not_images() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken");
        ImageBuffer::from_fn(300, 200, |x, y| Rgb([x as u8, y as u8, 0]))
            .save_with_format(&path, ImageFormat::Png)
            .unwrap();
        // Keep the header, lose the pixel data.
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() / 3]).unwrap();
        let info = inspect_image(&path).unwrap();
        assert_eq!((info.width, info.height, info.thumbnail), (300, 200, None));

        let text = dir.path().join("notes.png");
        std::fs::write(&text, "not an image, despite the name").unwrap();
        assert_eq!(inspect_image(&text), None);
    }

    #[test]
    fn avatars_are_the_middle_square_scaled_down() {
        let dir = tempfile::tempdir().unwrap();
        // Red, green and blue thirds: the avatar is the green middle.
        let path = dir.path().join("wide");
        ImageBuffer::from_fn(1500, 500, |x, _| match x / 500 {
            0 => Rgb([255u8, 0, 0]),
            1 => Rgb([0, 255, 0]),
            _ => Rgb([0, 0, 255]),
        })
        .save_with_format(&path, ImageFormat::Jpeg)
        .unwrap();
        let avatar = decode_webp(&make_avatar(&path).unwrap()).to_rgba8();
        assert_eq!(avatar.dimensions(), (AVATAR_MAX_SIDE, AVATAR_MAX_SIDE));
        for (x, y) in [(10, 10), (128, 128), (245, 245)] {
            assert!(
                color_near(avatar.get_pixel(x, y).0, GREEN),
                "pixel ({x}, {y}) is {:?}",
                avatar.get_pixel(x, y)
            );
        }

        // A small one keeps its size, and its transparency.
        let path = dir.path().join("tall");
        ImageBuffer::from_fn(40, 90, |_, y| {
            Rgba([200u8, 10, 10, if y < 45 { 0 } else { 255 }])
        })
        .save_with_format(&path, ImageFormat::Png)
        .unwrap();
        let avatar = decode_webp(&make_avatar(&path).unwrap());
        assert_eq!((avatar.width(), avatar.height()), (40, 40));
        assert!(avatar.color().has_alpha());

        let text = dir.path().join("notes.png");
        std::fs::write(&text, "not an image, despite the name").unwrap();
        assert_eq!(make_avatar(&text), None);
    }

    /// The frames of the animated WebP `bytes`: each one's centre pixel and how long it shows.
    fn webp_frames(bytes: &[u8]) -> (u32, u32, Vec<([u8; 4], u32)>) {
        let decoder = WebPDecoder::new(std::io::Cursor::new(bytes)).unwrap();
        assert!(decoder.has_animation());
        let (width, height) = decoder.dimensions();
        let frames = decoder
            .into_frames()
            .map(|frame| {
                let frame = frame.unwrap();
                let (numer, denom) = frame.delay().numer_denom_ms();
                let pixel = frame.buffer().get_pixel(width / 2, height / 2).0;
                (pixel, numer / denom)
            })
            .collect();
        (width, height, frames)
    }

    fn color_near(a: [u8; 4], b: [u8; 4]) -> bool {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(b) < 12)
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];

    fn write_gif(path: &Path, size: (u32, u32), frames: &[([u8; 4], u32)]) {
        let mut encoder = image::codecs::gif::GifEncoder::new(File::create(path).unwrap());
        encoder
            .encode_frames(frames.iter().map(|(color, ms)| {
                image::Frame::from_parts(
                    RgbaImage::from_pixel(size.0, size.1, Rgba(*color)),
                    0,
                    0,
                    Delay::from_numer_denom_ms(*ms, 1),
                )
            }))
            .unwrap();
    }

    #[test]
    fn animated_gifs_get_an_animated_thumbnail_that_keeps_their_timing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dance");
        write_gif(&path, (800, 800), &[(RED, 50), (GREEN, 0), (BLUE, 700)]);

        let info = inspect_image(&path).unwrap();
        assert_eq!(
            (info.mime_type, info.width, info.height),
            ("image/gif", 800, 800)
        );
        let (width, height, frames) = webp_frames(&info.thumbnail.unwrap());
        // Fits the inline box, and the frame asking for no time shows like browsers show it.
        assert_eq!((width, height), (300, 300));
        let colors: Vec<[u8; 4]> = frames.iter().map(|(color, _)| *color).collect();
        assert!(color_near(colors[0], RED) && color_near(colors[1], GREEN));
        assert!(color_near(colors[2], BLUE));
        let durations: Vec<u32> = frames.iter().map(|(_, ms)| *ms).collect();
        assert_eq!(durations, [50, SHORT_FRAME_MS, 700]);

        // A truncated GIF animates the frames before the cut.
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, &bytes[..bytes.len() - 8]).unwrap();
        let (_, _, frames) = webp_frames(&inspect_image(&path).unwrap().thumbnail.unwrap());
        assert_eq!(frames.len(), 2);
    }

    #[test]
    fn animated_webps_get_an_animated_thumbnail_and_one_frame_gifs_a_still_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("loop");
        let images = [RED, BLUE].map(|color| RgbaImage::from_pixel(64, 48, Rgba(color)));
        let frames = [
            webp_encode::Frame {
                rgba: images[0].as_raw(),
                duration_ms: 120,
            },
            webp_encode::Frame {
                rgba: images[1].as_raw(),
                duration_ms: 80,
            },
        ];
        std::fs::write(
            &path,
            webp_encode::encode_animation(64, 48, &frames, 90.0).unwrap(),
        )
        .unwrap();
        let info = inspect_image(&path).unwrap();
        assert_eq!(info.mime_type, "image/webp");
        let (width, height, frames) = webp_frames(&info.thumbnail.unwrap());
        assert_eq!((width, height), (64, 48));
        assert_eq!(
            frames.iter().map(|(_, ms)| *ms).collect::<Vec<_>>(),
            [120, 80]
        );

        let still = dir.path().join("still");
        write_gif(&still, (600, 600), &[(GREEN, 100)]);
        let thumbnail = inspect_image(&still).unwrap().thumbnail.unwrap();
        let decoder = WebPDecoder::new(std::io::Cursor::new(&thumbnail)).unwrap();
        assert!(!decoder.has_animation());
        assert_eq!(decoder.dimensions(), (512, 512));
    }

    #[test]
    fn long_animations_keep_fewer_frames_that_show_longer() {
        // Room for three 10×10 frames.
        let mut thumbnail = AnimatedThumbnail::new(3 * 10 * 10 * 4);
        for index in 0..7u8 {
            let frame = RgbaImage::from_pixel(10, 10, Rgba([index, 0, 0, 255]));
            thumbnail.push(frame, Delay::from_numer_denom_ms(20 + u32::from(index), 1));
        }
        let kept: Vec<(u8, u32)> = thumbnail
            .frames
            .iter()
            .map(|(frame, ms)| (frame.get_pixel(0, 0).0[0], *ms))
            .collect();
        // Frames 0 and 4 stand for 0–3 and 4–6, and the animation lasts just as long.
        assert_eq!(kept, [(0, 20 + 21 + 22 + 23), (4, 24 + 25 + 26)]);
        assert_eq!(thumbnail.stride, 4);
    }

    #[test]
    fn frame_times_and_thumbnail_sizes() {
        let ms = |ms| frame_duration_ms(Delay::from_numer_denom_ms(ms, 1));
        assert_eq!([ms(0), ms(10), ms(11), ms(1500)], [100, 100, 11, 1500]);
        assert_eq!(fit_within((1920, 1080), ANIMATED_THUMBNAIL_MAX), (400, 225));
        assert_eq!(fit_within((480, 480), ANIMATED_THUMBNAIL_MAX), (300, 300));
        assert_eq!(fit_within((200, 100), ANIMATED_THUMBNAIL_MAX), (200, 100));
        assert_eq!(fit_within((10_000, 1), ANIMATED_THUMBNAIL_MAX), (400, 1));
    }

    #[test]
    fn rotated_photos_report_their_displayed_size() {
        assert_eq!(
            displayed_size((4000, 3000), Orientation::Rotate90),
            (3000, 4000)
        );
        assert_eq!(
            displayed_size((4000, 3000), Orientation::FlipHorizontal),
            (4000, 3000)
        );
    }
}
