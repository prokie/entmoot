//! Blob uploads and downloads, one bidirectional QUIC stream each, at the lowest send priority.
//! Downloads also take only the egress budget that voice and video leave over.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use entmoot_net::framing::{MAX_HANDSHAKE_FRAME_BYTES, read_proto_with_limit, write_proto};
use entmoot_net::transport::{BLOB_CHUNK_BYTES, BLOB_STREAM_PRIORITY};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{
    BlobDownloadStart, BlobStored, BlobStreamRequest, BlobStreamResponse, BlobUploadReady,
    DownloadBlobRequest, ErrorResponse, UploadBlobRequest, blob_stream_request,
    blob_stream_response,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;
use tracing::{debug, info, warn};

use crate::attachments::inspect_upload;
use crate::blobs::BlobRefusal;
use crate::session::ServerState;

/// How long a new stream gets to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a transfer may make no progress before it is dropped, so a stalled peer cannot hold
/// quota space or a stream slot.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Why a transfer ended early.
enum TransferError {
    /// Refused; the client is told why.
    Refused { code: &'static str, message: String },
    /// The stream broke, stalled or the disk failed mid-transfer; nothing more is sent.
    Aborted(String),
}

fn refused(code: &'static str, message: impl Into<String>) -> TransferError {
    TransferError::Refused {
        code,
        message: message.into(),
    }
}

fn internal(e: std::io::Error) -> TransferError {
    warn!(error = %e, "blob store I/O failed");
    refused("INTERNAL", "the server could not access its blob store")
}

/// Accepts the blob streams an authenticated client opens and serves each in its own task. Runs
/// until the connection closes.
pub(crate) async fn run_blob_streams(
    conn: quinn::Connection,
    state: Arc<ServerState>,
    user_id: String,
) {
    while let Ok((send, recv)) = conn.accept_bi().await {
        let state = Arc::clone(&state);
        let user_id = user_id.clone();
        tokio::spawn(async move {
            handle_blob_stream(send, recv, &state, &user_id).await;
        });
    }
}

async fn handle_blob_stream(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    state: &ServerState,
    user_id: &str,
) {
    let request = match timeout(
        REQUEST_TIMEOUT,
        read_proto_with_limit::<BlobStreamRequest>(&mut recv, MAX_HANDSHAKE_FRAME_BYTES),
    )
    .await
    {
        Ok(Ok(request)) => request,
        Ok(Err(e)) => {
            debug!(%user_id, error = %e, "unreadable blob stream request");
            return;
        }
        Err(_) => {
            debug!(%user_id, "blob stream sent no request in time");
            return;
        }
    };
    let _ = send.set_priority(BLOB_STREAM_PRIORITY);

    let result = match request.request {
        Some(blob_stream_request::Request::Upload(req)) => {
            receive_upload(&mut send, &mut recv, state, user_id, req).await
        }
        Some(blob_stream_request::Request::Download(req)) => {
            send_download(&mut send, state, user_id, req).await
        }
        None => Err(refused("INVALID_ARGUMENT", "empty blob stream request")),
    };
    match result {
        Ok(()) => {}
        Err(TransferError::Refused { code, message }) => {
            // Tell an uploader still sending to stop.
            let _ = recv.stop(0u32.into());
            let error = blob_stream_response::Result::Error(ErrorResponse {
                code: code.to_string(),
                message,
            });
            let _ = respond(&mut send, error).await;
        }
        Err(TransferError::Aborted(reason)) => {
            debug!(%user_id, %reason, "blob transfer aborted");
            let _ = send.reset(0u32.into());
            return;
        }
    }
    let _ = send.finish();
}

async fn respond(
    send: &mut quinn::SendStream,
    result: blob_stream_response::Result,
) -> Result<(), TransferError> {
    let response = BlobStreamResponse {
        result: Some(result),
    };
    match timeout(IDLE_TIMEOUT, write_proto(send, &response)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(TransferError::Aborted(format!("response not sent: {e}"))),
        Err(_) => Err(TransferError::Aborted("response not read in time".into())),
    }
}

fn parse_hash(user_id: &str, hex: &str) -> Result<BlobHash, TransferError> {
    BlobHash::parse(hex).map_err(|e| {
        debug!(%user_id, hash = %hex, "rejected malformed blob hash");
        refused("INVALID_ARGUMENT", e.to_string())
    })
}

async fn receive_upload(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    state: &ServerState,
    user_id: &str,
    req: UploadBlobRequest,
) -> Result<(), TransferError> {
    let hash = parse_hash(user_id, &req.blake3_hash)?;
    let stored = |size_bytes, already_stored| {
        blob_stream_response::Result::Stored(BlobStored {
            blake3_hash: hash.to_string(),
            size_bytes,
            already_stored,
        })
    };

    if let Some(size) = state.blobs.claim(&hash).await.map_err(internal)? {
        debug!(%user_id, %hash, size, "upload skipped; blob already stored");
        // Blobs stored before images were inspected get their thumbnail now.
        inspect_upload(&state.blobs, &state.db, &hash).await;
        return respond(send, stored(size, true)).await;
    }

    let reservation = state.blobs.reserve(req.size_bytes).map_err(|refusal| {
        let (code, message) = match refusal {
            BlobRefusal::Empty => (
                "INVALID_ARGUMENT",
                "empty uploads are not stored".to_string(),
            ),
            BlobRefusal::TooLarge { max_bytes } => (
                "TOO_LARGE",
                format!("files can be at most {max_bytes} bytes"),
            ),
            BlobRefusal::QuotaExceeded { free_bytes } => (
                "QUOTA_EXCEEDED",
                format!("the server has room for {free_bytes} more bytes of files"),
            ),
        };
        if code != "INVALID_ARGUMENT" {
            warn!(%user_id, %hash, size = req.size_bytes, ?refusal, "refused blob upload");
        }
        refused(code, message)
    })?;
    respond(
        send,
        blob_stream_response::Result::UploadReady(BlobUploadReady {}),
    )
    .await?;

    let temp = state.blobs.temp_path();
    if let Err(e) = receive_to_file(recv, &temp, req.size_bytes, &hash).await {
        let _ = tokio::fs::remove_file(&temp).await;
        if let TransferError::Refused { code, message } = &e {
            debug!(%user_id, %hash, code, %message, "rejected blob upload");
        }
        return Err(e);
    }
    let size = reservation.bytes();
    let already_stored = match state.blobs.commit(reservation, &hash, &temp).await {
        Ok(already_stored) => already_stored,
        Err(e) => {
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(internal(e));
        }
    };
    if already_stored {
        debug!(%user_id, %hash, size, "another upload stored the same blob first");
    } else {
        info!(%user_id, %hash, size, "stored blob");
    }
    // Images get their size and thumbnail recorded before the uploader is told the blob is
    // stored, so a message attaching it right after finds them.
    inspect_upload(&state.blobs, &state.db, &hash).await;
    respond(send, stored(size, already_stored)).await
}

/// Writes exactly `size` bytes from `recv` to `path`, checking they hash to `hash`.
async fn receive_to_file(
    recv: &mut quinn::RecvStream,
    path: &Path,
    size: u64,
    hash: &BlobHash,
) -> Result<(), TransferError> {
    let mut file = tokio::fs::File::create(path).await.map_err(internal)?;
    let mut hasher = blake3::Hasher::new();
    let mut received = 0u64;
    loop {
        let chunk = match timeout(IDLE_TIMEOUT, recv.read_chunk(BLOB_CHUNK_BYTES, true)).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => return Err(TransferError::Aborted(format!("upload broke off: {e}"))),
            Err(_) => return Err(TransferError::Aborted("upload stalled".into())),
        };
        received += chunk.bytes.len() as u64;
        if received > size {
            return Err(refused(
                "SIZE_MISMATCH",
                format!("more than the declared {size} bytes were sent"),
            ));
        }
        hasher.update(&chunk.bytes);
        file.write_all(&chunk.bytes).await.map_err(internal)?;
    }
    if received != size {
        return Err(refused(
            "SIZE_MISMATCH",
            format!("{received} of the declared {size} bytes were sent"),
        ));
    }
    if BlobHash::from_bytes(*hasher.finalize().as_bytes()) != *hash {
        return Err(refused(
            "HASH_MISMATCH",
            "the uploaded bytes do not match the declared hash",
        ));
    }
    file.sync_all().await.map_err(internal)
}

async fn send_download(
    send: &mut quinn::SendStream,
    state: &ServerState,
    user_id: &str,
    req: DownloadBlobRequest,
) -> Result<(), TransferError> {
    let hash = parse_hash(user_id, &req.blake3_hash)?;
    let mut file = match tokio::fs::File::open(state.blobs.path(&hash)).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(refused("NOT_FOUND", "no such blob"));
        }
        Err(e) => return Err(internal(e)),
    };
    let size = file.metadata().await.map_err(internal)?.len();
    respond(
        send,
        blob_stream_response::Result::DownloadStart(BlobDownloadStart { size_bytes: size }),
    )
    .await?;

    let mut buf = vec![0u8; BLOB_CHUNK_BYTES];
    let mut sent = 0u64;
    while sent < size {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|e| TransferError::Aborted(format!("blob read failed: {e}")))?;
        if n == 0 {
            return Err(TransferError::Aborted("blob shorter than its size".into()));
        }
        state.egress.spend_spare(n).await;
        match timeout(IDLE_TIMEOUT, send.write_all(&buf[..n])).await {
            Ok(Ok(())) => sent += n as u64,
            Ok(Err(e)) => return Err(TransferError::Aborted(format!("download broke off: {e}"))),
            Err(_) => return Err(TransferError::Aborted("download stalled".into())),
        }
    }
    debug!(%user_id, %hash, size, "sent blob");
    Ok(())
}
