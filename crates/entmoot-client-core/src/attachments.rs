//! Files attached to messages, as background tasks of one connection: uploads started from files
//! or the clipboard, images fetched and decoded for display, and attachments saved to disk.
//! Each task reports through [`ClientUpdate`]s, and all of them stop when the connection ends.

use std::collections::HashMap;
use std::fmt;
use std::fs;
#[cfg(feature = "clipboard")]
use std::io::Cursor;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use entmoot_proto::blob::BlobHash;
#[cfg(any(feature = "clipboard", test))]
use image::RgbaImage;
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::error::{LimitError, LimitErrorKind};
use image::imageops::{self, FilterType};
use image::metadata::Orientation;
use image::{
    AnimationDecoder, Delay, DynamicImage, Frames, ImageDecoder, ImageError, ImageFormat,
    ImageReader, Limits,
};
use tokio::sync::Semaphore;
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
/// Decoded frames of one animation may take up this many bytes; later frames are dropped.
const MAX_ANIMATION_BYTES: usize = 256 * 1024 * 1024;
/// Maximum number of frames kept for one animation; later frames are dropped.
const MAX_ANIMATION_FRAMES: usize = 2_000;
/// Estimated per-frame metadata overhead (`ImageFrame` + `Bytes` backing allocation) counted
/// against [`MAX_ANIMATION_BYTES`] so tiny 1×1 frames cannot bypass the memory cap.
const ANIMATION_FRAME_OVERHEAD_BYTES: usize = 128;
/// Frames meant to show for this long or less are shown for [`SHORT_FRAME_DELAY`], as browsers
/// do: such delays are usually a mistake, and would make animations run far too fast.
const MIN_FRAME_DELAY: Duration = Duration::from_millis(10);
/// See [`MIN_FRAME_DELAY`].
const SHORT_FRAME_DELAY: Duration = Duration::from_millis(100);
/// The image cache is trimmed to this size when the client starts.
pub const IMAGE_CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Maximum number of images decoded concurrently per connection.
const MAX_CONCURRENT_IMAGE_DECODES: usize = 4;
/// Shortest time between two progress reports of one transfer.
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// File name of images pasted from the clipboard.
#[cfg(feature = "clipboard")]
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
    /// One frame for a still image; an animation's frames in order, to be looped. Never
    /// empty.
    pub frames: Vec<ImageFrame>,
}

/// One frame of a [`DecodedImage`].
#[derive(Clone, PartialEq, Eq)]
pub struct ImageFrame {
    /// `width * height` RGBA pixels, row by row.
    pub rgba: Bytes,
    /// How long an animation shows it; zero for a still image.
    pub delay: Duration,
}

impl fmt::Debug for ImageFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageFrame")
            .field("rgba_bytes", &self.rgba.len())
            .field("delay", &self.delay)
            .finish()
    }
}

impl fmt::Debug for DecodedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodedImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("frames", &self.frames.len())
            .finish_non_exhaustive()
    }
}

/// The attachment tasks of one connection. Dropping it stops them all.
pub(crate) struct Attachments {
    blobs: BlobTransport,
    /// This server's directory in the image cache.
    cache_dir: PathBuf,
    updates: UpdateSender,
    decode_permits: Arc<Semaphore>,
    tasks: JoinSet<()>,
    uploads: HashMap<UploadId, AbortHandle>,
    image_loads: HashMap<BlobHash, AbortHandle>,
}

impl Attachments {
    pub(crate) fn new(blobs: BlobTransport, cache_dir: PathBuf, updates: UpdateSender) -> Self {
        Self {
            blobs,
            cache_dir,
            updates,
            decode_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_IMAGE_DECODES)),
            tasks: JoinSet::new(),
            uploads: HashMap::new(),
            image_loads: HashMap::new(),
        }
    }

    /// Stops every task, as dropping it would.
    pub(crate) fn stop_all(&mut self) {
        self.tasks.abort_all();
        self.uploads.clear();
        self.image_loads.clear();
    }

    fn spawn(&mut self, task: impl Future<Output = ()> + Send + 'static) -> AbortHandle {
        while self.tasks.try_join_next().is_some() {}
        self.uploads.retain(|_, task| !task.is_finished());
        self.image_loads.retain(|_, task| !task.is_finished());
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
                let metadata = tokio::fs::metadata(&path).await;
                let size_bytes = metadata.as_ref().map_or(0, |m| m.len());
                updates
                    .emit(ClientUpdate::UploadStarted {
                        upload_id,
                        channel_id,
                        filename,
                        size_bytes,
                    })
                    .await;
                if let Ok(meta) = metadata
                    && !meta.is_file()
                {
                    let error = if meta.is_dir() {
                        "folders can't be attached"
                    } else {
                        "only regular files can be attached"
                    };
                    finish_upload(&updates, upload_id, Err(error.to_string())).await;
                    return;
                }
                let progress = upload_progress(&updates, upload_id);
                let result = upload_file(&blobs, &path, progress)
                    .await
                    .map(|uploaded| uploaded.hash);
                finish_upload(&updates, upload_id, result.map_err(|e| e.to_string())).await;
            });
            self.uploads.insert(upload_id, task);
        }
    }

    /// Attaches what the clipboard holds to the next message in `channel_id`. Files copied in
    /// a file manager are reported with [`ClientUpdate::FilesPasted`], to be attached like
    /// dropped ones; they come first because file managers may add an icon as an image.
    /// Otherwise the image on the clipboard is uploaded as PNG. Does nothing if the clipboard
    /// holds neither.
    #[cfg(feature = "clipboard")]
    pub(crate) fn upload_clipboard(&mut self, channel_id: &str) {
        let upload_id = NEXT_UPLOAD_ID.fetch_add(1, Ordering::Relaxed);
        let blobs = self.blobs.clone();
        let updates = self.updates.clone();
        let channel_id = channel_id.to_string();
        let task = self.spawn(async move {
            let (png, hash) = match tokio::task::spawn_blocking(read_clipboard).await {
                Ok(Ok(Clipboard::Files(paths))) => {
                    debug!(files = paths.len(), "files pasted from the clipboard");
                    updates
                        .emit(ClientUpdate::FilesPasted { channel_id, paths })
                        .await;
                    return;
                }
                Ok(Ok(Clipboard::Image(png, hash))) => (Bytes::from(png), hash),
                Ok(Ok(Clipboard::Nothing)) => {
                    debug!("the clipboard holds no files or image to attach");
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
            let progress = upload_progress(&updates, upload_id);
            let result = blobs
                .upload(hash, size_bytes, Cursor::new(png), progress)
                .await
                .map(|_| hash);
            finish_upload(&updates, upload_id, result.map_err(|e| e.to_string())).await;
        });
        self.uploads.insert(upload_id, task);
    }

    /// No-op when the `clipboard` feature is disabled.
    #[cfg(not(feature = "clipboard"))]
    pub(crate) fn upload_clipboard(&mut self, _channel_id: &str) {
        debug!("clipboard support is disabled in this build");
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
        self.image_loads.retain(|_, task| !task.is_finished());
        if self.image_loads.contains_key(&hash) {
            debug!(%hash, "image load already in flight");
            return;
        }
        let blobs = self.blobs.clone();
        let updates = self.updates.clone();
        let cache_dir = self.cache_dir.clone();
        let decode_permits = Arc::clone(&self.decode_permits);
        let task = self.spawn(async move {
            let result =
                load_image_with_permits(&blobs, &cache_dir, hash, Some(&decode_permits)).await;
            match &result {
                Ok(image) => debug!(
                    %hash,
                    image.width,
                    image.height,
                    frames = image.frames.len(),
                    "image loaded"
                ),
                Err(e) => warn!(%hash, error = %e, "failed to load an image"),
            }
            let result = result.map_err(|e| e.to_string());
            updates
                .emit(ClientUpdate::ImageLoaded { hash, result })
                .await;
        });
        self.image_loads.insert(hash, task);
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

/// What the clipboard holds to attach.
#[cfg(feature = "clipboard")]
enum Clipboard {
    /// Files copied in a file manager.
    Files(Vec<PathBuf>),
    /// An image, encoded as PNG, with its BLAKE3 hash.
    Image(Vec<u8>, BlobHash),
    Nothing,
}

/// Reads the files on the clipboard, or else its image.
#[cfg(feature = "clipboard")]
fn read_clipboard() -> Result<Clipboard, String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    match clipboard.get().file_list() {
        // An empty list is a URI list without local files, such as a copied link.
        Ok(paths) if !paths.is_empty() => return Ok(Clipboard::Files(paths)),
        Ok(_) | Err(arboard::Error::ContentNotAvailable) => {}
        Err(e) => debug!(error = %e, "failed to read files from the clipboard"),
    }
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(arboard::Error::ContentNotAvailable) => return Ok(Clipboard::Nothing),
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
    let hash = BlobHash::from_bytes(*blake3::hash(&png).as_bytes());
    Ok(Clipboard::Image(png, hash))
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

/// Loads and decodes a cached image blob `hash` from any server subdirectory under `cache_root`,
/// returning `None` if it is not cached on disk. Blocks while reading and decoding.
pub(crate) fn load_cached_image_any_server(
    cache_root: &Path,
    hash: &BlobHash,
) -> Option<DecodedImage> {
    let entries = fs::read_dir(cache_root).ok()?;
    for entry in entries.flatten() {
        let path = cached_blob_path(&entry.path(), hash);
        if path.is_file() {
            return decode_for_display(&path).ok();
        }
    }
    None
}

/// Fetches the image blob `hash` from the image cache in `cache_dir`, or else from the server
/// into the cache, and decodes it for display (see [`DecodedImage`]).
pub async fn load_image(
    blobs: &BlobTransport,
    cache_dir: &Path,
    hash: BlobHash,
) -> Result<DecodedImage, ClientError> {
    load_image_with_permits(blobs, cache_dir, hash, None).await
}

async fn load_image_with_permits(
    blobs: &BlobTransport,
    cache_dir: &Path,
    hash: BlobHash,
    decode_permits: Option<&Semaphore>,
) -> Result<DecodedImage, ClientError> {
    let path = cached_blob_path(cache_dir, &hash);
    let from_cache = tokio::fs::try_exists(&path).await.unwrap_or(false);
    if from_cache {
        // Marks it recently used, so trimming the cache keeps it.
        let touched = path.clone();
        let _ = tokio::task::spawn_blocking(move || {
            fs::OpenOptions::new()
                .write(true)
                .open(touched)?
                .set_modified(SystemTime::now())
        })
        .await;
        match decode_with_permit(&path, decode_permits).await {
            Ok(image) => return Ok(image),
            Err(e) => {
                debug!(%hash, error = %e, "cached image could not be decoded; re-downloading");
                let _ = tokio::fs::remove_file(&path).await;
            }
        }
    }
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    download_file(blobs, hash, &path, |_| {}).await?;
    decode_with_permit(&path, decode_permits).await
}

async fn decode_with_permit(
    path: &Path,
    decode_permits: Option<&Semaphore>,
) -> Result<DecodedImage, ClientError> {
    let _permit = match decode_permits {
        Some(sem) => Some(sem.acquire().await.map_err(io::Error::other)?),
        None => None,
    };
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || decode_for_display(&path))
        .await
        .map_err(io::Error::other)?
}

/// Saves the blob `hash` to `dest`, replacing any file there: copied atomically from the image
/// cache in `cache_dir` if it is there, else downloaded, calling `on_progress` with the bytes
/// received.
pub async fn save_blob(
    blobs: &BlobTransport,
    cache_dir: &Path,
    hash: BlobHash,
    dest: &Path,
    on_progress: impl FnMut(u64),
) -> Result<(), ClientError> {
    let cached = cached_blob_path(cache_dir, &hash);
    if tokio::fs::try_exists(&cached).await.unwrap_or(false) {
        let dest_owned = dest.to_path_buf();
        let copy_res =
            tokio::task::spawn_blocking(move || copy_file_atomically(&cached, &dest_owned))
                .await
                .map_err(io::Error::other)?;
        match copy_res {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                debug!(%hash, "cached blob disappeared before save; downloading");
            }
            Err(e) => return Err(e.into()),
        }
    }
    download_file(blobs, hash, dest, on_progress).await?;
    Ok(())
}

/// Copies `src` to a unique synced temp file beside `dest`, then renames it into place.
fn copy_file_atomically(src: &Path, dest: &Path) -> io::Result<()> {
    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

    let mut reader = fs::File::open(src)?;
    if let Some(dir) = dest.parent()
        && !dir.as_os_str().is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let seq = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
    let temp = dest.with_file_name(format!(".{name}.{}.{seq}.tmp", std::process::id()));

    let result = (|| -> io::Result<()> {
        let mut writer = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)?;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()?;
        drop(writer);
        fs::rename(&temp, dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

/// Decodes the image file at `path` the right way up, scaled down to fit
/// [`MAX_DISPLAY_SIDE`]: every frame of an animated GIF or WebP, else the image itself.
fn decode_for_display(path: &Path) -> Result<DecodedImage, ClientError> {
    let mut reader = ImageReader::open(path)?.with_guessed_format()?;
    if let Some(format @ (ImageFormat::Gif | ImageFormat::WebP)) = reader.format()
        && let Some(animation) = decode_animation(path, format)?
    {
        return Ok(animation);
    }
    reader.limits(decode_limits());
    let mut decoder = reader.into_decoder()?;
    check_decode_alloc(decoder.total_bytes())?;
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
        frames: vec![ImageFrame {
            rgba: Bytes::from(rgba.into_raw()),
            delay: Duration::ZERO,
        }],
    })
}

/// Bounds what decoding one image may take.
pub(crate) fn decode_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

/// Rejects an image whose decoded buffer would exceed [`MAX_DECODE_ALLOC`].
///
/// `image::codecs::webp::WebPDecoder` does not override `ImageDecoder::set_limits`, so checking
/// `decoder.total_bytes()` explicitly enforces the allocation cap for WebP as well.
pub(crate) fn check_decode_alloc(bytes: u64) -> Result<(), ImageError> {
    if bytes > MAX_DECODE_ALLOC {
        return Err(ImageError::Limits(LimitError::from_kind(
            LimitErrorKind::InsufficientMemory,
        )));
    }
    Ok(())
}

/// Conservative allocation estimate for an animated image (output frame, internal RGBA buffer,
/// and canvas).
fn animation_alloc_bytes(width: u32, height: u32) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4)
        .saturating_mul(3)
}

/// The frames of the animated GIF or WebP at `path`, or `None` if it is a still image. Frames
/// past [`MAX_ANIMATION_BYTES`] or [`MAX_ANIMATION_FRAMES`] are dropped.
fn decode_animation(path: &Path, format: ImageFormat) -> Result<Option<DecodedImage>, ClientError> {
    decode_animation_with_limits(path, format, MAX_ANIMATION_BYTES, MAX_ANIMATION_FRAMES)
}

fn decode_animation_with_limits(
    path: &Path,
    format: ImageFormat,
    max_bytes: usize,
    max_frames: usize,
) -> Result<Option<DecodedImage>, ClientError> {
    let file = BufReader::new(fs::File::open(path)?);
    let frames: Frames<'_> = match format {
        ImageFormat::Gif => {
            let mut decoder = GifDecoder::new(file)?;
            decoder.set_limits(decode_limits())?;
            let (width, height) = decoder.dimensions();
            check_decode_alloc(animation_alloc_bytes(width, height))?;
            decoder.into_frames()
        }
        ImageFormat::WebP => {
            let mut decoder = WebPDecoder::new(file)?;
            if !decoder.has_animation() {
                return Ok(None);
            }
            decoder.set_limits(decode_limits())?;
            let (width, height) = decoder.dimensions();
            check_decode_alloc(animation_alloc_bytes(width, height))?;
            decoder.into_frames()
        }
        _ => return Ok(None),
    };

    let mut decoded: Vec<ImageFrame> = Vec::new();
    let mut size = None;
    let mut total_bytes: usize = 0;
    for frame in frames {
        if decoded.len() >= max_frames {
            debug!(
                path = %path.display(),
                frames = decoded.len(),
                "animation cut short at frame limit"
            );
            break;
        }
        // Like browsers, play a damaged or truncated animation up to where it breaks.
        let frame = match frame {
            Ok(frame) => frame,
            Err(err) if !decoded.is_empty() => {
                debug!(path = %path.display(), frames = decoded.len(), %err, "animation cut short by a bad frame");
                break;
            }
            Err(err) => return Err(err.into()),
        };
        let delay = frame_delay(frame.delay());
        let mut buffer = frame.into_buffer();
        let (width, height) =
            *size.get_or_insert_with(|| display_size(buffer.width(), buffer.height()));
        if (buffer.width(), buffer.height()) != (width, height) {
            buffer = imageops::resize(&buffer, width, height, FilterType::Triangle);
        }
        total_bytes = total_bytes
            .saturating_add(buffer.len())
            .saturating_add(ANIMATION_FRAME_OVERHEAD_BYTES);
        if total_bytes > max_bytes && !decoded.is_empty() {
            debug!(
                path = %path.display(),
                frames = decoded.len(),
                "animation cut short to bound its memory"
            );
            break;
        }
        decoded.push(ImageFrame {
            rgba: Bytes::from(buffer.into_raw()),
            delay,
        });
    }
    let Some((width, height)) = size else {
        return Ok(None);
    };
    if decoded.len() == 1 {
        decoded[0].delay = Duration::ZERO;
    }
    Ok(Some(DecodedImage {
        width,
        height,
        frames: decoded,
    }))
}

/// `width` × `height` scaled down to fit [`MAX_DISPLAY_SIDE`], keeping its shape.
fn display_size(width: u32, height: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= MAX_DISPLAY_SIDE {
        return (width, height);
    }
    let scale = |side: u32| {
        ((u64::from(side) * u64::from(MAX_DISPLAY_SIDE)) / u64::from(longest)).max(1) as u32
    };
    (scale(width), scale(height))
}

/// How long to show an animation frame that asks for `delay`.
fn frame_delay(delay: Delay) -> Duration {
    let (numer, denom) = delay.numer_denom_ms();
    let delay = Duration::from_secs_f64(f64::from(numer) / f64::from(denom.max(1)) / 1000.0);
    if delay <= MIN_FRAME_DELAY {
        SHORT_FRAME_DELAY
    } else {
        delay
    }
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
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        // `DirEntry::metadata` does not traverse symlinks and reuses directory-listing metadata
        // on Windows without an extra lookup.
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if meta.is_dir() {
            collect_files(&entry.path(), files)?;
        } else if meta.is_file() {
            let modified = match meta.modified() {
                Ok(modified) => modified,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            files.push((entry.path(), meta.len(), modified));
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
        assert_eq!(image.frames.len(), 1);
        assert_eq!(image.frames[0].rgba.len(), 4096 * 32 * 4);

        let small = dir.path().join("small.png");
        ImageBuffer::from_pixel(30, 20, Rgb([1u8, 2, 3]))
            .save(&small)
            .unwrap();
        let image = decode_for_display(&small).unwrap();
        assert_eq!((image.width, image.height), (30, 20));
        assert_eq!(&image.frames[0].rgba[..4], &[1, 2, 3, 255]);
        assert_eq!(image.frames[0].delay, Duration::ZERO);

        std::fs::write(dir.path().join("broken.png"), b"not an image").unwrap();
        assert!(decode_for_display(&dir.path().join("broken.png")).is_err());
    }

    /// Frames of solid red, green and blue, shown for 50, 0 and 200 ms.
    fn rgb_frames() -> Vec<(RgbaImage, u32)> {
        [
            ([255, 0, 0, 255], 50),
            ([0, 255, 0, 255], 0),
            ([0, 0, 255, 255], 200),
        ]
        .into_iter()
        .map(|(color, ms)| (RgbaImage::from_pixel(40, 30, image::Rgba(color)), ms))
        .collect()
    }

    fn assert_rgb_animation(image: &DecodedImage) {
        assert_eq!((image.width, image.height), (40, 30));
        let firsts: Vec<&[u8]> = image.frames.iter().map(|f| &f.rgba[..3]).collect();
        assert_eq!(firsts, [&[255, 0, 0][..], &[0, 255, 0], &[0, 0, 255]]);
        let delays: Vec<Duration> = image.frames.iter().map(|f| f.delay).collect();
        // A frame asking for no delay is shown like browsers show it.
        assert_eq!(
            delays,
            [
                Duration::from_millis(50),
                SHORT_FRAME_DELAY,
                Duration::from_millis(200)
            ]
        );
    }

    /// An animated WebP of `frames`, each showing for its milliseconds: lossless stills from
    /// `image` (which encodes no animations) wrapped in WebP's animation chunks.
    fn animated_webp(frames: &[(RgbaImage, u32)]) -> Vec<u8> {
        fn chunk(out: &mut Vec<u8>, fourcc: &[u8; 4], payload: &[u8]) {
            out.extend_from_slice(fourcc);
            out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            out.extend_from_slice(payload);
            if payload.len() % 2 == 1 {
                out.push(0);
            }
        }
        fn u24(out: &mut Vec<u8>, value: u32) {
            out.extend_from_slice(&value.to_le_bytes()[..3]);
        }

        let (width, height) = frames[0].0.dimensions();
        let mut body = b"WEBP".to_vec();
        // Flags: has alpha, is animated.
        let mut vp8x = vec![0x12, 0, 0, 0];
        u24(&mut vp8x, width - 1);
        u24(&mut vp8x, height - 1);
        chunk(&mut body, b"VP8X", &vp8x);
        // No background colour; loops forever.
        chunk(&mut body, b"ANIM", &[0; 6]);
        for (frame, ms) in frames {
            let mut still = Vec::new();
            image::codecs::webp::WebPEncoder::new_lossless(&mut still)
                .encode(
                    frame.as_raw(),
                    width,
                    height,
                    image::ExtendedColorType::Rgba8,
                )
                .unwrap();
            // A simple file: the RIFF header, then one `VP8L` chunk.
            assert_eq!(&still[12..16], b"VP8L");
            let mut anmf = Vec::new();
            u24(&mut anmf, 0);
            u24(&mut anmf, 0);
            u24(&mut anmf, width - 1);
            u24(&mut anmf, height - 1);
            u24(&mut anmf, *ms);
            // Replaces the canvas instead of blending onto it.
            anmf.push(0x02);
            anmf.extend_from_slice(&still[12..]);
            chunk(&mut body, b"ANMF", &anmf);
        }
        let mut file = b"RIFF".to_vec();
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend(body);
        file
    }

    #[test]
    fn animated_gifs_decode_every_frame_with_its_delay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anim.gif");
        let mut encoder = image::codecs::gif::GifEncoder::new(fs::File::create(&path).unwrap());
        encoder
            .encode_frames(rgb_frames().into_iter().map(|(buffer, ms)| {
                image::Frame::from_parts(buffer, 0, 0, Delay::from_numer_denom_ms(ms, 1))
            }))
            .unwrap();
        drop(encoder);
        assert_rgb_animation(&decode_for_display(&path).unwrap());

        // A truncated GIF plays the frames before the cut.
        let bytes = fs::read(&path).unwrap();
        let truncated = dir.path().join("truncated.gif");
        fs::write(&truncated, &bytes[..bytes.len() - 8]).unwrap();
        let image = decode_for_display(&truncated).unwrap();
        assert_eq!(image.frames.len(), 2);

        // A GIF with one frame is a still image.
        let still = dir.path().join("still.gif");
        RgbaImage::from_pixel(8, 8, image::Rgba([9, 9, 9, 255]))
            .save(&still)
            .unwrap();
        let image = decode_for_display(&still).unwrap();
        assert_eq!(image.frames.len(), 1);
        assert_eq!(image.frames[0].delay, Duration::ZERO);
    }

    #[test]
    fn animated_webps_decode_every_frame_with_its_delay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anim.webp");
        fs::write(&path, animated_webp(&rgb_frames())).unwrap();
        assert_rgb_animation(&decode_for_display(&path).unwrap());
    }

    #[test]
    fn decode_alloc_limit_rejects_oversized_webp_headers() {
        assert!(check_decode_alloc(MAX_DECODE_ALLOC).is_ok());
        assert!(check_decode_alloc(MAX_DECODE_ALLOC + 1).is_err());

        fn vp8x_webp(width: u32, height: u32, animated: bool) -> Vec<u8> {
            let mut body = b"WEBP".to_vec();
            let flags = if animated { 0x12 } else { 0x10 };
            let mut vp8x = vec![flags, 0, 0, 0];
            vp8x.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
            vp8x.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
            body.extend_from_slice(b"VP8X");
            body.extend_from_slice(&(vp8x.len() as u32).to_le_bytes());
            body.extend_from_slice(&vp8x);
            let packed = (width - 1) | ((height - 1) << 14);
            let mut vp8l = vec![0x2f];
            vp8l.extend_from_slice(&packed.to_le_bytes());
            vp8l.push(0);
            if animated {
                body.extend_from_slice(b"ANIM");
                body.extend_from_slice(&6u32.to_le_bytes());
                body.extend_from_slice(&[0; 6]);
                let mut anmf = Vec::new();
                anmf.extend_from_slice(&[0; 6]); // x=0, y=0
                anmf.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
                anmf.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
                anmf.extend_from_slice(&[0; 3]); // duration=0
                anmf.push(0x02); // dispose/blend flags
                anmf.extend_from_slice(b"VP8L");
                anmf.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
                anmf.extend_from_slice(&vp8l);
                body.extend_from_slice(b"ANMF");
                body.extend_from_slice(&(anmf.len() as u32).to_le_bytes());
                body.extend_from_slice(&anmf);
            } else {
                body.extend_from_slice(b"VP8L");
                body.extend_from_slice(&(vp8l.len() as u32).to_le_bytes());
                body.extend_from_slice(&vp8l);
            }
            let mut file = b"RIFF".to_vec();
            file.extend_from_slice(&(body.len() as u32).to_le_bytes());
            file.extend(body);
            file
        }

        let dir = tempfile::tempdir().unwrap();
        let still = dir.path().join("huge.webp");
        fs::write(&still, vp8x_webp(16_384, 16_384, false)).unwrap();
        let err = decode_for_display(&still).unwrap_err();
        assert!(
            matches!(err, ClientError::ImageDecode(ImageError::Limits(_))),
            "expected limits error, got {err:?}"
        );

        let anim = dir.path().join("huge_anim.webp");
        fs::write(&anim, vp8x_webp(10_000, 10_000, true)).unwrap();
        let err = decode_for_display(&anim).unwrap_err();
        assert!(
            matches!(err, ClientError::ImageDecode(ImageError::Limits(_))),
            "expected limits error, got {err:?}"
        );
    }

    #[test]
    fn animation_decoder_enforces_frame_and_overhead_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tiny.gif");
        let mut encoder = image::codecs::gif::GifEncoder::new(fs::File::create(&path).unwrap());
        encoder
            .encode_frames((0..5u8).map(|i| {
                image::Frame::from_parts(
                    RgbaImage::from_pixel(1, 1, image::Rgba([i * 40, 0, 0, 255])),
                    0,
                    0,
                    Delay::from_numer_denom_ms(50, 1),
                )
            }))
            .unwrap();
        drop(encoder);

        let capped_frames = decode_animation_with_limits(&path, ImageFormat::Gif, usize::MAX, 3)
            .unwrap()
            .unwrap();
        assert_eq!(capped_frames.frames.len(), 3);

        // Each 1×1 frame costs 4 pixel bytes + ANIMATION_FRAME_OVERHEAD_BYTES.
        let two_frame_budget = 2 * (4 + ANIMATION_FRAME_OVERHEAD_BYTES);
        let capped_bytes =
            decode_animation_with_limits(&path, ImageFormat::Gif, two_frame_budget, 100)
                .unwrap()
                .unwrap();
        assert_eq!(capped_bytes.frames.len(), 2);
    }

    #[test]
    fn large_animations_are_scaled_to_fit_like_still_images() {
        assert_eq!(display_size(8192, 64), (4096, 32));
        assert_eq!(display_size(100, 20_000), (20, 4096));
        assert_eq!(display_size(640, 480), (640, 480));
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

    #[test]
    fn copy_file_atomically_replaces_destination_without_temp_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let dest = dir.path().join("out/dest.bin");
        fs::write(&src, b"hello").unwrap();

        copy_file_atomically(&src, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"hello");

        fs::write(&src, b"world!").unwrap();
        copy_file_atomically(&src, &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"world!");

        let leftovers: Vec<_> = fs::read_dir(dest.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec!["dest.bin"]);

        let missing = dir.path().join("missing.bin");
        assert_eq!(
            copy_file_atomically(&missing, &dest).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn trimming_the_cache_ignores_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("cache");
        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("keep.bin");
        fs::write(&outside_file, [0u8; 200]).unwrap();

        let link_dir = cache_dir.join("linked_dir");
        let link_file = cache_dir.join("linked_file");
        #[cfg(unix)]
        let link_res = std::os::unix::fs::symlink(&outside_dir, &link_dir)
            .and_then(|()| std::os::unix::fs::symlink(&outside_file, &link_file));
        #[cfg(windows)]
        let link_res = std::os::windows::fs::symlink_dir(&outside_dir, &link_dir)
            .and_then(|()| std::os::windows::fs::symlink_file(&outside_file, &link_file));

        if let Err(e) = link_res {
            if e.kind() == io::ErrorKind::PermissionDenied || e.raw_os_error() == Some(1314) {
                return;
            }
            panic!("failed to create test symlink: {e}");
        }

        trim_image_cache(&cache_dir, 0).unwrap();
        assert!(outside_file.exists());
    }
}
