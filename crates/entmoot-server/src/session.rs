//! Authenticated QUIC peer session lifecycle: the handshake (`auth`), control RPCs (`rpc`),
//! pushed events (`events`), and the SFU media bridge.

mod auth;
mod events;
mod rpc;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use entmoot_net::framing::write_proto;
use entmoot_proto::invite::CertFingerprint;
use entmoot_proto::wire::{ChatEvent, ServerEnvelope, UserInfo, VoiceRoomEvent};
use entmoot_sfu::{DatagramSendError, DatagramSink, EgressBudget, SfuRegistry, ViewerVideoMessage};
use tokio::sync::{broadcast, mpsc, watch};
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

    // Dedicated zero-copy video GOP egress writer (cancels stale lagging GOPs via `reset()`).
    let (video_tx, video_rx) = mpsc::channel::<ViewerVideoMessage>(128);
    let video_egress_task = tokio::spawn(run_video_egress(
        conn.clone(),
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
    datagram_task.abort();
    video_ingress_task.abort();
    blob_streams_task.abort();
    state.sfu.leave_voice(&user.id, connection_id).await;
    drop(video_tx);
    drop(voice_ev_tx);
    drop(outbound_tx);
    let _ = video_egress_task.await;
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
