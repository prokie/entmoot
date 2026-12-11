//! Files attached to messages, as the app keeps them: uploads waiting in each channel's
//! composer, images decoded for display, and attachments being saved.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use entmoot_client_core::{DecodedImage, UploadId};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{AttachmentInfo, NewAttachment};
use iced::widget::image;

/// Most files one message can attach (the server's limit).
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 10;

/// A file uploading to attach to the next message in a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingUpload {
    /// Names the upload in core updates.
    pub upload_id: UploadId,
    /// The file's name.
    pub filename: String,
    /// The file's size.
    pub size_bytes: u64,
    /// How far it got.
    pub state: UploadState,
}

/// How far a [`PendingUpload`] got.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadState {
    /// Bytes are being sent.
    Uploading {
        /// Bytes sent so far.
        sent_bytes: u64,
    },
    /// Stored on the server, ready to attach.
    Ready(BlobHash),
    /// The upload failed; the file is left out of the message.
    Failed(String),
}

/// Uploads waiting in each channel's composer, in the order they started.
#[derive(Debug, Default)]
pub struct PendingUploads {
    by_channel: HashMap<String, Vec<PendingUpload>>,
}

impl PendingUploads {
    /// The uploads waiting in `channel_id`'s composer.
    pub fn for_channel(&self, channel_id: &str) -> &[PendingUpload] {
        self.by_channel.get(channel_id).map_or(&[], Vec::as_slice)
    }

    /// Adds an upload that started for `channel_id`. Returns `false`, adding nothing, if the
    /// channel already has as many files as a message can attach.
    pub fn start(
        &mut self,
        channel_id: String,
        upload_id: UploadId,
        filename: String,
        size_bytes: u64,
    ) -> bool {
        let uploads = self.by_channel.entry(channel_id).or_default();
        if uploads.len() >= MAX_ATTACHMENTS_PER_MESSAGE {
            return false;
        }
        uploads.push(PendingUpload {
            upload_id,
            filename,
            size_bytes,
            state: UploadState::Uploading { sent_bytes: 0 },
        });
        true
    }

    fn find_mut(&mut self, upload_id: UploadId) -> Option<&mut PendingUpload> {
        self.by_channel
            .values_mut()
            .flatten()
            .find(|u| u.upload_id == upload_id)
    }

    /// Records the bytes sent of an upload still in progress.
    pub fn progress(&mut self, upload_id: UploadId, sent_bytes: u64) {
        if let Some(upload) = self.find_mut(upload_id)
            && let UploadState::Uploading { sent_bytes: sent } = &mut upload.state
        {
            *sent = sent_bytes;
        }
    }

    /// Records how an upload ended.
    pub fn finish(&mut self, upload_id: UploadId, result: Result<BlobHash, String>) {
        if let Some(upload) = self.find_mut(upload_id) {
            upload.state = match result {
                Ok(hash) => UploadState::Ready(hash),
                Err(error) => UploadState::Failed(error),
            };
        }
    }

    /// Removes an upload, returning it.
    pub fn remove(&mut self, upload_id: UploadId) -> Option<PendingUpload> {
        for uploads in self.by_channel.values_mut() {
            if let Some(index) = uploads.iter().position(|u| u.upload_id == upload_id) {
                return Some(uploads.remove(index));
            }
        }
        None
    }

    /// Whether any of `channel_id`'s uploads is still sending.
    pub fn any_in_progress(&self, channel_id: &str) -> bool {
        self.for_channel(channel_id)
            .iter()
            .any(|u| matches!(u.state, UploadState::Uploading { .. }))
    }

    /// The finished uploads of `channel_id`, to attach to a message.
    pub fn ready_attachments(&self, channel_id: &str) -> Vec<NewAttachment> {
        self.for_channel(channel_id)
            .iter()
            .filter_map(|u| match &u.state {
                UploadState::Ready(hash) => Some(NewAttachment {
                    blake3_hash: hash.to_string(),
                    filename: u.filename.clone(),
                }),
                _ => None,
            })
            .collect()
    }

    /// Clears `channel_id`'s composer once its message is sent.
    pub fn clear(&mut self, channel_id: &str) {
        self.by_channel.remove(channel_id);
    }

    /// Drops the uploads of channels `keep` rejects (deleted channels), returning those still
    /// sending so they can be cancelled.
    pub fn retain_channels(&mut self, keep: impl Fn(&str) -> bool) -> Vec<UploadId> {
        let mut dropped = Vec::new();
        self.by_channel.retain(|id, uploads| {
            if keep(id) {
                return true;
            }
            dropped.extend(
                uploads
                    .iter()
                    .filter(|u| matches!(u.state, UploadState::Uploading { .. }))
                    .map(|u| u.upload_id),
            );
            false
        });
        dropped
    }
}

/// Shortest time between redraws of an animation, whatever its frames ask for.
const MIN_ANIMATION_TICK: Duration = Duration::from_millis(20);
/// Most memory the frames of animations playing inline in chat take together. Past it, older
/// messages' animations keep only their first frame (the viewer still plays them).
const INLINE_ANIMATION_BUDGET: usize = 256 * 1024 * 1024;

/// A decoded image ready to draw: a still image, or an animation's frames.
#[derive(Debug, Clone)]
pub struct LoadedImage {
    /// Each frame with how long it shows. Never empty.
    frames: Vec<(image::Handle, Duration)>,
    /// One loop of the animation; zero for a still image.
    loop_duration: Duration,
    /// Size of one frame's pixels.
    frame_bytes: usize,
    /// When it loaded, which is when its animation starts.
    started: Instant,
}

impl LoadedImage {
    fn new(image: DecodedImage, now: Instant) -> Option<Self> {
        let frames: Vec<(image::Handle, Duration)> = image
            .frames
            .into_iter()
            .map(|frame| {
                let handle = image::Handle::from_rgba(image.width, image.height, frame.rgba);
                (handle, frame.delay)
            })
            .collect();
        if frames.is_empty() {
            return None;
        }
        let loop_duration = frames.iter().map(|(_, delay)| *delay).sum();
        Some(Self {
            frames,
            loop_duration,
            frame_bytes: image.width as usize * image.height as usize * 4,
            started: now,
        })
    }

    /// The first frame: the whole image if it is still.
    pub fn first(&self) -> &image::Handle {
        &self.frames[0].0
    }

    /// Whether it has frames to play.
    pub fn is_animated(&self) -> bool {
        !self.loop_duration.is_zero()
    }

    /// The frame showing at `now`, looping forever from when it loaded.
    pub fn frame_at(&self, now: Instant) -> &image::Handle {
        if !self.is_animated() {
            return self.first();
        }
        let elapsed = now.saturating_duration_since(self.started);
        let mut into_loop =
            Duration::from_nanos((elapsed.as_nanos() % self.loop_duration.as_nanos()) as u64);
        for (handle, delay) in &self.frames {
            if into_loop < *delay {
                return handle;
            }
            into_loop -= *delay;
        }
        self.first()
    }

    /// How often to redraw to play it: its shortest frame, within reason. `None` for a still
    /// image.
    fn tick_interval(&self) -> Option<Duration> {
        if !self.is_animated() {
            return None;
        }
        self.frames
            .iter()
            .map(|(_, delay)| *delay)
            .filter(|delay| !delay.is_zero())
            .min()
            .map(|delay| delay.max(MIN_ANIMATION_TICK))
    }

    /// Memory its frames take.
    fn bytes(&self) -> usize {
        self.frames.len() * self.frame_bytes
    }

    /// Drops every frame but the first, which then shows as a still image.
    fn freeze(&mut self) {
        self.frames.truncate(1);
        self.loop_duration = Duration::ZERO;
    }
}

/// A decoded image, or why there is none yet.
#[derive(Debug, Clone)]
pub enum ImageSlot {
    /// Asked the core for it.
    Loading,
    /// Ready to draw.
    Ready(LoadedImage),
    /// Could not be fetched or decoded.
    Failed,
}

/// Decoded images by blob: the thumbnails in the visible channel, the full image open in the
/// viewer, and members' avatars. Others are dropped to keep memory bounded, and so are the
/// frames of inline animations past [`INLINE_ANIMATION_BUDGET`].
#[derive(Debug)]
pub struct ImageCache {
    slots: HashMap<BlobHash, ImageSlot>,
    /// The thumbnails shown inline, newest message first: the order their animations get to
    /// play in.
    inline: Vec<BlobHash>,
    /// Most memory inline animations take together.
    inline_budget: usize,
}

impl Default for ImageCache {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            inline: Vec::new(),
            inline_budget: INLINE_ANIMATION_BUDGET,
        }
    }
}

impl ImageCache {
    /// The image `hash`, if it was asked for.
    pub fn get(&self, hash: &BlobHash) -> Option<&ImageSlot> {
        self.slots.get(hash)
    }

    /// Keeps only the images needed: thumbnails shown `inline` (newest message first) and
    /// `others` (the viewer's images and avatars). Returns those not asked for yet, now marked
    /// as loading.
    pub fn sync(&mut self, inline: Vec<BlobHash>, others: &[BlobHash]) -> Vec<BlobHash> {
        let mut seen = HashSet::new();
        self.inline = inline
            .into_iter()
            .filter(|hash| seen.insert(*hash))
            .collect();
        let needed: HashSet<BlobHash> = self.inline.iter().chain(others).copied().collect();
        self.slots.retain(|hash, _| needed.contains(hash));
        let mut missing: Vec<BlobHash> = needed
            .into_iter()
            .filter(|hash| !self.slots.contains_key(hash))
            .collect();
        missing.sort();
        for hash in &missing {
            self.slots.insert(*hash, ImageSlot::Loading);
        }
        self.limit_inline_animations();
        missing
    }

    /// Stores an image that loaded at `now`, unless it is no longer needed.
    pub fn loaded(&mut self, hash: BlobHash, result: Result<DecodedImage, String>, now: Instant) {
        if let Some(slot) = self.slots.get_mut(&hash) {
            *slot = match result.ok().and_then(|image| LoadedImage::new(image, now)) {
                Some(image) => ImageSlot::Ready(image),
                None => ImageSlot::Failed,
            };
            self.limit_inline_animations();
        }
    }

    /// How often to redraw to play the animations, if any is loaded.
    pub fn tick_interval(&self) -> Option<Duration> {
        self.slots
            .values()
            .filter_map(|slot| match slot {
                ImageSlot::Ready(image) => image.tick_interval(),
                _ => None,
            })
            .min()
    }

    /// Freezes inline animations, oldest message first, until those still playing fit the
    /// budget.
    fn limit_inline_animations(&mut self) {
        let mut playing = 0;
        for hash in &self.inline {
            if let Some(ImageSlot::Ready(image)) = self.slots.get_mut(hash)
                && image.is_animated()
            {
                if playing + image.bytes() <= self.inline_budget {
                    playing += image.bytes();
                } else {
                    image.freeze();
                }
            }
        }
    }
}

/// An attachment being saved, or saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveState {
    /// Downloading.
    Saving {
        /// Bytes received so far.
        received_bytes: u64,
    },
    /// Saved to this path.
    Saved(PathBuf),
    /// Saving failed.
    Failed(String),
}

/// An attachment shown inline as an image: its thumbnail blob and displayed size.
pub fn inline_image(attachment: &AttachmentInfo) -> Option<(BlobHash, u32, u32)> {
    if !attachment.mime_type.starts_with("image/") {
        return None;
    }
    let thumb = BlobHash::parse(attachment.thumb_hash.as_deref()?).ok()?;
    Some((thumb, attachment.width?, attachment.height?))
}

/// `width` × `height` scaled down to fit `max_width` × `max_height`, keeping its shape.
pub fn fit_within(width: u32, height: u32, max_width: f32, max_height: f32) -> (f32, f32) {
    let (width, height) = (width.max(1) as f32, height.max(1) as f32);
    let scale = (max_width / width).min(max_height / height).min(1.0);
    (width * scale, height * scale)
}

/// A byte count for people: `512 B`, `1.5 KB`, `20.0 MB`, `3.2 GB`.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `done` of `total` as a whole percentage.
pub fn percent(done: u64, total: u64) -> u64 {
    if total == 0 {
        return 100;
    }
    (done.min(total) * 100) / total
}

#[cfg(test)]
mod tests {
    use entmoot_client_core::ImageFrame;

    use super::*;

    fn hash(n: u8) -> BlobHash {
        BlobHash::from_bytes([n; 32])
    }

    fn still(width: u32, height: u32) -> DecodedImage {
        animation(width, height, &[0])
    }

    /// An animation whose frames show for `delays_ms`.
    fn animation(width: u32, height: u32, delays_ms: &[u64]) -> DecodedImage {
        DecodedImage {
            width,
            height,
            frames: delays_ms
                .iter()
                .map(|ms| ImageFrame {
                    rgba: vec![0u8; (width * height * 4) as usize].into(),
                    delay: Duration::from_millis(*ms),
                })
                .collect(),
        }
    }

    #[test]
    fn uploads_are_kept_per_channel_until_sent() {
        let mut uploads = PendingUploads::default();
        assert!(uploads.start("general".into(), 1, "a.txt".into(), 10));
        assert!(uploads.start("general".into(), 2, "b.png".into(), 20));
        assert!(uploads.start("memes".into(), 3, "c.gif".into(), 30));
        assert!(uploads.any_in_progress("general"));

        uploads.progress(1, 5);
        assert_eq!(
            uploads.for_channel("general")[0].state,
            UploadState::Uploading { sent_bytes: 5 }
        );
        uploads.finish(1, Ok(hash(1)));
        uploads.finish(2, Err("too large".into()));
        // A late progress report does not undo the result.
        uploads.progress(1, 7);
        assert!(!uploads.any_in_progress("general"));
        assert_eq!(
            uploads.ready_attachments("general"),
            vec![NewAttachment {
                blake3_hash: hash(1).to_string(),
                filename: "a.txt".into(),
            }]
        );

        assert_eq!(uploads.remove(2).unwrap().filename, "b.png");
        assert!(uploads.remove(2).is_none());
        uploads.clear("general");
        assert!(uploads.for_channel("general").is_empty());

        assert_eq!(uploads.retain_channels(|id| id != "memes"), vec![3]);
        assert!(uploads.for_channel("memes").is_empty());
    }

    #[test]
    fn a_channel_takes_at_most_ten_files() {
        let mut uploads = PendingUploads::default();
        for id in 0..MAX_ATTACHMENTS_PER_MESSAGE as u64 {
            assert!(uploads.start("general".into(), id, format!("{id}"), 1));
        }
        assert!(!uploads.start("general".into(), 99, "extra".into(), 1));
        assert_eq!(
            uploads.for_channel("general").len(),
            MAX_ATTACHMENTS_PER_MESSAGE
        );
    }

    #[test]
    fn only_needed_images_are_kept_and_each_is_asked_for_once() {
        let now = Instant::now();
        let mut cache = ImageCache::default();
        assert_eq!(
            cache.sync(vec![hash(2)], &[hash(1)]),
            vec![hash(1), hash(2)]
        );
        assert!(cache.sync(vec![hash(2)], &[hash(1)]).is_empty());

        let image = still(1, 1);
        cache.loaded(hash(1), Ok(image.clone()), now);
        cache.loaded(hash(2), Err("gone".into()), now);
        assert!(matches!(cache.get(&hash(1)), Some(ImageSlot::Ready(_))));
        assert!(matches!(cache.get(&hash(2)), Some(ImageSlot::Failed)));

        // Switching channels drops the others; an image arriving after that is not kept.
        assert_eq!(cache.sync(vec![hash(3)], &[]), vec![hash(3)]);
        assert!(cache.get(&hash(1)).is_none());
        cache.loaded(hash(1), Ok(image), now);
        assert!(cache.get(&hash(1)).is_none());
    }

    #[test]
    fn animations_loop_through_their_frames_from_when_they_loaded() {
        let loaded = Instant::now();
        let image = LoadedImage::new(animation(2, 2, &[50, 100, 30]), loaded).unwrap();
        assert!(image.is_animated());
        let frame = |ms| {
            let handle = image.frame_at(loaded + Duration::from_millis(ms));
            image.frames.iter().position(|(h, _)| h == handle).unwrap()
        };
        assert_eq!(
            [frame(0), frame(49), frame(50), frame(149), frame(150)],
            [0, 0, 1, 1, 2]
        );
        // The loop is 180 ms long.
        assert_eq!([frame(180), frame(235), frame(360 + 160)], [0, 1, 2]);
        // A clock from before it loaded shows the first frame.
        let earlier = image.frame_at(loaded - Duration::from_millis(40));
        assert_eq!(earlier, image.first());
        assert_eq!(image.tick_interval(), Some(Duration::from_millis(30)));
        let fast = LoadedImage::new(animation(2, 2, &[5, 100]), loaded).unwrap();
        assert_eq!(fast.tick_interval(), Some(MIN_ANIMATION_TICK));

        let image = LoadedImage::new(still(2, 2), loaded).unwrap();
        assert!(!image.is_animated());
        assert_eq!(image.tick_interval(), None);
        assert_eq!(
            image.frame_at(loaded + Duration::from_secs(5)),
            image.first()
        );

        // An image with no frames counts as failed.
        assert!(LoadedImage::new(animation(2, 2, &[]), loaded).is_none());
    }

    #[test]
    fn inline_animations_past_the_budget_show_their_first_frame() {
        let now = Instant::now();
        // Room for five 1×1 frames: one three-frame animation and one two-frame one.
        let mut cache = ImageCache {
            inline_budget: 5 * 4,
            ..ImageCache::default()
        };
        let playing = |cache: &ImageCache, n| matches!(cache.get(&hash(n)), Some(ImageSlot::Ready(image)) if image.is_animated());
        // Newest message first; the viewer's image is not inline and always plays.
        cache.sync(vec![hash(1), hash(2), hash(3), hash(1)], &[hash(9)]);
        cache.loaded(hash(3), Ok(animation(1, 1, &[50, 50, 50])), now);
        cache.loaded(hash(2), Ok(animation(1, 1, &[50, 50])), now);
        cache.loaded(hash(9), Ok(animation(1, 1, &[50; 10])), now);
        assert!(playing(&cache, 2) && playing(&cache, 3) && playing(&cache, 9));

        // The newest message's animation plays; the oldest's stops for good.
        cache.loaded(hash(1), Ok(animation(1, 1, &[20, 20])), now);
        assert!(playing(&cache, 1) && playing(&cache, 2) && playing(&cache, 9));
        assert!(!playing(&cache, 3));
        assert_eq!(cache.tick_interval(), Some(MIN_ANIMATION_TICK));
        cache.sync(vec![hash(2), hash(3)], &[]);
        assert!(!playing(&cache, 3));
        assert_eq!(cache.tick_interval(), Some(Duration::from_millis(50)));
        cache.sync(vec![], &[]);
        assert_eq!(cache.tick_interval(), None);
    }

    #[test]
    fn images_with_a_thumbnail_and_size_are_shown_inline() {
        let mut attachment = AttachmentInfo {
            mime_type: "image/png".into(),
            width: Some(1600),
            height: Some(900),
            thumb_hash: Some(hash(4).to_string()),
            ..AttachmentInfo::default()
        };
        assert_eq!(inline_image(&attachment), Some((hash(4), 1600, 900)));
        attachment.thumb_hash = None;
        assert_eq!(inline_image(&attachment), None);
        attachment.thumb_hash = Some(hash(4).to_string());
        attachment.mime_type = "application/pdf".into();
        assert_eq!(inline_image(&attachment), None);
    }

    #[test]
    fn sizes_fit_and_format_for_people() {
        assert_eq!(fit_within(1600, 900, 400.0, 300.0), (400.0, 225.0));
        assert_eq!(fit_within(300, 1200, 400.0, 300.0), (75.0, 300.0));
        assert_eq!(fit_within(40, 30, 400.0, 300.0), (40.0, 30.0));
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(20 * 1024 * 1024), "20.0 MB");
        assert_eq!(percent(50, 200), 25);
        assert_eq!(percent(0, 0), 100);
    }
}
