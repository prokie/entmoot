//! Video GOP relay between a peer's QUIC uni-streams and the SFU: ingress of published GOPs
//! and per-GOP egress streams to viewers.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use entmoot_proto::media::{VideoFrameHeader, VideoGopHeader};
use entmoot_sfu::{SfuRegistry, ViewerVideoMessage};
use tokio::sync::{Semaphore, mpsc, watch};
use tracing::{debug, warn};

const VIDEO_GOP_HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_INCOMING_VIDEO_STREAMS: usize = 16;
const VIDEO_INITIAL_ALLOC_BYTES: usize = 64 * 1024;
const VIDEO_READ_CHUNK_BYTES: usize = 32 * 1024;

enum GopWriteCmd {
    Frame {
        raw_frame_header: Bytes,
        payload: Bytes,
    },
    Finish,
}

struct ActiveGopWriter {
    gop_id: u32,
    cmd_tx: mpsc::Sender<GopWriteCmd>,
    cancel_tx: watch::Sender<bool>,
}

impl ActiveGopWriter {
    fn cancel_now(&self) {
        let _ = self.cancel_tx.send(true);
    }
}

async fn wait_for_cancel(cancel_rx: &mut watch::Receiver<bool>) {
    loop {
        if *cancel_rx.borrow_and_update() {
            return;
        }
        if cancel_rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn run_single_gop_writer(
    conn: quinn::Connection,
    header: VideoGopHeader,
    raw_header: Bytes,
    mut cmd_rx: mpsc::Receiver<GopWriteCmd>,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let mut send = tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => return,
        res = conn.open_uni() => match res {
            Ok(s) => s,
            Err(e) => {
                debug!(track_id = header.track_id, gop_id = header.gop_id, error = %e, "failed to open viewer video GOP stream");
                return;
            }
        }
    };

    // Prioritize newer GOP streams in Quinn's packet scheduler so fresh keyframes preempt older tails.
    let priority = (header.gop_id & 0x7FFF_FFFF) as i32;
    let _ = send.set_priority(priority);

    let header_ok = tokio::select! {
        biased;
        _ = wait_for_cancel(&mut cancel_rx) => {
            let _ = send.reset(0u32.into());
            return;
        }
        res = send.write_all(&raw_header) => res.is_ok(),
    };
    if !header_ok {
        let _ = send.reset(0u32.into());
        return;
    }

    loop {
        let cmd = tokio::select! {
            biased;
            _ = wait_for_cancel(&mut cancel_rx) => {
                let _ = send.reset(0u32.into());
                return;
            }
            maybe_cmd = cmd_rx.recv() => match maybe_cmd {
                Some(c) => c,
                None => {
                    let _ = send.finish();
                    return;
                }
            }
        };

        match cmd {
            GopWriteCmd::Frame {
                raw_frame_header,
                payload,
            } => {
                let mut chunks = [raw_frame_header, payload];
                let ok = tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => {
                        let _ = send.reset(0u32.into());
                        return;
                    }
                    res = send.write_all_chunks(&mut chunks) => res.is_ok(),
                };
                if !ok {
                    let _ = send.reset(0u32.into());
                    return;
                }
            }
            GopWriteCmd::Finish => {
                let _ = send.finish();
                return;
            }
        }
    }
}

/// Writes the SFU's video for one viewer connection: each GOP goes out on its own QUIC
/// uni-stream, and a new GOP for a track cancels that track's previous, possibly stalled, stream.
/// Runs until the SFU drops `video_rx`.
pub(crate) async fn run_video_egress(
    conn: quinn::Connection,
    bulk_conn_rx: watch::Receiver<Option<quinn::Connection>>,
    sfu: Arc<SfuRegistry>,
    user_id: String,
    connection_id: u64,
    mut video_rx: mpsc::Receiver<ViewerVideoMessage>,
) {
    let mut active_gops: HashMap<u32, ActiveGopWriter> = HashMap::new();

    while let Some(msg) = video_rx.recv().await {
        match msg {
            ViewerVideoMessage::StartGop { header, raw_header } => {
                // Immediately cancel & reset any lagging older GOP stream without waiting for
                // stalled QUIC writes to unblock.
                if let Some(old) = active_gops.remove(&header.track_id) {
                    debug!(
                        track_id = header.track_id,
                        old_gop = old.gop_id,
                        new_gop = header.gop_id,
                        "cancelling superseded GOP writer task for viewer"
                    );
                    old.cancel_now();
                }

                let target_conn = bulk_conn_rx
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| conn.clone());
                let (cmd_tx, cmd_rx) = mpsc::channel::<GopWriteCmd>(32);
                let (cancel_tx, cancel_rx) = watch::channel(false);
                tokio::spawn(run_single_gop_writer(
                    target_conn,
                    header,
                    raw_header,
                    cmd_rx,
                    cancel_rx,
                ));
                active_gops.insert(
                    header.track_id,
                    ActiveGopWriter {
                        gop_id: header.gop_id,
                        cmd_tx,
                        cancel_tx,
                    },
                );
            }
            ViewerVideoMessage::Frame {
                track_id,
                gop_id,
                raw_frame_header,
                payload,
            } => {
                let send_err = if let Some(writer) = active_gops.get(&track_id)
                    && writer.gop_id == gop_id
                {
                    writer
                        .cmd_tx
                        .try_send(GopWriteCmd::Frame {
                            raw_frame_header,
                            payload,
                        })
                        .err()
                } else {
                    None
                };
                if let Some(err) = send_err
                    && let Some(stalled) = active_gops.remove(&track_id)
                {
                    let is_congested = matches!(err, mpsc::error::TrySendError::Full(_));
                    debug!(
                        track_id,
                        gop_id,
                        congested = is_congested,
                        "resetting stalled GOP writer for viewer"
                    );
                    stalled.cancel_now();
                    // Ask the publisher for a fresh recovery keyframe (rate-limited in SFU)
                    // without awaiting in the egress loop so other tracks stay unblocked.
                    if is_congested || conn.close_reason().is_none() {
                        let sfu = Arc::clone(&sfu);
                        let user_id = user_id.clone();
                        tokio::spawn(async move {
                            let _ = sfu
                                .request_keyframe(&user_id, connection_id, track_id)
                                .await;
                        });
                    }
                }
            }
            ViewerVideoMessage::EndGop { track_id, gop_id } => {
                if active_gops
                    .get(&track_id)
                    .is_some_and(|w| w.gop_id == gop_id)
                    && let Some(writer) = active_gops.remove(&track_id)
                {
                    // Allow already-queued frames in the completed GOP to flush and finish cleanly.
                    let _ = writer.cmd_tx.try_send(GopWriteCmd::Finish);
                }
            }
            ViewerVideoMessage::TrackEnded { track_id } => {
                if let Some(writer) = active_gops.remove(&track_id) {
                    writer.cancel_now();
                }
            }
        }
    }

    for (_, writer) in active_gops {
        writer.cancel_now();
    }
}

/// Accepts the GOP uni-streams a publisher opens and forwards their frames to the SFU, with at
/// most [`MAX_CONCURRENT_INCOMING_VIDEO_STREAMS`] read at once. Runs until the connection closes.
pub(crate) async fn run_video_ingress(
    conn: quinn::Connection,
    sfu: Arc<SfuRegistry>,
    user_id: String,
    connection_id: u64,
) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_INCOMING_VIDEO_STREAMS));

    while let Ok(mut recv) = conn.accept_uni().await {
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            debug!(%user_id, "rejected excess concurrent incoming video stream");
            let _ = recv.stop(1u32.into());
            continue;
        };

        let sfu = Arc::clone(&sfu);
        let user_id = user_id.clone();
        tokio::spawn(async move {
            let _permit = permit;
            handle_incoming_video_gop_stream(recv, sfu, user_id, connection_id).await;
        });
    }
}

async fn handle_incoming_video_gop_stream(
    mut recv: quinn::RecvStream,
    sfu: Arc<SfuRegistry>,
    user_id: String,
    connection_id: u64,
) {
    let mut raw_gop_buf = [0u8; VideoGopHeader::ENCODED_LEN];
    let header_read = tokio::time::timeout(
        VIDEO_GOP_HEADER_TIMEOUT,
        read_exact_uni(&mut recv, &mut raw_gop_buf),
    )
    .await;
    match header_read {
        Ok(Ok(true)) => {}
        _ => {
            let _ = recv.stop(1u32.into());
            return;
        }
    }

    let mut hdr_slice = raw_gop_buf.as_slice();
    let gop_header = match VideoGopHeader::decode(&mut hdr_slice) {
        Ok(h) => h,
        Err(e) => {
            debug!(%user_id, error = %e, "rejected malformed incoming VideoGopHeader");
            let _ = recv.stop(1u32.into());
            return;
        }
    };

    if !sfu
        .validate_video_gop_publisher(&user_id, connection_id, &gop_header)
        .await
    {
        warn!(
            %user_id,
            track_id = gop_header.track_id,
            "rejected unauthorized incoming video GOP stream"
        );
        let _ = recv.stop(1u32.into());
        return;
    }

    let raw_gop_bytes = Bytes::copy_from_slice(&raw_gop_buf);
    // Rejected here means the stream ended meanwhile or a newer GOP already started: stop
    // reading a GOP no viewer will get.
    if sfu
        .forward_video_gop_start(&user_id, connection_id, gop_header, raw_gop_bytes)
        .await
        .rejected
    {
        let _ = recv.stop(1u32.into());
        return;
    }

    let mut frame_hdr_buf = [0u8; VideoFrameHeader::ENCODED_LEN];
    let mut read_chunk = [0u8; VIDEO_READ_CHUNK_BYTES];
    loop {
        match read_exact_or_clean_eof(&mut recv, &mut frame_hdr_buf).await {
            Ok(Some(())) => {}
            Ok(None) => break, // Publisher cleanly finished GOP stream.
            Err(()) => {
                let _ = recv.stop(1u32.into());
                return;
            }
        }

        let mut f_slice = frame_hdr_buf.as_slice();
        let frame_hdr = match VideoFrameHeader::decode(&mut f_slice) {
            Ok(h) => h,
            Err(e) => {
                debug!(%user_id, track_id = gop_header.track_id, error = %e, "rejected malformed VideoFrameHeader");
                let _ = recv.stop(1u32.into());
                return;
            }
        };

        let payload_len = frame_hdr.payload_len as usize;
        let mut payload = BytesMut::with_capacity(payload_len.min(VIDEO_INITIAL_ALLOC_BYTES));
        while payload.len() < payload_len {
            let to_read = (payload_len - payload.len()).min(VIDEO_READ_CHUNK_BYTES);
            match recv.read(&mut read_chunk[..to_read]).await {
                Ok(Some(0)) => continue,
                Ok(Some(n)) => payload.extend_from_slice(&read_chunk[..n]),
                Ok(None) | Err(_) => {
                    let _ = recv.stop(1u32.into());
                    return;
                }
            }
        }

        let stats = sfu
            .forward_video_frame(
                &user_id,
                connection_id,
                gop_header.track_id,
                gop_header.gop_id,
                Bytes::copy_from_slice(&frame_hdr_buf),
                payload.freeze(),
            )
            .await;
        if stats.rejected {
            let _ = recv.stop(1u32.into());
            return;
        }
    }

    let _ = sfu
        .forward_video_gop_end(
            &user_id,
            connection_id,
            gop_header.track_id,
            gop_header.gop_id,
        )
        .await;
}

/// Reads exactly `buf.len()` bytes from a uni-stream; returns `Ok(false)` on EOF.
async fn read_exact_uni(recv: &mut quinn::RecvStream, buf: &mut [u8]) -> Result<bool, ()> {
    let mut offset = 0;
    while offset < buf.len() {
        match recv.read(&mut buf[offset..]).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => offset += n,
            Ok(None) => return Ok(false),
            Err(_) => return Err(()),
        }
    }
    Ok(true)
}

/// Reads exactly `buf.len()` bytes, distinguishing a clean EOF at byte 0 (`Ok(None)`) from a
/// mid-header truncation (`Err(())`).
async fn read_exact_or_clean_eof(
    recv: &mut quinn::RecvStream,
    buf: &mut [u8],
) -> Result<Option<()>, ()> {
    let mut offset = 0;
    while offset < buf.len() {
        match recv.read(&mut buf[offset..]).await {
            Ok(Some(0)) => continue,
            Ok(Some(n)) => offset += n,
            Ok(None) if offset == 0 => return Ok(None),
            Ok(None) | Err(_) => return Err(()),
        }
    }
    Ok(Some(()))
}
