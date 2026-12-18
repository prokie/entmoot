//! Our avatar: the middle square of an image the user picked, kept as a PNG in the data directory
//! and set on every server we connect to. Each server makes its own small WebP from it.

use std::fs;
use std::io::{self, Cursor, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use entmoot_proto::blob::BlobHash;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};

use crate::attachments::{DecodedImage, ImageFrame, check_decode_alloc, decode_limits};

/// Our avatar is kept as a square at most this many pixels wide, so uploading it to a server
/// that lacks it is quick. Servers shrink it further.
pub(crate) const LOCAL_AVATAR_MAX_SIDE: u32 = 512;

/// Our avatar, as kept on disk.
#[derive(Clone)]
pub(crate) struct LocalAvatar {
    /// Hash of the PNG, which names it on servers.
    pub(crate) hash: BlobHash,
    /// The PNG, uploaded to servers that lack it.
    pub(crate) png: Bytes,
    /// Its pixels, for the UI.
    pub(crate) image: DecodedImage,
}

impl LocalAvatar {
    /// Makes our avatar from the image file at `source`: its middle square (after applying its
    /// EXIF orientation), scaled down to [`LOCAL_AVATAR_MAX_SIDE`]. Blocks while decoding.
    pub(crate) fn from_image_file(source: &Path) -> Result<Self, String> {
        let mut reader = ImageReader::open(source)
            .and_then(ImageReader::with_guessed_format)
            .map_err(|e| e.to_string())?;
        if reader.format().is_none() {
            return Err("not a PNG, JPEG, GIF or WebP image".to_string());
        }
        reader.limits(decode_limits());
        let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
        check_decode_alloc(decoder.total_bytes()).map_err(|e| e.to_string())?;
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        let mut image = DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
        image.apply_orientation(orientation);

        let square = middle_square(&image, LOCAL_AVATAR_MAX_SIDE);
        let square = if square.color().has_alpha() {
            DynamicImage::ImageRgba8(square.into_rgba8())
        } else {
            DynamicImage::ImageRgb8(square.into_rgb8())
        };
        let mut png = Vec::new();
        square
            .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        Ok(Self::new(png, square))
    }

    /// Loads the avatar saved at `path`, or `None` if there is none. Blocks.
    pub(crate) fn load(path: &Path) -> io::Result<Option<Self>> {
        let png = match fs::read(path) {
            Ok(png) => png,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut reader = ImageReader::with_format(Cursor::new(&png), ImageFormat::Png);
        reader.limits(decode_limits());
        let decoder = reader
            .into_decoder()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        check_decode_alloc(decoder.total_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let image = DynamicImage::from_decoder(decoder)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Some(Self::new(png, image)))
    }

    fn new(png: Vec<u8>, image: DynamicImage) -> Self {
        let rgba = image.into_rgba8();
        Self {
            hash: BlobHash::from_bytes(*blake3::hash(&png).as_bytes()),
            png: Bytes::from(png),
            image: DecodedImage {
                width: rgba.width(),
                height: rgba.height(),
                frames: vec![ImageFrame {
                    rgba: Bytes::from(rgba.into_raw()),
                    delay: Duration::ZERO,
                }],
            },
        }
    }

    /// Saves it atomically at `path` via a unique synced temp file, replacing what is there.
    /// Blocks.
    pub(crate) fn save(&self, path: &Path) -> io::Result<()> {
        static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            fs::create_dir_all(dir)?;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "avatar.png".into());
        let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));

        let result = (|| -> io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temp)?;
            file.write_all(&self.png)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }
}

/// The middle square of `image`, scaled down to at most `max_side` wide.
fn middle_square(image: &DynamicImage, max_side: u32) -> DynamicImage {
    let side = image.width().min(image.height());
    let square = image.crop_imm(
        (image.width() - side) / 2,
        (image.height() - side) / 2,
        side,
        side,
    );
    if side > max_side {
        square.resize_exact(max_side, max_side, FilterType::Lanczos3)
    } else {
        square
    }
}

/// Removes the avatar saved at `path`, if there is one. Blocks.
pub(crate) fn remove_saved(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use image::{ImageBuffer, Rgb, Rgba};

    use super::*;

    #[test]
    fn avatars_are_the_middle_square_saved_as_png() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("photo.jpg");
        // Blue top and bottom, red middle.
        ImageBuffer::from_fn(800, 2400, |_, y| {
            if (800..1600).contains(&y) {
                Rgb([255u8, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        })
        .save_with_format(&photo, ImageFormat::Jpeg)
        .unwrap();

        let avatar = LocalAvatar::from_image_file(&photo).unwrap();
        assert_eq!(
            (avatar.image.width, avatar.image.height),
            (LOCAL_AVATAR_MAX_SIDE, LOCAL_AVATAR_MAX_SIDE)
        );
        let rgba = &avatar.image.frames[0].rgba;
        assert!(rgba.chunks(4).all(|px| px[0] > 200 && px[2] < 60));

        let saved = dir.path().join("profile/avatar.png");
        avatar.save(&saved).unwrap();
        let loaded = LocalAvatar::load(&saved).unwrap().unwrap();
        assert_eq!(loaded.hash, avatar.hash);
        assert_eq!(loaded.image, avatar.image);
        assert_eq!(
            loaded.hash,
            BlobHash::from_bytes(*blake3::hash(&fs::read(&saved).unwrap()).as_bytes())
        );

        remove_saved(&saved).unwrap();
        remove_saved(&saved).unwrap();
        assert!(LocalAvatar::load(&saved).unwrap().is_none());
    }

    #[test]
    fn small_avatars_keep_their_size_and_transparency() {
        let dir = tempfile::tempdir().unwrap();
        let icon = dir.path().join("icon");
        ImageBuffer::from_fn(64, 48, |x, _| {
            Rgba([10u8, 200, 10, if x < 32 { 0 } else { 255 }])
        })
        .save_with_format(&icon, ImageFormat::Png)
        .unwrap();
        let avatar = LocalAvatar::from_image_file(&icon).unwrap();
        assert_eq!((avatar.image.width, avatar.image.height), (48, 48));
        let alphas: Vec<u8> = avatar.image.frames[0]
            .rgba
            .chunks(4)
            .map(|px| px[3])
            .collect();
        assert!(alphas.contains(&0) && alphas.contains(&255));

        let notes = dir.path().join("notes.png");
        fs::write(&notes, "not an image").unwrap();
        assert!(LocalAvatar::from_image_file(&notes).is_err());
    }
}
