//! Blob uploads and downloads: each transfer runs on its own bidirectional QUIC stream at the
//! lowest send priority, so it never delays voice, control messages or video.

use std::io::{self, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use entmoot_net::framing::{read_proto, write_proto};
use entmoot_net::transport::{BLOB_CHUNK_BYTES, BLOB_STREAM_PRIORITY};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{
    BlobStreamRequest, BlobStreamResponse, DownloadBlobRequest, UploadBlobRequest,
    blob_stream_request, blob_stream_response,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;
use tracing::debug;

use crate::client::ClientError;

/// How long the server gets to answer a request. Servers that predate blob streams never
/// answer.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the server gets to confirm an upload once all bytes are sent (it verifies and syncs
/// the file to disk first).
const STORED_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a download may make no progress before it is given up.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How an upload ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlobUploadOutcome {
    /// The bytes were sent and stored.
    Stored,
    /// The server already had the blob, so nothing was sent.
    AlreadyStored,
}

/// A file uploaded with [`upload_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadedBlob {
    /// Its BLAKE3 hash, naming the blob on the server.
    pub hash: BlobHash,
    /// Its size in bytes.
    pub size: u64,
    /// Whether the bytes had to be sent.
    pub outcome: BlobUploadOutcome,
}

fn blob_result_name(result: &blob_stream_response::Result) -> &'static str {
    match result {
        blob_stream_response::Result::UploadReady(_) => "BlobUploadReady",
        blob_stream_response::Result::Stored(_) => "BlobStored",
        blob_stream_response::Result::DownloadStart(_) => "BlobDownloadStart",
        blob_stream_response::Result::Error(_) => "Error",
    }
}

/// Cloneable handle for blob transfers on a session's QUIC connection. Transfers can run
/// concurrently; past the server's limit, new ones wait for a free stream.
#[derive(Clone)]
pub struct BlobTransport {
    connection: quinn::Connection,
}

impl BlobTransport {
    pub(crate) fn new(connection: quinn::Connection) -> Self {
        Self { connection }
    }

    /// Opens a blob stream and sends `request` on it.
    async fn open(
        &self,
        request: blob_stream_request::Request,
    ) -> Result<(quinn::SendStream, quinn::RecvStream), ClientError> {
        let (mut send, recv) = self.connection.open_bi().await?;
        let _ = send.set_priority(BLOB_STREAM_PRIORITY);
        write_proto(
            &mut send,
            &BlobStreamRequest {
                request: Some(request),
            },
        )
        .await?;
        Ok((send, recv))
    }

    /// Reads the server's next answer, turning a refusal into [`ClientError::ServerRejected`].
    async fn read_response(
        recv: &mut quinn::RecvStream,
        wait: Duration,
    ) -> Result<blob_stream_response::Result, ClientError> {
        let response: BlobStreamResponse = timeout(wait, read_proto(recv))
            .await
            .map_err(|_| ClientError::Timeout("the server's blob stream response"))??;
        match response.result {
            Some(blob_stream_response::Result::Error(e)) => Err(ClientError::ServerRejected {
                code: e.code,
                message: e.message,
            }),
            Some(result) => Ok(result),
            None => Err(ClientError::UnexpectedResponse(
                "empty BlobStreamResponse".into(),
            )),
        }
    }

    /// Uploads `size` bytes from `reader` as blob `hash`. Unless the server already has the
    /// blob, `on_progress` is called with the bytes sent so far after each chunk.
    pub async fn upload(
        &self,
        hash: BlobHash,
        size: u64,
        mut reader: impl AsyncRead + Unpin,
        mut on_progress: impl FnMut(u64),
    ) -> Result<BlobUploadOutcome, ClientError> {
        let request = blob_stream_request::Request::Upload(UploadBlobRequest {
            blake3_hash: hash.to_string(),
            size_bytes: size,
        });
        let (mut send, mut recv) = self.open(request).await?;
        match Self::read_response(&mut recv, RESPONSE_TIMEOUT).await? {
            blob_stream_response::Result::Stored(_) => {
                let _ = send.finish();
                return Ok(BlobUploadOutcome::AlreadyStored);
            }
            blob_stream_response::Result::UploadReady(_) => {}
            other => {
                let _ = send.reset(0u32.into());
                return Err(ClientError::UnexpectedResponse(format!(
                    "expected BlobUploadReady, got {}",
                    blob_result_name(&other)
                )));
            }
        }

        let buf_len = size.min(BLOB_CHUNK_BYTES as u64).max(1) as usize;
        let mut buf = vec![0u8; buf_len];
        let mut sent = 0u64;
        while sent < size {
            let want = (size - sent).min(buf.len() as u64) as usize;
            let n = match reader.read(&mut buf[..want]).await {
                Ok(n) => n,
                Err(e) => {
                    let _ = send.reset(0u32.into());
                    return Err(e.into());
                }
            };
            if n == 0 {
                let _ = send.reset(0u32.into());
                return Err(ClientError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the file is shorter than its announced size",
                )));
            }
            match timeout(IDLE_TIMEOUT, send.write_all(&buf[..n])).await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    // A server that refuses mid-upload stops the stream and says why.
                    return Err(
                        match Self::read_response(&mut recv, RESPONSE_TIMEOUT).await {
                            Err(rejected @ ClientError::ServerRejected { .. }) => rejected,
                            _ => e.into(),
                        },
                    );
                }
                Err(_) => {
                    let _ = send.reset(0u32.into());
                    return Err(ClientError::Timeout("blob upload write"));
                }
            }
            sent += n as u64;
            on_progress(sent);
        }
        send.finish()?;

        match Self::read_response(&mut recv, STORED_TIMEOUT).await? {
            blob_stream_response::Result::Stored(stored) if stored.already_stored => {
                Ok(BlobUploadOutcome::AlreadyStored)
            }
            blob_stream_response::Result::Stored(_) => Ok(BlobUploadOutcome::Stored),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected BlobStored, got {}",
                blob_result_name(&other)
            ))),
        }
    }

    /// Downloads blob `hash` into `writer`, checking its size and hash, and returns its size.
    /// `on_progress` is called with the bytes received so far after each chunk.
    ///
    /// On an error, `writer` may hold part of the blob, or bytes that do not match it.
    pub async fn download(
        &self,
        hash: BlobHash,
        mut writer: impl AsyncWrite + Unpin,
        mut on_progress: impl FnMut(u64),
    ) -> Result<u64, ClientError> {
        let request = blob_stream_request::Request::Download(DownloadBlobRequest {
            blake3_hash: hash.to_string(),
        });
        let (mut send, mut recv) = self.open(request).await?;
        let _ = send.finish();
        let size = match Self::read_response(&mut recv, RESPONSE_TIMEOUT).await? {
            blob_stream_response::Result::DownloadStart(start) => start.size_bytes,
            other => {
                return Err(ClientError::UnexpectedResponse(format!(
                    "expected BlobDownloadStart, got {}",
                    blob_result_name(&other)
                )));
            }
        };

        let mut hasher = blake3::Hasher::new();
        let mut received = 0u64;
        loop {
            let chunk = match timeout(IDLE_TIMEOUT, recv.read_chunk(BLOB_CHUNK_BYTES, true)).await {
                Ok(chunk) => chunk?,
                Err(_) => return Err(ClientError::Timeout("more blob bytes")),
            };
            let Some(chunk) = chunk else {
                break;
            };
            received += chunk.bytes.len() as u64;
            if received > size {
                break;
            }
            hasher.update(&chunk.bytes);
            writer.write_all(&chunk.bytes).await?;
            on_progress(received);
        }
        if received != size {
            return Err(ClientError::BlobSizeMismatch {
                expected: size,
                received,
            });
        }
        if BlobHash::from_bytes(*hasher.finalize().as_bytes()) != hash {
            return Err(ClientError::BlobHashMismatch);
        }
        writer.flush().await?;
        Ok(size)
    }
}

/// Hashes a file with BLAKE3 on a blocking thread and returns its hash and size.
pub async fn hash_file(path: &Path) -> io::Result<(BlobHash, u64)> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(std::fs::File::open(&path)?)?;
        Ok((
            BlobHash::from_bytes(*hasher.finalize().as_bytes()),
            hasher.count(),
        ))
    })
    .await
    .map_err(io::Error::other)?
}

/// Hashes the file at `path` and uploads it. `on_progress` is called with the bytes sent so far.
pub async fn upload_file(
    transport: &BlobTransport,
    path: &Path,
    on_progress: impl FnMut(u64),
) -> Result<UploadedBlob, ClientError> {
    let owned_path = path.to_path_buf();
    let (file, hash, size) = tokio::task::spawn_blocking(move || -> io::Result<_> {
        let mut file = std::fs::File::open(&owned_path)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(&mut file)?;
        file.seek(SeekFrom::Start(0))?;
        Ok((
            file,
            BlobHash::from_bytes(*hasher.finalize().as_bytes()),
            hasher.count(),
        ))
    })
    .await
    .map_err(io::Error::other)??;
    let file = tokio::fs::File::from_std(file);
    let outcome = transport.upload(hash, size, file, on_progress).await?;
    debug!(%hash, size, ?outcome, path = %path.display(), "uploaded file");
    Ok(UploadedBlob {
        hash,
        size,
        outcome,
    })
}

/// Deletes a temporary download file on drop unless disarmed after a successful rename.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Downloads blob `hash` to `dest`, replacing any file there, and returns its size. The bytes
/// go to a temporary file next to `dest` that is renamed only once verified, so a failed or
/// interrupted download leaves nothing behind. `on_progress` is called with the bytes received so
/// far.
pub async fn download_file(
    transport: &BlobTransport,
    hash: BlobHash,
    dest: &Path,
    on_progress: impl FnMut(u64),
) -> Result<u64, ClientError> {
    let temp = partial_download_path(dest, &hash);
    // Declared before `file` so `file` is dropped and its OS handle closed before `guard`
    // deletes `temp` if this future is cancelled or fails.
    let mut guard = TempFileGuard::new(temp.clone());
    let mut file = tokio::fs::File::create(&temp).await?;
    let size = transport.download(hash, &mut file, on_progress).await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&temp, dest).await?;
    guard.disarm();
    Ok(size)
}

static NEXT_PART_ID: AtomicU64 = AtomicU64::new(1);

/// Where [`download_file`] writes `hash` before moving it to `dest`.
fn partial_download_path(dest: &Path, hash: &BlobHash) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let short_hash: String = hash.to_string().chars().take(16).collect();
    let pid = std::process::id();
    let seq = NEXT_PART_ID.fetch_add(1, Ordering::Relaxed);
    dest.with_file_name(format!(".{name}.{short_hash}.{pid}.{seq}.part"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_download_paths_are_unique_for_concurrent_downloads() {
        let dest = Path::new("/tmp/cache/blob.bin");
        let hash = BlobHash::from_bytes([0xab; 32]);
        let first = partial_download_path(dest, &hash);
        let second = partial_download_path(dest, &hash);
        assert_ne!(first, second);
        assert_eq!(first.parent(), dest.parent());
        assert_eq!(second.parent(), dest.parent());
    }

    #[test]
    fn temp_file_guard_removes_file_unless_disarmed() {
        let dir = tempfile::tempdir().unwrap();
        let armed_path = dir.path().join("armed.part");
        let disarmed_path = dir.path().join("disarmed.part");
        std::fs::write(&armed_path, b"partial").unwrap();
        std::fs::write(&disarmed_path, b"complete").unwrap();

        {
            let _armed = TempFileGuard::new(armed_path.clone());
            let mut disarmed = TempFileGuard::new(disarmed_path.clone());
            disarmed.disarm();
        }

        assert!(!armed_path.exists());
        assert!(disarmed_path.exists());
    }
}
