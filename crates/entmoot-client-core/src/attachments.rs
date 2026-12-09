//! Files attached to messages, as background tasks of one connection: uploads started from files
//! or a clipboard image, images fetched and decoded for display, and attachments saved to disk.
//! Each task reports through [`ClientUpdate`]s, and all of them stop when the connection ends.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use entmoot_proto::blob::BlobHash;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use tokio::task::{AbortHandle, JoinSet};
use tracing::{debug, info, warn};

use crate::blobs::{BlobTransport, download_file, upload_file};
use crate::client::ClientError;
use crate::runtime::{ClientUpdate, UpdateSender};

/// Decoded images are scaled down to fit a square this many pixels wide.
pub const MAX_DISPLAY_SIDE: u32 = 4096;
/// Images wider or taller than this are not decoded.
const MAX_DECODE_SIDE: u32 = 16_384;
/// Memory a decoder may allocate for one image.
const MAX_DECODE_ALLOC: u64 = 512 * 1024 * 1024;
/// The image cache is trimmed to this size when the client starts.
pub const IMAGE_CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Shortest time between two progress reports of one transfer.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// File name of images pasted from the clipboard.
const PASTED_IMAGE_NAME: &str = "image.png";

/// Names an upload in [`ClientUpdate`]s and [`crate::ClientCommand::CancelUpload`].
pub type UploadId = u64;

static NEXT_UPLOAD_ID: AtomicU64 = AtomicU64::new(1);

/// An image decoded to 8-bit RGBA for display, at most [`MAX_DISPLAY_SIDE`] wide and tall.
#[derive(Clone, PartialEq, Eq)]
pub struct DecodedImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height` RGBA pixels, row by row.
    pub rgba: Bytes,
}

impl fmt::Debug for DecodedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// The attachment tasks of one connection. Dropping it stops them all.
pub(crate) struct Attachments {
    blobs: BlobTransport,
    /// This server's directory in the image cache.
    cache_dir: PathBuf,
    updates: UpdateSender,
    tasks: JoinSet<()>,
    uploads: HashMap<UploadId, AbortHandle>,
}

impl Attachments {
    pub(crate) fn new(blobs: BlobTransport, cache_dir: PathBuf, updates: UpdateSender) -> Self {
        Self {
            blobs,
            cache_dir,
            updates,
            tasks: JoinSet::new(),
            uploads: HashMap::new(),
        }
    }

    fn spawn(&mut self, task: impl Future<Output = ()> + Send + 'static) -> AbortHandle {
        while self.tasks.try_join_next().is_some() {}
        self.uploads.retain(|_, task| !task.is_finished());
        self.tasks.spawn(task)
    }

    /// Uploads each file in `paths` to attach to the next message in `channel_id`.
    pub(crate) fn upload_files(&mut self, channel_id: &str, paths: Vec<PathBuf>) {
        for path in paths {
            let upload_id = NEXT_UPLOAD_ID.fetch_add(1, Ordering::Relaxed);
            let blobs = self.blobs.clone();
            let updates = self.updates.clone();
            let channel_id = channel_id.to_string();
            let task = self.spawn(async move {
                let filename = path
                    .file_name()
                    .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
                let size_bytes = tokio::fs::metadata(&path).await.map_or(0, |m| m.len());
                updates
                    .emit(ClientUpdate::UploadStarted {
                        upload_id,
                        channel_id,
                        filename,
                        size_bytes,
                    })
                    .await;
                let progress = upload_progress(&updates, upload_id);
                let result = upload_file(&blobs, &path, progress)
                    .await
                    .map(|uploaded| uploaded.hash);
                finish_upload(&updates, upload_id, result.map_err(|e| e.to_string())).await;
            });
            self.uploads.insert(upload_id, task);
        }
    }

    /// Uploads the image on the clipboard, as PNG, to attach to the next message in
    /// `channel_id`. Does nothing if the clipboard holds no image.
    pub(crate) fn upload_clipboard_image(&mut self, channel_id: &str) {
        let upload_id = NEXT_UPLOAD_ID.fetch_add(1, Ordering::Relaxed);
        let blobs = self.blobs.clone();
        let updates = self.updates.clone();
        let channel_id = channel_id.to_string();
        let task = self.spawn(async move {
            let png = match tokio::task::spawn_blocking(read_clipboard_png).await {
                Ok(Ok(Some(png))) => Bytes::from(png),
                Ok(Ok(None)) => {
                    debug!("the clipboard holds no image to attach");
                    return;
                }
                Ok(Err(e)) => {
                    warn!(error = %e, "failed to read an image from the clipboard");
                    return;
                }
                Err(e) => {
                    warn!(error = %e, "clipboard reading task failed");
                    return;
                }
            };
            let size_bytes = png.len() as u64;
            updates
                .emit(ClientUpdate::UploadStarted {
                    upload_id,
                    channel_id,
                    filename: PASTED_IMAGE_NAME.to_string(),
                    size_bytes,
                })
                .await;
            let hash = BlobHash::from_bytes(*blake3::hash(&png).as_bytes());
            let progress = upload_progress(&updates, upload_id);
            let result = blobs
                .upload(hash, size_bytes, Cursor::new(png), progress)
                .await
                .map(|_| hash);
            finish_upload(&updates, upload_id, result.map_err(|e| e.to_string())).await;
        });
        self.uploads.insert(upload_id, task);
    }

    /// Stops the upload `upload_id`, if it is still running.
    pub(crate) fn cancel_upload(&mut self, upload_id: UploadId) {
        if let Some(task) = self.uploads.remove(&upload_id) {
            task.abort();
            debug!(upload_id, "upload cancelled");
        }
    }

    /// Fetches the image blob `hash` (from the cache, or else the server) and decodes it.
    pub(crate) fn load_image(&mut self, hash: BlobHash) {
        let blobs = self.blobs.clone();
        let updates = self.updates.clone();
        let cache_dir = self.cache_dir.clone();
        self.spawn(async move {
            let result = load_image(&blobs, &cache_dir, hash).await;
            match &result {
                Ok(image) => debug!(%hash, image.width, image.height, "image loaded"),
                Err(e) => warn!(%hash, error = %e, "failed to load an image"),
            }
            let result = result.map_err(|e| e.to_string());
            updates
                .emit(ClientUpdate::ImageLoaded { hash, result })
                .await;
        });
    }

    /// Saves the blob `hash` of attachment `attachment_id` to `dest`, replacing any file there.
    pub(crate) fn save(&mut self, attachment_id: String, hash: BlobHash, dest: PathBuf) {
        let blobs = self.blobs.clone();
        let updates = self.updates.clone();
        let cache_dir = self.cache_dir.clone();
        self.spawn(async move {
            let progress = throttled(&updates, {
                let attachment_id = attachment_id.clone();
                move |received_bytes| ClientUpdate::SaveProgress {
                    attachment_id: attachment_id.clone(),
                    received_bytes,
                }
            });
            let result = save_blob(&blobs, &cache_dir, hash, &dest, progress)
                .await
                .map_err(|e| e.to_string());
            let update = match result {
                Ok(()) => {
                    info!(%hash, path = %dest.display(), "attachment saved");
                    ClientUpdate::SaveFinished {
                        attachment_id,
                        path: dest,
                    }
                }
                Err(error) => {
                    warn!(%hash, path = %dest.display(), %error, "failed to save an attachment");
                    ClientUpdate::SaveFailed {
                        attachment_id,
                        error,
                    }
                }
            };
            updates.emit(update).await;
        });
    }
}

/// Reports an upload's progress now and then.
fn upload_progress(updates: &UpdateSender, upload_id: UploadId) -> impl FnMut(u64) + use<> {
    throttled(updates, move |sent_bytes| ClientUpdate::UploadProgress {
        upload_id,
        sent_bytes,
    })
}

/// A progress callback that sends `make(bytes)` at most every [`PROGRESS_INTERVAL`], dropping
/// reports while the UI is behind.
fn throttled<F: Fn(u64) -> ClientUpdate>(
    updates: &UpdateSender,
    make: F,
) -> impl FnMut(u64) + use<F> {
    let updates = updates.clone();
    let mut last: Option<Instant> = None;
    move |bytes| {
        if last.is_none_or(|t| t.elapsed() >= PROGRESS_INTERVAL) {
            last = Some(Instant::now());
            updates.try_emit(make(bytes));
        }
    }
}

async fn finish_upload(
    updates: &UpdateSender,
    upload_id: UploadId,
    result: Result<BlobHash, String>,
) {
    let update = match result {
        Ok(hash) => {
            info!(upload_id, %hash, "attachment uploaded");
            ClientUpdate::UploadFinished { upload_id, hash }
        }
        Err(error) => {
            warn!(upload_id, %error, "attachment upload failed");
            ClientUpdate::UploadFailed { upload_id, error }
        }
    };
    updates.emit(update).await;
}

/// The image on the clipboard encoded as PNG, or `None` if there is none.
fn read_clipboard_png() -> Result<Option<Vec<u8>>, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(arboard::Error::ContentNotAvailable) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    let (width, height) = (
        u32::try_from(image.width).map_err(|e| e.to_string())?,
        u32::try_from(image.height).map_err(|e| e.to_string())?,
    );
    let rgba = RgbaImage::from_raw(width, height, image.bytes.into_owned())
        .ok_or("the clipboard image has fewer pixels than its size")?;
    let mut png = Vec::new();
    rgba.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(Some(png))
}

/// The directory in the image cache under `cache_root` for the server named `server` (any
/// string; it is made safe for a file name). Each server gets its own, so one server cannot learn
/// which files another sent by watching what is downloaded.
pub fn server_cache_dir(cache_root: &Path, server: &str) -> PathBuf {
    let name: String = server
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    cache_root.join(name)
}

/// Where the blob `hash` is cached in `cache_dir`.
fn cached_blob_path(cache_dir: &Path, hash: &BlobHash) -> PathBuf {
    cache_dir.join(hash.shard()).join(hash.to_string())
}

/// Fetches the image blob `hash` from the image cache in `cache_dir`, or else from the server
/// into the cache, and decodes it for display (see [`DecodedImage`]).
pub async fn load_image(
    blobs: &BlobTransport,
    cache_dir: &Path,
    hash: BlobHash,
) -> Result<DecodedImage, ClientError> {
    let path = cached_blob_path(cache_dir, &hash);
    if tokio::fs::try_exists(&path).await.unwrap_or(false) {
        // Marks it recently used, so trimming the cache keeps it.
        let touched = path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            fs::OpenOptions::new()
                .write(true)
                .open(touched)?
                .set_modified(SystemTime::now())
        })
        .await;
    } else {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        download_file(blobs, hash, &path, |_| {}).await?;
    }
    tokio::task::spawn_blocking(move || decode_for_display(&path))
        .await
        .map_err(io::Error::other)?
}

/// Saves the blob `hash` to `dest`, replacing any file there: copied from the image cache in
/// `cache_dir` if it is there, else downloaded, calling `on_progress` with the bytes received.
pub async fn save_blob(
    blobs: &BlobTransport,
    cache_dir: &Path,
    hash: BlobHash,
    dest: &Path,
    on_progress: impl FnMut(u64),
) -> Result<(), ClientError> {
    let cached = cached_blob_path(cache_dir, &hash);
    if tokio::fs::try_exists(&cached).await.unwrap_or(false) {
        tokio::fs::copy(&cached, dest).await?;
    } else {
        download_file(blobs, hash, dest, on_progress).await?;
    }
    Ok(())
}

/// Decodes the image file at `path` the right way up, scaled down to fit
/// [`MAX_DISPLAY_SIDE`]. Animated images show their first frame.
fn decode_for_display(path: &Path) -> Result<DecodedImage, ClientError> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    if image.width() > MAX_DISPLAY_SIDE || image.height() > MAX_DISPLAY_SIDE {
        image = image.resize(MAX_DISPLAY_SIDE, MAX_DISPLAY_SIDE, FilterType::Triangle);
    }
    let rgba = image.into_rgba8();
    Ok(DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        rgba: Bytes::from(rgba.into_raw()),
    })
}

/// Deletes the least recently used files in the image cache at `root` until it holds at most
/// `max_bytes`. Blocks while walking the cache.
pub(crate) fn trim_image_cache(root: &Path, max_bytes: u64) -> io::Result<()> {
    let mut files = Vec::new();
    collect_files(root, &mut files)?;
    let mut total: u64 = files.iter().map(|(_, size, _)| size).sum();
    if total <= max_bytes {
        return Ok(());
    }
    files.sort_by_key(|(_, _, modified)| *modified);
    let mut deleted = 0u64;
    for (path, size, _) in files {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total -= size;
            deleted += 1;
        }
    }
    info!(deleted, remaining_bytes = total, "trimmed the image cache");
    Ok(())
}

fn collect_files(dir: &Path, files: &mut Vec<(PathBuf, u64, SystemTime)>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_files(&entry.path(), files)?;
        } else if meta.is_file() {
            files.push((entry.path(), meta.len(), meta.modified()?));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use image::{ImageBuffer, Rgb};

    use super::*;

    #[test]
    fn large_images_are_scaled_down_for_display() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        ImageBuffer::from_fn(8192, 64, |x, _| Rgb([(x % 256) as u8, 0, 0]))
            .save(&path)
            .unwrap();
        let image = decode_for_display(&path).unwrap();
        assert_eq!((image.width, image.height), (4096, 32));
        assert_eq!(image.rgba.len(), 4096 * 32 * 4);

        let small = dir.path().join("small.png");
        ImageBuffer::from_pixel(30, 20, Rgb([1u8, 2, 3]))
            .save(&small)
            .unwrap();
        let image = decode_for_display(&small).unwrap();
        assert_eq!((image.width, image.height), (30, 20));
        assert_eq!(&image.rgba[..4], &[1, 2, 3, 255]);

        std::fs::write(dir.path().join("broken.png"), b"not an image").unwrap();
        assert!(decode_for_display(&dir.path().join("broken.png")).is_err());
    }

    #[test]
    fn trimming_the_cache_deletes_the_least_recently_used_files() {
        let dir = tempfile::tempdir().unwrap();
        let server = server_cache_dir(dir.path(), "chat.example.com:4433");
        assert_eq!(server, dir.path().join("chat_example_com_4433"));
        let now = SystemTime::now();
        for (name, age_secs) in [("old", 300), ("middle", 200), ("new", 100)] {
            let path = server.join("ab").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, [0u8; 100]).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(now - Duration::from_secs(age_secs))
                .unwrap();
        }

        trim_image_cache(dir.path(), 300).unwrap();
        assert!(server.join("ab/old").exists());
        trim_image_cache(dir.path(), 150).unwrap();
        assert!(!server.join("ab/old").exists());
        assert!(!server.join("ab/middle").exists());
        assert!(server.join("ab/new").exists());
        trim_image_cache(&dir.path().join("missing"), 0).unwrap();
    }
}
