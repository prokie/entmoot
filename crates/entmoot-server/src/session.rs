//! Authenticated QUIC peer session lifecycle: the handshake (`auth`), control RPCs (`rpc`),
//! pushed events (`events`), and the SFU media bridge.

mod auth;
mod events;
mod rpc;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use entmoot_net::framing::{MAX_HANDSHAKE_FRAME_BYTES, read_proto_with_limit, write_proto};
use entmoot_proto::BULK_ATTACH_TOKEN_LEN;
use entmoot_proto::invite::CertFingerprint;
use entmoot_proto::wire::{
    BulkAttachRequest, BulkAttachResponse, ChatEvent, ServerEnvelope, UserInfo, VoiceRoomEvent,
};
use entmoot_sfu::{DatagramSendError, DatagramSink, EgressBudget, SfuRegistry, ViewerVideoMessage};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{debug, info, warn};

use self::auth::{Authenticated, authenticate};
use self::events::EventBridge;
use self::rpc::{RpcCtx, SessionEnd, control_loop};
use crate::blob_transfer::run_blob_streams;
use crate::blobs::BlobStore;
use crate::channels::ChannelDirectory;
use crate::db::Database;
use crate::presence::OnlineRoster;
use crate::soundboard::SoundboardDirectory;
use crate::video_relay::{run_video_egress, run_video_ingress};

/// How long a member who left the server has to close their connections before the server
/// closes them.
const LEFT_SERVER_CLOSE_GRACE: Duration = Duration::from_secs(2);

/// A newly authenticated primary session waiting for its client to attach a secondary
/// `entmoot-bulk/1` QUIC connection using the one-time token from `AuthSuccess`.
pub struct PendingBulkAttach {
    /// Authenticated member user ID expected on this token.
    pub user_id: String,
    /// Delivers the accepted bulk connection plus a readiness signal so blob/video streams
    /// are started before `BulkAttachResponse { ok: true }` is returned.
    pub tx: oneshot::Sender<(quinn::Connection, oneshot::Sender<()>)>,
}

/// Shared state passed to every accepted QUIC peer session.
pub struct ServerState {
    /// Human-readable server name advertised during handshake.
    pub server_name: String,
    /// SHA-256 fingerprint of the server's leaf TLS certificate for auth channel binding.
    pub fingerprint: CertFingerprint,
    /// Embedded SQLite database pool.
    pub db: Database,
    /// Channel changes and their push to connected clients.
    pub channels: ChannelDirectory,
    /// Soundboard clips and their push to connected clients.
    pub soundboard: SoundboardDirectory,
    /// Uploaded files, by BLAKE3 hash.
    pub blobs: BlobStore,
    /// Live online presence tracker.
    pub roster: OnlineRoster,
    /// Zero-decode passthrough SFU router.
    pub sfu: Arc<SfuRegistry>,
    /// Upload budget (`max_egress_mbps`) shared by the SFU and file downloads.
    pub egress: Arc<EgressBudget>,
    /// Broadcast hub pushing real-time [`ChatEvent`]s to all connected clients.
    pub chat_tx: broadcast::Sender<ChatEvent>,
    /// Current server avatar blob hash, pushed to connected clients whenever it changes.
    pub server_avatar_tx: watch::Sender<Option<String>>,
    /// Monotonic counter assigning a unique connection ID to each accepted QUIC session.
    pub next_connection_id: AtomicU64,
    /// Maximum duration allowed for an unauthenticated connection to finish the auth handshake.
    pub auth_timeout: Duration,
    /// Configured public host (`public_host` in the config), returned with created invites.
    pub public_host: String,
    /// UDP port the server listens on, returned with created invites.
    pub public_port: u16,
    /// One-time bulk-connection attach tokens awaiting a `entmoot-bulk/1` handshake.
    pub pending_bulk: std::sync::Mutex<HashMap<[u8; BULK_ATTACH_TOKEN_LEN], PendingBulkAttach>>,
}

impl ServerState {
    fn allocate_connection_id(&self) -> u64 {
        self.next_connection_id.fetch_add(1, Ordering::Relaxed)
    }
}

struct QuinnDatagramSink {
    conn: quinn::Connection,
}

impl DatagramSink for QuinnDatagramSink {
    fn send_datagram(&self, payload: Bytes) -> Result<(), DatagramSendError> {
        self.conn.send_datagram(payload).map_err(|e| match e {
            quinn::SendDatagramError::TooLarge => DatagramSendError::TooLarge,
            quinn::SendDatagramError::ConnectionLost(_) => DatagramSendError::Closed,
            quinn::SendDatagramError::Disabled | quinn::SendDatagramError::UnsupportedByPeer => {
                DatagramSendError::QueueFull
            }
        })
    }
}

/// Authenticates and binds an incoming `entmoot-bulk/1` QUIC connection to its primary session.
pub async fn handle_bulk_connection(conn: quinn::Connection, state: Arc<ServerState>) {
    let remote = conn.remote_address();
    let attached = tokio::time::timeout(state.auth_timeout, async {
        let (mut send, mut recv) = match conn.accept_bi().await {
            Ok(streams) => streams,
            Err(e) => {
                debug!(%remote, error = %e, "client closed before opening bulk attach stream");
                return false;
            }
        };

        let req: BulkAttachRequest =
            match read_proto_with_limit(&mut recv, MAX_HANDSHAKE_FRAME_BYTES).await {
                Ok(req) => req,
                Err(e) => {
                    debug!(%remote, error = %e, "malformed BulkAttachRequest");
                    return false;
                }
            };

        let token: Result<[u8; BULK_ATTACH_TOKEN_LEN], _> = req.token.try_into();
        let pending = match token {
            Ok(token) => state
                .pending_bulk
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&token),
            Err(_) => None,
        };

        let Some(pending) = pending else {
            warn!(%remote, "rejected bulk QUIC connection with invalid or expired token");
            let _ = write_proto(&mut send, &BulkAttachResponse { ok: false }).await;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await;
            conn.close(1u32.into(), b"invalid bulk token");
            return false;
        };

        let (ready_tx, ready_rx) = oneshot::channel();
        if pending.tx.send((conn.clone(), ready_tx)).is_err() || ready_rx.await.is_err() {
            debug!(
                %remote,
                user_id = %pending.user_id,
                "session ended before bulk attach completed"
            );
            return false;
        }

        if let Err(e) = write_proto(&mut send, &BulkAttachResponse { ok: true }).await {
            debug!(
                %remote,
                user_id = %pending.user_id,
                error = %e,
                "failed to write BulkAttachResponse"
            );
            return false;
        }
        let _ = send.finish();
        true
    })
    .await;

    match attached {
        Ok(true) => {}
        Ok(false) => {
            if conn.close_reason().is_none() {
                conn.close(1u32.into(), b"bulk attach rejected");
            }
        }
        Err(_) => {
            warn!(
                %remote,
                timeout_ms = state.auth_timeout.as_millis() as u64,
                "closing bulk connection after attach timeout"
            );
            conn.close(1u32.into(), b"bulk attach timeout");
        }
    }
}

/// Drives a single accepted QUIC connection through auth, control RPCs, and SFU datagram ingress.
pub async fn handle_connection(conn: quinn::Connection, state: Arc<ServerState>) {
    let remote = conn.remote_address();
    let handshake = tokio::time::timeout(state.auth_timeout, async {
        let (mut send, mut recv) = match conn.accept_bi().await {
            Ok(streams) => streams,
            Err(e) => {
                debug!(%remote, error = %e, "client closed before opening control stream");
                return None;
            }
        };

        match authenticate(&mut send, &mut recv, &state).await {
            Ok(Some(authed)) => Some((send, recv, authed)),
            Ok(None) => {
                // Flush the ServerAuthResponse::Err frame before dropping the QUIC connection.
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(2), send.stopped()).await;
                None
            }
            Err(e) => {
                warn!(%remote, error = %e, "authentication handshake failed");
                conn.close(1u32.into(), b"auth error");
                None
            }
        }
    })
    .await;

    let (
        mut send,
        mut recv,
        Authenticated {
            user,
            capabilities,
            voice_channels,
            presence,
            channels_rx,
            soundboard_rx,
            server_avatar_rx,
            bulk_token,
            bulk_rx,
        },
    ) = match handshake {
        Ok(Some(res)) => res,
        Ok(None) => return,
        Err(_) => {
            warn!(%remote, timeout_ms = state.auth_timeout.as_millis() as u64, "closing connection after auth handshake timeout");
            conn.close(1u32.into(), b"auth timeout");
            return;
        }
    };

    let connection_id = state.allocate_connection_id();
    info!(%remote, connection_id, user_id = %user.id, display_name = %user.display_name, role = ?user.role, "client authenticated");
    if let Some(caps) = capabilities.as_ref() {
        debug!(
            connection_id,
            user_id = %user.id,
            decoders = ?caps.supported_video_decoders,
            encoders = ?caps.supported_video_encoders,
            max_audio_bitrate_kbps = caps.max_audio_bitrate_kbps,
            "recorded client capabilities"
        );
    }
    state.roster.mark_online(user.to_wire(true)).await;

    // Dedicated outbound writer owns `send` so RPC replies and async push events are cancel-safe.
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<ServerEnvelope>(256);
    let writer_task = tokio::spawn(async move {
        while let Some(envelope) = outbound_rx.recv().await {
            if let Err(e) = write_proto(&mut send, &envelope).await {
                debug!(error = %e, "control stream writer stopped");
                break;
            }
        }
        let _ = send.finish();
    });

    // Forward asynchronous SFU voice room events, voice channel participant changes and broadcast
    // chat events into the writer.
    let membership_ended = Arc::new(AtomicBool::new(false));
    let (voice_ev_tx, voice_ev_rx) = mpsc::channel::<VoiceRoomEvent>(256);
    let event_bridge_task = tokio::spawn(
        EventBridge {
            state: Arc::clone(&state),
            conn: conn.clone(),
            connection_id,
            user_id: user.id.clone(),
            membership_ended: Arc::clone(&membership_ended),
            outbound_tx: outbound_tx.clone(),
            voice_events: voice_ev_rx,
            chat_rx: state.chat_tx.subscribe(),
            voice_channels,
            presence,
            channels_rx,
            soundboard_rx,
            server_avatar_rx,
        }
        .run(),
    );

    let (bulk_conn_tx, bulk_conn_rx) = watch::channel::<Option<quinn::Connection>>(None);
    let (primary_closing_tx, mut primary_closing_rx) = watch::channel(false);

    let bulk_state = Arc::clone(&state);
    let bulk_user_id = user.id.clone();
    let bulk_primary_conn = conn.clone();
    let bulk_session_task = tokio::spawn(async move {
        let attached = tokio::select! {
            biased;
            _ = primary_closing_rx.changed() => None,
            res = tokio::time::timeout(bulk_state.auth_timeout, bulk_rx) => match res {
                Ok(Ok(pair)) => Some(pair),
                Ok(Err(_)) | Err(_) => None,
            },
        };
        bulk_state
            .pending_bulk
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&bulk_token);

        let Some((bulk_conn, ready_tx)) = attached else {
            return;
        };

        let bulk_video_ingress = tokio::spawn(run_video_ingress(
            bulk_conn.clone(),
            Arc::clone(&bulk_state.sfu),
            bulk_user_id.clone(),
            connection_id,
        ));
        let bulk_blob_streams = tokio::spawn(run_blob_streams(
            bulk_conn.clone(),
            Arc::clone(&bulk_state),
            bulk_user_id.clone(),
        ));
        let _ = bulk_conn_tx.send(Some(bulk_conn.clone()));
        let _ = ready_tx.send(());
        info!(%remote, connection_id, user_id = %bulk_user_id, "attached bulk media QUIC connection");

        tokio::select! {
            biased;
            _ = primary_closing_rx.changed() => {
                bulk_video_ingress.abort();
                bulk_blob_streams.abort();
                bulk_conn.close(0u32.into(), b"session closed");
            }
            err = bulk_conn.closed() => {
                bulk_video_ingress.abort();
                bulk_blob_streams.abort();
                if bulk_primary_conn.close_reason().is_none() {
                    warn!(%remote, connection_id, user_id = %bulk_user_id, error = %err, "bulk QUIC connection lost; closing session");
                    bulk_primary_conn.close(0u32.into(), b"bulk connection lost");
                }
            }
        }
    });

    // Dedicated zero-copy video GOP egress writer (cancels stale lagging GOPs via `reset()`).
    let (video_tx, video_rx) = mpsc::channel::<ViewerVideoMessage>(128);
    let video_egress_task = tokio::spawn(run_video_egress(
        conn.clone(),
        bulk_conn_rx,
        Arc::clone(&state.sfu),
        user.id.clone(),
        connection_id,
        video_rx,
    ));

    // Unidirectional QUIC stream ingress for MoQ-style GOP video publishing.
    let video_ingress_task = tokio::spawn(run_video_ingress(
        conn.clone(),
        Arc::clone(&state.sfu),
        user.id.clone(),
        connection_id,
    ));

    // Blob uploads and downloads, each on its own bidirectional stream.
    let blob_streams_task = tokio::spawn(run_blob_streams(
        conn.clone(),
        Arc::clone(&state),
        user.id.clone(),
    ));

    // Datagram ingress loop: parses only the 18-byte header and fans out zero-copy Bytes.
    let dgram_conn = conn.clone();
    let dgram_sfu = Arc::clone(&state.sfu);
    let dgram_user_id = user.id.clone();
    let datagram_task = tokio::spawn(async move {
        while let Ok(datagram) = dgram_conn.read_datagram().await {
            let _ = dgram_sfu
                .forward_audio_datagram(&dgram_user_id, connection_id, datagram)
                .await;
        }
    });

    let sink: Arc<dyn DatagramSink> = Arc::new(QuinnDatagramSink { conn: conn.clone() });
    let ctx = RpcCtx {
        conn: &conn,
        outbound_tx: &outbound_tx,
        voice_ev_tx: &voice_ev_tx,
        video_tx: &video_tx,
        sink: &sink,
        connection_id,
        user: &user,
        membership_ended: &membership_ended,
        capabilities: capabilities.as_ref(),
        state: &state,
    };
    let run_result = control_loop(&mut recv, &ctx).await;
    if matches!(run_result, Ok(SessionEnd::LeftServer)) {
        // Let the client read the reply and close the connection, or close it ourselves.
        let _ = tokio::time::timeout(LEFT_SERVER_CLOSE_GRACE, conn.closed()).await;
        conn.close(0u32.into(), b"left server");
    }

    // Cleanup order: stop media ingress, leave voice/video room, close push channels, mark offline.
    state
        .pending_bulk
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&bulk_token);
    let _ = primary_closing_tx.send(true);
    datagram_task.abort();
    video_ingress_task.abort();
    blob_streams_task.abort();
    state.sfu.leave_voice(&user.id, connection_id).await;
    drop(video_tx);
    drop(voice_ev_tx);
    drop(outbound_tx);
    let _ = video_egress_task.await;
    let _ = bulk_session_task.await;
    let _ = event_bridge_task.await;
    let _ = writer_task.await;
    state.roster.mark_offline(&user.id).await;

    match run_result {
        Ok(SessionEnd::Closed) => info!(%remote, user_id = %user.id, "client disconnected cleanly"),
        Ok(SessionEnd::LeftServer) => {
            info!(%remote, user_id = %user.id, "client disconnected after leaving the server");
        }
        Err(e) => debug!(%remote, user_id = %user.id, error = %e, "control stream ended"),
    }
}

/// Every member, marked online if connected. `assume_online_user_id` counts as online even
/// before its connection is in the roster.
async fn build_user_list(
    state: &ServerState,
    assume_online_user_id: Option<&str>,
) -> anyhow::Result<Vec<UserInfo>> {
    let rows = state.db.list_users().await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let online =
            assume_online_user_id == Some(row.id.as_str()) || state.roster.is_online(&row.id).await;
        out.push(row.to_wire(online));
    }
    Ok(out)
}
