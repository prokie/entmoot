//! Content-addressed blob store: uploaded files kept as `<blobs dir>/<xx>/<blake3 hex>`, with a
//! per-file size limit and a disk quota over all of them.
//!
//! The files themselves are the record of what is stored; [`BlobStore::open`] sums their sizes.
//! A blob's modification time is when it was last stored or claimed (an upload of a blob already
//! stored), which is how the sweeper in [`crate::blob_gc`] tells abandoned uploads from new ones.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use entmoot_proto::blob::BlobHash;
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use tracing::{info, warn};

/// Name of the directory, inside the blob store, that uploads are written to before they are
/// verified and moved into place.
const TEMP_DIR_NAME: &str = "tmp";

/// How big uploads may get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobLimits {
    /// Largest single blob.
    pub max_file_bytes: u64,
    /// Total size of all blobs, including uploads in progress.
    pub quota_bytes: u64,
}

/// Why an upload was refused before any bytes were sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobRefusal {
    /// The upload declared no bytes.
    Empty,
    /// The upload is larger than [`BlobLimits::max_file_bytes`].
    TooLarge {
        /// The limit.
        max_bytes: u64,
    },
    /// The upload would take the store over [`BlobLimits::quota_bytes`].
    QuotaExceeded {
        /// Space left under the quota.
        free_bytes: u64,
    },
}

/// Bytes stored, and bytes promised to uploads in progress.
#[derive(Debug, Default)]
struct Usage {
    stored: u64,
    reserved: u64,
}

/// Quota space held for one upload; released when dropped unless the upload is committed.
#[derive(Debug)]
pub struct Reservation {
    usage: Arc<Mutex<Usage>>,
    bytes: u64,
}

impl Reservation {
    /// The reserved size.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Counts the reserved bytes as stored.
    fn commit(mut self) {
        let mut usage = lock(&self.usage);
        usage.reserved -= self.bytes;
        usage.stored += self.bytes;
        self.bytes = 0;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        lock(&self.usage).reserved -= self.bytes;
    }
}

fn lock(usage: &Mutex<Usage>) -> std::sync::MutexGuard<'_, Usage> {
    usage.lock().unwrap_or_else(|e| e.into_inner())
}

/// The server's uploaded files, by BLAKE3 hash.
#[derive(Debug)]
pub struct BlobStore {
    dir: PathBuf,
    temp_dir: PathBuf,
    limits: BlobLimits,
    usage: Arc<Mutex<Usage>>,
    /// Held while checking whether a blob exists and moving a new one into place, so two
    /// uploads of the same blob are counted once.
    commits: tokio::sync::Mutex<()>,
    /// Read-locked by whatever relies on a blob staying stored for a moment (claims, commits,
    /// attaching to a message); write-locked by the sweeper while it deletes blobs.
    sweep: RwLock<()>,
    next_temp_id: AtomicU64,
}

/// Keeps the sweeper from deleting blobs while held; see [`BlobStore::pin`].
pub type BlobPin<'a> = RwLockReadGuard<'a, ()>;

/// Lets its holder delete blobs; see [`BlobStore::lock_for_sweep`].
#[derive(Debug)]
pub struct SweepLock<'a> {
    _guard: RwLockWriteGuard<'a, ()>,
}

impl BlobStore {
    /// Opens the store in `dir`, creating it if needed, deleting uploads left unfinished by a
    /// previous run and adding up the size of the stored blobs.
    pub fn open(dir: &Path, limits: BlobLimits) -> io::Result<Self> {
        let temp_dir = dir.join(TEMP_DIR_NAME);
        if temp_dir.exists() {
            fs::remove_dir_all(&temp_dir)?;
        }
        fs::create_dir_all(&temp_dir)?;

        let (count, stored) = scan_blobs(dir)?;
        info!(
            dir = %dir.display(),
            blobs = count,
            stored_bytes = stored,
            quota_bytes = limits.quota_bytes,
            max_file_bytes = limits.max_file_bytes,
            "blob store opened"
        );
        if stored > limits.quota_bytes {
            warn!(
                stored_bytes = stored,
                quota_bytes = limits.quota_bytes,
                "stored blobs exceed the quota; uploads are refused until it is raised"
            );
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            temp_dir,
            limits,
            usage: Arc::new(Mutex::new(Usage {
                stored,
                reserved: 0,
            })),
            commits: tokio::sync::Mutex::new(()),
            sweep: RwLock::new(()),
            next_temp_id: AtomicU64::new(0),
        })
    }

    /// The store's limits.
    pub fn limits(&self) -> BlobLimits {
        self.limits
    }

    /// Bytes stored in blobs.
    pub fn stored_bytes(&self) -> u64 {
        lock(&self.usage).stored
    }

    /// Where the blob `hash` is (or would be) stored.
    pub fn path(&self, hash: &BlobHash) -> PathBuf {
        self.dir.join(hash.shard()).join(hash.to_string())
    }

    /// The size of the stored blob `hash`, or `None` if it is not stored.
    pub async fn size_of(&self, hash: &BlobHash) -> io::Result<Option<u64>> {
        match tokio::fs::metadata(self.path(hash)).await {
            Ok(meta) => Ok(Some(meta.len())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The size of the stored blob `hash`, or `None` if it is not stored. A stored blob counts
    /// as just uploaded, so the sweeper leaves it alone while the client attaches it.
    pub async fn claim(&self, hash: &BlobHash) -> io::Result<Option<u64>> {
        let _pin = self.pin().await;
        let path = self.path(hash);
        tokio::task::spawn_blocking(move || touch(&path))
            .await
            .map_err(io::Error::other)?
    }

    /// Keeps the sweeper from deleting any blob until the returned guard is dropped. Hold it
    /// from checking that a blob exists until a reference to it is saved.
    pub async fn pin(&self) -> BlobPin<'_> {
        self.sweep.read().await
    }

    /// Waits until no one holds a [`BlobPin`], then keeps new ones from being taken until the
    /// returned lock is dropped.
    pub async fn lock_for_sweep(&self) -> SweepLock<'_> {
        SweepLock {
            _guard: self.sweep.write().await,
        }
    }

    /// Every stored blob last stored or claimed at or before `cutoff`.
    pub async fn unused_since(&self, cutoff: SystemTime) -> io::Result<Vec<BlobHash>> {
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut unused = Vec::new();
            for_each_blob(&dir, |hash, meta| {
                if meta.modified()? <= cutoff {
                    unused.push(hash);
                }
                Ok(())
            })?;
            Ok(unused)
        })
        .await
        .map_err(io::Error::other)?
    }

    /// When the blob `hash` was last stored or claimed, or `None` if it is not stored.
    pub async fn last_used(&self, hash: &BlobHash) -> io::Result<Option<SystemTime>> {
        match tokio::fs::metadata(self.path(hash)).await {
            Ok(meta) => meta.modified().map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Deletes the blob `hash` and frees its quota space. Returns its size, or `None` if it was
    /// not stored.
    pub async fn remove(&self, _lock: &SweepLock<'_>, hash: &BlobHash) -> io::Result<Option<u64>> {
        let path = self.path(hash);
        let size = match tokio::fs::metadata(&path).await {
            Ok(meta) => meta.len(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        tokio::fs::remove_file(&path).await?;
        let mut usage = lock(&self.usage);
        usage.stored = usage.stored.saturating_sub(size);
        Ok(Some(size))
    }

    /// Holds quota space for an upload of `size` bytes.
    pub fn reserve(&self, size: u64) -> Result<Reservation, BlobRefusal> {
        if size == 0 {
            return Err(BlobRefusal::Empty);
        }
        if size > self.limits.max_file_bytes {
            return Err(BlobRefusal::TooLarge {
                max_bytes: self.limits.max_file_bytes,
            });
        }
        let mut usage = lock(&self.usage);
        let used = usage.stored + usage.reserved;
        let free_bytes = self.limits.quota_bytes.saturating_sub(used);
        if size > free_bytes {
            return Err(BlobRefusal::QuotaExceeded { free_bytes });
        }
        usage.reserved += size;
        Ok(Reservation {
            usage: Arc::clone(&self.usage),
            bytes: size,
        })
    }

    /// A fresh path in the store's temporary directory to write an upload to.
    pub fn temp_path(&self) -> PathBuf {
        let id = self.next_temp_id.fetch_add(1, Ordering::Relaxed);
        self.temp_dir.join(format!("{id}.part"))
    }

    /// Stores `data`, made by the server itself (such as a thumbnail), as a blob and returns its
    /// hash. Returns `Ok(None)` if the size limit or quota leaves no room for it.
    pub async fn store_bytes(&self, data: &[u8]) -> io::Result<Option<BlobHash>> {
        let hash = BlobHash::from_bytes(*blake3::hash(data).as_bytes());
        if self.claim(&hash).await?.is_some() {
            return Ok(Some(hash));
        }
        let Ok(reservation) = self.reserve(data.len() as u64) else {
            return Ok(None);
        };
        let temp = self.temp_path();
        if let Err(e) = tokio::fs::write(&temp, data).await {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(e);
        }
        self.commit(reservation, &hash, &temp).await?;
        Ok(Some(hash))
    }

    /// Moves a verified upload from `temp` into place as blob `hash` and counts its reserved
    /// space as stored. Returns `true` if the blob was already stored, in which case `temp` is
    /// deleted, the reservation released and the stored blob claimed.
    pub async fn commit(
        &self,
        reservation: Reservation,
        hash: &BlobHash,
        temp: &Path,
    ) -> io::Result<bool> {
        let _pin = self.pin().await;
        let _commit = self.commits.lock().await;
        let dest = self.path(hash);
        let claimed = {
            let dest = dest.clone();
            tokio::task::spawn_blocking(move || touch(&dest))
                .await
                .map_err(io::Error::other)??
        };
        if claimed.is_some() {
            let _ = tokio::fs::remove_file(temp).await;
            return Ok(true);
        }
        if let Some(shard) = dest.parent() {
            tokio::fs::create_dir_all(shard).await?;
        }
        tokio::fs::rename(temp, &dest).await?;
        reservation.commit();
        Ok(false)
    }
}

/// Sets the modification time of the file at `path` to now and returns its size, or `None` if
/// there is no such file.
fn touch(path: &Path) -> io::Result<Option<u64>> {
    let file = match fs::OpenOptions::new().write(true).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    file.set_modified(SystemTime::now())?;
    Ok(Some(file.metadata()?.len()))
}

/// Calls `f` with every blob in `dir` (`<xx>/<hash>` files) and its metadata.
fn for_each_blob(
    dir: &Path,
    mut f: impl FnMut(BlobHash, fs::Metadata) -> io::Result<()>,
) -> io::Result<()> {
    for shard in fs::read_dir(dir)? {
        let shard = shard?;
        if !shard.file_type()?.is_dir() || shard.file_name() == TEMP_DIR_NAME {
            continue;
        }
        for entry in fs::read_dir(shard.path())? {
            let entry = entry?;
            let Some(hash) = entry
                .file_name()
                .to_str()
                .and_then(|name| BlobHash::parse(name).ok())
            else {
                continue;
            };
            let meta = entry.metadata()?;
            if meta.is_file() {
                f(hash, meta)?;
            }
        }
    }
    Ok(())
}

/// Counts the blobs in `dir` and adds up their sizes.
fn scan_blobs(dir: &Path) -> io::Result<(u64, u64)> {
    let (mut count, mut bytes) = (0, 0);
    for_each_blob(dir, |_, meta| {
        count += 1;
        bytes += meta.len();
        Ok(())
    })?;
    Ok((count, bytes))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const LIMITS: BlobLimits = BlobLimits {
        max_file_bytes: 100,
        quota_bytes: 150,
    };

    fn hash_of(data: &[u8]) -> BlobHash {
        BlobHash::from_bytes(*blake3::hash(data).as_bytes())
    }

    async fn write_temp(store: &BlobStore, data: &[u8]) -> PathBuf {
        let temp = store.temp_path();
        tokio::fs::write(&temp, data).await.unwrap();
        temp
    }

    #[test]
    fn reservations_respect_the_size_limit_and_quota() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path(), LIMITS).unwrap();
        assert_eq!(store.reserve(0).unwrap_err(), BlobRefusal::Empty);
        assert_eq!(
            store.reserve(101).unwrap_err(),
            BlobRefusal::TooLarge { max_bytes: 100 }
        );

        let first = store.reserve(100).unwrap();
        // Uploads in progress count against the quota.
        assert_eq!(
            store.reserve(60).unwrap_err(),
            BlobRefusal::QuotaExceeded { free_bytes: 50 }
        );
        drop(first);
        assert_eq!(store.reserve(100).unwrap().bytes(), 100);
    }

    #[tokio::test]
    async fn duplicate_uploads_are_stored_and_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path(), LIMITS).unwrap();
        let data = b"hello blobs";
        let hash = hash_of(data);

        let (a, b) = (store.reserve(11).unwrap(), store.reserve(11).unwrap());
        let (temp_a, temp_b) = (
            write_temp(&store, data).await,
            write_temp(&store, data).await,
        );
        assert!(!store.commit(a, &hash, &temp_a).await.unwrap());
        assert!(store.commit(b, &hash, &temp_b).await.unwrap());
        assert!(!temp_b.exists());
        assert_eq!(store.stored_bytes(), 11);
        assert_eq!(store.size_of(&hash).await.unwrap(), Some(11));
        assert_eq!(std::fs::read(store.path(&hash)).unwrap(), data);
        // Only the stored copy takes quota: 139 of 150 bytes are free.
        let _held = store.reserve(100).unwrap();
        assert_eq!(
            store.reserve(40).unwrap_err(),
            BlobRefusal::QuotaExceeded { free_bytes: 39 }
        );
    }

    #[tokio::test]
    async fn server_made_blobs_are_stored_once_within_the_quota() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path(), LIMITS).unwrap();
        let hash = store.store_bytes(&[1; 60]).await.unwrap().unwrap();
        assert_eq!(hash, hash_of(&[1; 60]));
        assert_eq!(store.store_bytes(&[1; 60]).await.unwrap(), Some(hash));
        assert_eq!(store.stored_bytes(), 60);
        // Only 90 of the 150 quota bytes are left.
        assert_eq!(store.store_bytes(&[2; 100]).await.unwrap(), None);
        assert_eq!(store.stored_bytes(), 60);
    }

    /// Makes the blob `hash` look last used `age` ago.
    fn age(store: &BlobStore, hash: &BlobHash, age: Duration) {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(store.path(hash))
            .unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    #[tokio::test]
    async fn claims_and_duplicate_uploads_renew_old_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path(), LIMITS).unwrap();
        let hour_ago = SystemTime::now() - Duration::from_secs(3600);
        let a = store.store_bytes(b"first").await.unwrap().unwrap();
        let b = store.store_bytes(b"second").await.unwrap().unwrap();
        assert!(store.unused_since(hour_ago).await.unwrap().is_empty());

        let day = Duration::from_secs(24 * 3600);
        age(&store, &a, day);
        age(&store, &b, day);
        let mut unused = store.unused_since(hour_ago).await.unwrap();
        unused.sort();
        let mut both = vec![a, b];
        both.sort();
        assert_eq!(unused, both);

        assert_eq!(store.claim(&a).await.unwrap(), Some(5));
        let reservation = store.reserve(6).unwrap();
        let temp = write_temp(&store, b"second").await;
        assert!(store.commit(reservation, &b, &temp).await.unwrap());
        assert!(store.unused_since(hour_ago).await.unwrap().is_empty());
        assert_eq!(store.claim(&hash_of(b"never stored")).await.unwrap(), None);
    }

    #[tokio::test]
    async fn removing_a_blob_frees_its_quota() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path(), LIMITS).unwrap();
        let hash = store.store_bytes(&[3; 100]).await.unwrap().unwrap();
        assert!(store.reserve(60).is_err());

        let lock = store.lock_for_sweep().await;
        assert_eq!(store.remove(&lock, &hash).await.unwrap(), Some(100));
        assert_eq!(store.remove(&lock, &hash).await.unwrap(), None);
        drop(lock);
        assert_eq!(store.stored_bytes(), 0);
        assert_eq!(store.size_of(&hash).await.unwrap(), None);
        assert_eq!(store.last_used(&hash).await.unwrap(), None);
        assert!(store.reserve(100).is_ok());
    }

    #[tokio::test]
    async fn reopening_counts_stored_blobs_and_clears_unfinished_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::open(dir.path(), LIMITS).unwrap();
        let data = [7u8; 40];
        let hash = hash_of(&data);
        let reservation = store.reserve(40).unwrap();
        let temp = write_temp(&store, &data).await;
        store.commit(reservation, &hash, &temp).await.unwrap();
        let unfinished = write_temp(&store, b"partial").await;
        std::fs::write(dir.path().join(hash.shard()).join("not-a-blob"), b"x").unwrap();
        drop(store);

        let store = BlobStore::open(dir.path(), LIMITS).unwrap();
        assert_eq!(store.stored_bytes(), 40);
        assert!(!unfinished.exists());
        assert_eq!(store.size_of(&hash).await.unwrap(), Some(40));
        assert_eq!(store.size_of(&hash_of(b"other")).await.unwrap(), None);
    }
}
