//! Deletes blobs that nothing uses: uploads no message ended up attaching, files of deleted
//! messages and channels, and the thumbnails of images deleted with them.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use entmoot_proto::blob::BlobHash;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;
use tracing::{debug, info, warn};

use crate::blobs::BlobStore;
use crate::db::Database;
use crate::session::ServerState;

/// How often the server looks for blobs to delete.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How long a blob nothing uses is kept after it was last stored or claimed, so a client has
/// time to send the message that attaches it.
pub const UNREFERENCED_GRACE: Duration = Duration::from_secs(24 * 60 * 60);

/// What one sweep deleted.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SweepReport {
    /// Blobs deleted.
    pub deleted: u64,
    /// Their total size.
    pub freed_bytes: u64,
}

/// Sweeps now and then every [`SWEEP_INTERVAL`] until aborted.
pub(crate) fn spawn_blob_sweeper(state: Arc<ServerState>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(e) =
                sweep_unreferenced_blobs(&state.blobs, &state.db, UNREFERENCED_GRACE).await
            {
                warn!(error = %e, "blob sweep failed");
            }
        }
    })
}

/// Deletes every blob that was last stored or claimed more than `grace` ago and that no
/// message, avatar or remaining image (as its thumbnail) refers to.
pub async fn sweep_unreferenced_blobs(
    blobs: &BlobStore,
    db: &Database,
    grace: Duration,
) -> anyhow::Result<SweepReport> {
    let cutoff = SystemTime::now()
        .checked_sub(grace)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let candidates = blobs.unused_since(cutoff).await?;
    if candidates.is_empty() {
        debug!("blob sweep found nothing to delete");
        return Ok(SweepReport::default());
    }

    // Nothing can claim or attach a blob from here on, so what is unreferenced stays so.
    let lock = blobs.lock_for_sweep().await;
    let referenced = parse_hashes(db.referenced_blob_hashes().await?);
    let mut unused = HashSet::new();
    for hash in candidates {
        if referenced.contains(&hash) {
            continue;
        }
        // Skip blobs claimed (or gone) since they were listed.
        if blobs
            .last_used(&hash)
            .await?
            .is_some_and(|last_used| last_used <= cutoff)
        {
            unused.insert(hash);
        }
    }
    let image_thumbnails: Vec<(BlobHash, BlobHash)> = db
        .image_thumbnails()
        .await?
        .into_iter()
        .filter_map(|(image, thumb)| {
            Some((BlobHash::parse(&image).ok()?, BlobHash::parse(&thumb).ok()?))
        })
        .collect();
    let doomed = spare_kept_thumbnails(unused, &image_thumbnails);
    if doomed.is_empty() {
        debug!("blob sweep found nothing to delete");
        return Ok(SweepReport::default());
    }

    // Image records go first: if deleting a file then fails, it is an unreferenced blob that the
    // next sweep retries, not a record of a missing file.
    let doomed_hex: Vec<String> = doomed.iter().map(ToString::to_string).collect();
    db.forget_blob_images(&doomed_hex).await?;
    let mut report = SweepReport::default();
    for hash in &doomed {
        match blobs.remove(&lock, hash).await {
            Ok(Some(size)) => {
                debug!(%hash, size, "deleted unreferenced blob");
                report.deleted += 1;
                report.freed_bytes += size;
            }
            Ok(None) => {}
            Err(e) => warn!(%hash, error = %e, "failed to delete unreferenced blob"),
        }
    }
    drop(lock);
    info!(
        deleted = report.deleted,
        freed_bytes = report.freed_bytes,
        stored_bytes = blobs.stored_bytes(),
        "deleted unreferenced blobs"
    );
    Ok(report)
}

/// Parses hashes read from the database, skipping any that are malformed.
fn parse_hashes(hex: HashSet<String>) -> HashSet<BlobHash> {
    hex.iter().filter_map(|h| BlobHash::parse(h).ok()).collect()
}

/// Of the `unused` blobs, those to delete: all but the thumbnails of images that are kept.
/// Deleting an image frees its thumbnail in the same sweep.
fn spare_kept_thumbnails(
    mut unused: HashSet<BlobHash>,
    image_thumbnails: &[(BlobHash, BlobHash)],
) -> HashSet<BlobHash> {
    loop {
        let kept_thumbnails: HashSet<BlobHash> = image_thumbnails
            .iter()
            .filter(|(image, _)| !unused.contains(image))
            .map(|(_, thumbnail)| *thumbnail)
            .collect();
        let before = unused.len();
        unused.retain(|hash| !kept_thumbnails.contains(hash));
        if unused.len() == before {
            return unused;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hash(n: u8) -> BlobHash {
        BlobHash::from_bytes([n; 32])
    }

    #[test]
    fn thumbnails_of_kept_images_are_spared() {
        let (image, thumb) = (hash(1), hash(2));
        let (gone_image, gone_thumb) = (hash(3), hash(4));
        // A thumbnail whose image is itself the thumbnail of a kept image.
        let (kept, kept_thumb, kept_thumb_thumb) = (hash(5), hash(6), hash(7));
        let other = hash(8);
        let image_thumbnails = [
            (image, thumb),
            (gone_image, gone_thumb),
            (kept, kept_thumb),
            (kept_thumb, kept_thumb_thumb),
        ];
        let unused = HashSet::from([
            thumb,
            gone_image,
            gone_thumb,
            kept_thumb,
            kept_thumb_thumb,
            other,
        ]);
        assert_eq!(
            spare_kept_thumbnails(unused, &image_thumbnails),
            HashSet::from([gone_image, gone_thumb, other])
        );
    }
}
