//! Uploaded images: their format and size, and the small WebP thumbnails chat shows in place of
//! the full image.

use std::path::Path;

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

/// Thumbnails fit in a square this many pixels wide.
pub const THUMBNAIL_MAX_SIDE: u32 = 512;
/// libwebp quality (`0..=100`) of thumbnails.
const THUMBNAIL_QUALITY: f32 = 80.0;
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
    /// Lossy WebP thumbnail fitting in [`THUMBNAIL_MAX_SIDE`], or `None` if the image could not
    /// be decoded (corrupt, or too large to decode safely).
    pub thumbnail: Option<Vec<u8>>,
}

/// Reads the file at `path` as an image, if it is one in a supported format, and makes its
/// thumbnail. Blocks while decoding.
pub fn inspect_image(path: &Path) -> Option<ImageInfo> {
    let mut reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mime_type = match reader.format()? {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Gif => "image/gif",
        ImageFormat::WebP => "image/webp",
        _ => return None,
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);

    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let (width, height) = displayed_size(decoder.dimensions(), orientation);
    let thumbnail = DynamicImage::from_decoder(decoder).ok().map(|mut image| {
        image.apply_orientation(orientation);
        encode_thumbnail(&image)
    });
    Some(ImageInfo {
        mime_type,
        width,
        height,
        thumbnail,
    })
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
fn encode_thumbnail(image: &DynamicImage) -> Vec<u8> {
    let scaled;
    let image = if image.width() > THUMBNAIL_MAX_SIDE || image.height() > THUMBNAIL_MAX_SIDE {
        scaled = image.thumbnail(THUMBNAIL_MAX_SIDE, THUMBNAIL_MAX_SIDE);
        &scaled
    } else {
        image
    };
    let (width, height) = (image.width(), image.height());
    let encoded = if image.color().has_alpha() {
        let rgba = image.to_rgba8();
        webp::Encoder::from_rgba(&rgba, width, height).encode(THUMBNAIL_QUALITY)
    } else {
        let rgb = image.to_rgb8();
        webp::Encoder::from_rgb(&rgb, width, height).encode(THUMBNAIL_QUALITY)
    };
    encoded.to_vec()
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
