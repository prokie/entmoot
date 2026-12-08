//! Authenticated QUIC peer session lifecycle, control RPC handling, and SFU media bridge.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use ed25519_dalek::{Signature, VerifyingKey};
use entmoot_net::framing::{
    FramingError, MAX_HANDSHAKE_FRAME_BYTES, read_proto, read_proto_with_limit, write_proto,
};
use entmoot_proto::PROTOCOL_VERSION;
use entmoot_proto::auth::{AUTH_NONCE_LEN, build_auth_signing_payload};
use entmoot_proto::invite::CertFingerprint;
use entmoot_proto::media::{VideoFrameHeader, VideoGopHeader};
use entmoot_proto::wire::{
    AuthError, AuthErrorCode, AuthSuccess, ChannelKind, ChatEvent, ClientAuth, ClientEnvelope,
    ClientHello, CreateChannelResponse, CreateInviteResponse, DeleteMessageResponse,
    EditMessageResponse, ErrorResponse, JoinVoiceResponse, LeaveVoiceResponse,
    ListChannelsResponse, ListMessagesResponse, ListUsersResponse, MarkReadResponse,
    MessageDeleted, Pong, ReactionsUpdated, Role, SendMessageResponse, ServerAuthResponse,
    ServerChallenge, ServerEnvelope, SetVoiceStateResponse, StartVideoStreamResponse,
    StopVideoStreamResponse, SubscribeVideoResponse, ToggleReactionResponse,
    UnsubscribeVideoResponse, UserInfo, VideoCodec, VideoStreamKind, VoiceChannelParticipants,
    VoiceRoomEvent, chat_event, client_envelope, server_auth_response, server_envelope,
};
use entmoot_sfu::{
    DatagramSendError, DatagramSink, JoinVoicePeer, SfuError, SfuRegistry, StartVideoStreamParams,
    ViewerVideoMessage,
};
use rand::Rng;
use tokio::sync::{RwLock, Semaphore, broadcast, mpsc, watch};
use tracing::{debug, info, warn};

const VIDEO_GOP_HEADER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_CONCURRENT_INCOMING_VIDEO_STREAMS: usize = 16;
const VIDEO_INITIAL_ALLOC_BYTES: usize = 64 * 1024;
const VIDEO_READ_CHUNK_BYTES: usize = 32 * 1024;

use crate::db::{ChatDbError, Database, UserRow, unix_now_us};

/// Capacity of the [`OnlineRoster`] presence broadcast before slow subscribers lag.
const PRESENCE_CHANNEL_CAPACITY: usize = 256;

/// One online member: how many authenticated connections they have, and the profile their most
/// recent connection authenticated with.
#[derive(Debug)]
struct OnlineUser {
    connections: usize,
    info: UserInfo,
}

/// Tracks currently connected users across active QUIC sessions (ref-counted per user ID) and
/// broadcasts a member's [`UserInfo`] whenever their presence or profile changes.
///
/// Updates are sent while the roster lock is held, so subscribers see them in the order the
/// roster changed.
#[derive(Debug)]
pub struct OnlineRoster {
    online: RwLock<HashMap<String, OnlineUser>>,
    updates: broadcast::Sender<UserInfo>,
}

impl Default for OnlineRoster {
    fn default() -> Self {
        Self {
            online: RwLock::new(HashMap::new()),
            updates: broadcast::channel(PRESENCE_CHANNEL_CAPACITY).0,
        }
    }
}

impl OnlineRoster {
    /// Subscribes to presence and profile updates.
    ///
    /// Subscribe before reading a snapshot of the roster: applying every update received
    /// afterwards to that snapshot then always ends at the current state.
    pub fn subscribe(&self) -> broadcast::Receiver<UserInfo> {
        self.updates.subscribe()
    }

    /// Counts one more connection for `user` and broadcasts them as online if this is their first
    /// connection or their profile changed (a rename, or a member who just joined).
    pub async fn mark_online(&self, mut user: UserInfo) {
        user.online = true;
        let mut map = self.online.write().await;
        let (came_online, changed) = match map.get_mut(&user.id) {
            Some(entry) => {
                entry.connections += 1;
                let changed = entry.info != user;
                entry.info = user.clone();
                (false, changed)
            }
            None => {
                map.insert(
                    user.id.clone(),
                    OnlineUser {
                        connections: 1,
                        info: user.clone(),
                    },
                );
                (true, true)
            }
        };
        if came_online {
            info!(user_id = %user.id, display_name = %user.display_name, "user came online");
        }
        if changed {
            // No subscribers simply means nobody else is connected.
            let _ = self.updates.send(user);
        }
    }

    /// Counts one fewer connection for `user_id` and broadcasts them as offline when their last
    /// connection closes.
    pub async fn mark_offline(&self, user_id: &str) {
        let mut map = self.online.write().await;
        let Some(entry) = map.get_mut(user_id) else {
            return;
        };
        entry.connections = entry.connections.saturating_sub(1);
        if entry.connections > 0 {
            return;
        }
        if let Some(OnlineUser { mut info, .. }) = map.remove(user_id) {
            info!(%user_id, "user went offline");
            info.online = false;
            let _ = self.updates.send(info);
        }
    }

    /// Returns true if `user_id` has at least one active authenticated connection.
    pub async fn is_online(&self, user_id: &str) -> bool {
        self.online.read().await.contains_key(user_id)
    }
}

/// Shared state passed to every accepted QUIC peer session.
pub struct ServerState {
    /// Human-readable server name advertised during handshake.
    pub server_name: String,
    /// SHA-256 fingerprint of the server's leaf TLS certificate for auth channel binding.
    pub fingerprint: CertFingerprint,
    /// Embedded SQLite database pool.
    pub db: Database,
    /// Live online presence tracker.
    pub roster: OnlineRoster,
    /// Zero-decode passthrough SFU router.
    pub sfu: Arc<SfuRegistry>,
    /// Broadcast hub pushing real-time [`ChatEvent`]s to all connected clients.
    pub chat_tx: broadcast::Sender<ChatEvent>,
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
            voice_channels,
            mut presence_rx,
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
    let (voice_ev_tx, mut voice_ev_rx) = mpsc::channel::<VoiceRoomEvent>(256);
    let mut chat_rx = state.chat_tx.subscribe();
    let VoiceChannelFeed {
        rx: mut voice_channels_rx,
        mut occupied,
    } = voice_channels;
    let mut voice_channels_open = true;
    let mut presence_open = true;
    let bridge_state = Arc::clone(&state);
    let bridge_sfu = Arc::clone(&state.sfu);
    let event_outbound_tx = outbound_tx.clone();
    let event_bridge_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                update = voice_channels_rx.recv(), if voice_channels_open => {
                    let updates = match update {
                        Ok(update) => vec![update],
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "voice channel subscriber lagged; resending all channels");
                            let (rx, snapshot) = bridge_sfu.subscribe_voice_channels().await;
                            voice_channels_rx = rx;
                            resync_voice_channels(&occupied, snapshot)
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            voice_channels_open = false;
                            Vec::new()
                        }
                    };
                    for update in updates {
                        if update.participants.is_empty() {
                            occupied.remove(&update.channel_id);
                        } else {
                            occupied.insert(update.channel_id.clone());
                        }
                        let envelope = ServerEnvelope {
                            reply_to: 0,
                            payload: Some(server_envelope::Payload::VoiceChannelParticipants(update)),
                        };
                        if event_outbound_tx.send(envelope).await.is_err() {
                            return;
                        }
                    }
                }
                update = presence_rx.recv(), if presence_open => {
                    let users = match update {
                        Ok(user) => vec![user],
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "presence subscriber lagged; resending all members");
                            // Subscribe before reading the roster again, as at auth.
                            presence_rx = bridge_state.roster.subscribe();
                            match build_user_list(&bridge_state, None).await {
                                Ok(users) => users,
                                Err(e) => {
                                    warn!(error = %e, "failed to list members for presence resync");
                                    Vec::new()
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            presence_open = false;
                            Vec::new()
                        }
                    };
                    for user in users {
                        let envelope = ServerEnvelope {
                            reply_to: 0,
                            payload: Some(server_envelope::Payload::UserUpdated(user)),
                        };
                        if event_outbound_tx.send(envelope).await.is_err() {
                            return;
                        }
                    }
                }
                maybe_voice = voice_ev_rx.recv() => {
                    let Some(ev) = maybe_voice else { break; };
                    let envelope = ServerEnvelope {
                        reply_to: 0,
                        payload: Some(server_envelope::Payload::VoiceEvent(ev)),
                    };
                    if event_outbound_tx.send(envelope).await.is_err() {
                        break;
                    }
                }
                chat_res = chat_rx.recv() => {
                    match chat_res {
                        Ok(ev) => {
                            let envelope = ServerEnvelope {
                                reply_to: 0,
                                payload: Some(server_envelope::Payload::ChatEvent(ev)),
                            };
                            if event_outbound_tx.send(envelope).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "chat event subscriber lagged; dropped old events");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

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
    let ctx = ControlSessionCtx {
        outbound_tx: &outbound_tx,
        voice_ev_tx: &voice_ev_tx,
        video_tx: &video_tx,
        sink: &sink,
        connection_id,
        user: &user,
        state: &state,
    };
    let run_result = control_loop(&mut recv, &ctx).await;

    // Cleanup order: stop media ingress, leave voice/video room, close push channels, mark offline.
    datagram_task.abort();
    video_ingress_task.abort();
    state.sfu.leave_voice(&user.id, connection_id).await;
    drop(video_tx);
    drop(voice_ev_tx);
    drop(outbound_tx);
    let _ = video_egress_task.await;
    let _ = event_bridge_task.await;
    let _ = writer_task.await;
    state.roster.mark_offline(&user.id).await;

    match run_result {
        Ok(()) => info!(%remote, user_id = %user.id, "client disconnected cleanly"),
        Err(e) => debug!(%remote, user_id = %user.id, error = %e, "control stream ended"),
    }
}

/// A user who passed the handshake, plus their subscription to voice channel changes.
struct Authenticated {
    user: UserRow,
    voice_channels: VoiceChannelFeed,
    /// Presence and profile updates after the member list sent in `AuthSuccess`.
    presence_rx: broadcast::Receiver<UserInfo>,
}

/// Voice channel participant changes after the snapshot sent in `AuthSuccess`.
struct VoiceChannelFeed {
    rx: broadcast::Receiver<VoiceChannelParticipants>,
    /// Channels the client was last told are occupied.
    occupied: HashSet<String>,
}

/// Updates that bring a client that last saw `occupied` channels in step with `snapshot`:
/// every occupied channel, plus an empty update for each channel that emptied meanwhile.
fn resync_voice_channels(
    occupied: &HashSet<String>,
    snapshot: Vec<VoiceChannelParticipants>,
) -> Vec<VoiceChannelParticipants> {
    let emptied: Vec<VoiceChannelParticipants> = occupied
        .iter()
        .filter(|id| !snapshot.iter().any(|c| &c.channel_id == *id))
        .map(|id| VoiceChannelParticipants {
            channel_id: id.clone(),
            participants: Vec::new(),
        })
        .collect();
    snapshot.into_iter().chain(emptied).collect()
}

async fn authenticate(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    state: &ServerState,
) -> Result<Option<Authenticated>, FramingError> {
    let hello: ClientHello = read_proto_with_limit(recv, MAX_HANDSHAKE_FRAME_BYTES).await?;
    if hello.protocol_version != PROTOCOL_VERSION {
        send_auth_err(
            send,
            AuthErrorCode::AuthErrorProtocolMismatch,
            format!(
                "unsupported protocol version {} (server expects {PROTOCOL_VERSION})",
                hello.protocol_version
            ),
        )
        .await?;
        return Ok(None);
    }

    let mut nonce = [0u8; AUTH_NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce);

    write_proto(
        send,
        &ServerChallenge {
            protocol_version: PROTOCOL_VERSION,
            server_name: state.server_name.clone(),
            nonce: nonce.to_vec(),
        },
    )
    .await?;

    let auth: ClientAuth = read_proto_with_limit(recv, MAX_HANDSHAKE_FRAME_BYTES).await?;

    // 1. Validate Ed25519 public key and channel-bound challenge signature.
    let pk_bytes: [u8; 32] = match auth.public_key.as_slice().try_into() {
        Ok(b) => b,
        Err(_) => {
            send_auth_err(
                send,
                AuthErrorCode::AuthErrorInvalidSignature,
                "public key must be 32 bytes (Ed25519)",
            )
            .await?;
            return Ok(None);
        }
    };
    let sig_bytes: [u8; 64] = match auth.signature.as_slice().try_into() {
        Ok(b) => b,
        Err(_) => {
            send_auth_err(
                send,
                AuthErrorCode::AuthErrorInvalidSignature,
                "signature must be 64 bytes (Ed25519)",
            )
            .await?;
            return Ok(None);
        }
    };

    let verifying_key = match VerifyingKey::from_bytes(&pk_bytes) {
        Ok(k) => k,
        Err(_) => {
            send_auth_err(
                send,
                AuthErrorCode::AuthErrorInvalidSignature,
                "malformed Ed25519 public key",
            )
            .await?;
            return Ok(None);
        }
    };
    let signature = Signature::from_bytes(&sig_bytes);
    let expected_payload = build_auth_signing_payload(&nonce, &state.fingerprint);
    if verifying_key
        .verify_strict(&expected_payload, &signature)
        .is_err()
    {
        send_auth_err(
            send,
            AuthErrorCode::AuthErrorInvalidSignature,
            "Ed25519 challenge signature verification failed",
        )
        .await?;
        return Ok(None);
    }

    // 2. Lookup returning user or register new key via invite code.
    let display_name = auth.display_name.trim();
    let user = match state.db.find_user_by_pubkey(&pk_bytes).await {
        Ok(Some(mut existing)) => {
            if !display_name.is_empty() && display_name != existing.display_name {
                if !is_valid_display_name(display_name) {
                    send_auth_err(
                        send,
                        AuthErrorCode::AuthErrorInvalidDisplayName,
                        "display name must be 1..=32 characters",
                    )
                    .await?;
                    return Ok(None);
                }
                if let Err(e) = state
                    .db
                    .update_display_name(&existing.id, display_name)
                    .await
                {
                    warn!(error = %e, "failed to update display name");
                } else {
                    existing.display_name = display_name.to_string();
                }
            }
            existing
        }
        Ok(None) => {
            let Some(invite_code) = auth.invite_code.as_deref() else {
                send_auth_err(
                    send,
                    AuthErrorCode::AuthErrorInviteRequired,
                    "new identity requires a valid invite code",
                )
                .await?;
                return Ok(None);
            };
            if !is_valid_display_name(display_name) {
                send_auth_err(
                    send,
                    AuthErrorCode::AuthErrorInvalidDisplayName,
                    "display name must be 1..=32 characters",
                )
                .await?;
                return Ok(None);
            }

            match state
                .db
                .register_user_with_invite(&pk_bytes, display_name, invite_code)
                .await
            {
                Ok(Ok(new_user)) => new_user,
                Ok(Err(code)) => {
                    send_auth_err(send, code, auth_error_message(code)).await?;
                    return Ok(None);
                }
                Err(e) => {
                    warn!(error = %e, "database error registering user");
                    send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
                    return Ok(None);
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "database error looking up user");
            send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
            return Ok(None);
        }
    };

    // 3. Build initial snapshot (channels + user roster with live presence).
    let channels = match state.db.list_channels().await {
        Ok(c) => c.into_iter().map(|ch| ch.to_wire()).collect(),
        Err(e) => {
            warn!(error = %e, "failed to list channels for auth response");
            send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
            return Ok(None);
        }
    };

    // Subscribe before reading the member list so no presence change falls between the two.
    let presence_rx = state.roster.subscribe();
    let users = match build_user_list(state, Some(&user.id)).await {
        Ok(u) => u,
        Err(e) => {
            warn!(error = %e, "failed to list users for auth response");
            send_auth_err(send, AuthErrorCode::AuthErrorInternal, "internal error").await?;
            return Ok(None);
        }
    };

    let read_states = match state.db.list_read_states(&user.id).await {
        Ok(rs) => rs,
        Err(e) => {
            warn!(error = %e, "failed to list read states for auth response");
            Vec::new()
        }
    };

    let (voice_channels_rx, voice_channels) = state.sfu.subscribe_voice_channels().await;
    let occupied = voice_channels
        .iter()
        .map(|c| c.channel_id.clone())
        .collect();

    write_proto(
        send,
        &ServerAuthResponse {
            result: Some(server_auth_response::Result::Ok(AuthSuccess {
                self_user: Some(user.to_wire(true)),
                server_name: state.server_name.clone(),
                channels,
                users,
                read_states,
                voice_channels,
            })),
        },
    )
    .await?;

    Ok(Some(Authenticated {
        user,
        voice_channels: VoiceChannelFeed {
            rx: voice_channels_rx,
            occupied,
        },
        presence_rx,
    }))
}

struct ControlSessionCtx<'a> {
    outbound_tx: &'a mpsc::Sender<ServerEnvelope>,
    voice_ev_tx: &'a mpsc::Sender<VoiceRoomEvent>,
    video_tx: &'a mpsc::Sender<ViewerVideoMessage>,
    sink: &'a Arc<dyn DatagramSink>,
    connection_id: u64,
    user: &'a UserRow,
    state: &'a ServerState,
}

async fn control_loop(
    recv: &mut quinn::RecvStream,
    ctx: &ControlSessionCtx<'_>,
) -> Result<(), FramingError> {
    let ControlSessionCtx {
        outbound_tx,
        voice_ev_tx,
        video_tx,
        sink,
        connection_id,
        user,
        state,
    } = *ctx;
    loop {
        let envelope: ClientEnvelope = match read_proto(recv).await {
            Ok(env) => env,
            Err(FramingError::UnexpectedEof) => return Ok(()),
            Err(e) => return Err(e),
        };

        let reply_to = envelope.request_id;
        let response_payload = match envelope.payload {
            Some(client_envelope::Payload::Ping(ping)) => server_envelope::Payload::Pong(Pong {
                client_time_us: ping.client_time_us,
                server_time_us: unix_now_us(),
            }),

            Some(client_envelope::Payload::ListChannels(_)) => match state.db.list_channels().await
            {
                Ok(channels) => server_envelope::Payload::ListChannels(ListChannelsResponse {
                    channels: channels.into_iter().map(|c| c.to_wire()).collect(),
                }),
                Err(e) => error_payload("INTERNAL", e.to_string()),
            },

            Some(client_envelope::Payload::CreateChannel(req)) => {
                if !is_admin_or_owner(user.role) {
                    warn!(user_id = %user.id, "non-admin attempted to create channel");
                    error_payload("FORBIDDEN", "only admins and owners can create channels")
                } else {
                    let name = req.name.trim();
                    if name.is_empty() || name.len() > 64 {
                        error_payload("INVALID_ARGUMENT", "channel name must be 1..=64 characters")
                    } else {
                        let kind =
                            ChannelKind::try_from(req.kind).unwrap_or(ChannelKind::ChannelText);
                        match state
                            .db
                            .create_channel(name, kind, req.bitrate_cap_kbps)
                            .await
                        {
                            Ok(ch) => {
                                server_envelope::Payload::CreateChannel(CreateChannelResponse {
                                    channel: Some(ch.to_wire()),
                                })
                            }
                            Err(e) => error_payload("INTERNAL", e.to_string()),
                        }
                    }
                }
            }

            Some(client_envelope::Payload::ListUsers(_)) => {
                match build_user_list(state, None).await {
                    Ok(users) => server_envelope::Payload::ListUsers(ListUsersResponse { users }),
                    Err(e) => error_payload("INTERNAL", e.to_string()),
                }
            }

            Some(client_envelope::Payload::CreateInvite(req)) => {
                if !is_admin_or_owner(user.role) {
                    warn!(user_id = %user.id, "non-admin attempted to create invite");
                    error_payload("FORBIDDEN", "only admins and owners can create invites")
                } else {
                    let requested_role = Role::try_from(req.role).unwrap_or(Role::Member);
                    if requested_role == Role::Owner && user.role != Role::Owner {
                        warn!(user_id = %user.id, "non-owner attempted to mint owner invite");
                        error_payload("FORBIDDEN", "only the server owner can mint owner invites")
                    } else {
                        match state
                            .db
                            .create_invite(
                                requested_role,
                                Some(&user.id),
                                req.max_uses,
                                req.expires_in_secs,
                            )
                            .await
                        {
                            Ok(inv) => {
                                server_envelope::Payload::CreateInvite(CreateInviteResponse {
                                    code: inv.code,
                                    role: inv.role as i32,
                                    max_uses: inv.max_uses,
                                    expires_at_ms: inv.expires_at_ms,
                                    public_host: state.public_host.clone(),
                                    public_port: u32::from(state.public_port),
                                })
                            }
                            Err(e) => error_payload("INTERNAL", e.to_string()),
                        }
                    }
                }
            }

            Some(client_envelope::Payload::JoinVoice(req)) => {
                match state.db.find_channel_by_id(&req.channel_id).await {
                    Ok(Some(ch)) if ch.kind == ChannelKind::ChannelVoice => {
                        let outcome = state
                            .sfu
                            .join_voice(
                                ch.id,
                                JoinVoicePeer {
                                    connection_id,
                                    user_id: user.id.clone(),
                                    display_name: user.display_name.clone(),
                                    self_muted: req.self_muted,
                                    self_deafened: req.self_deafened,
                                    sink: Arc::clone(sink),
                                    events_tx: voice_ev_tx.clone(),
                                    video_tx: video_tx.clone(),
                                },
                            )
                            .await;
                        server_envelope::Payload::JoinVoice(JoinVoiceResponse {
                            channel_id: outcome.channel_id,
                            assigned_voice_track_id: outcome.assigned_voice_track_id,
                            participants: outcome.participants,
                            active_streams: outcome.active_streams,
                            active_speaker_user_ids: outcome.active_speaker_user_ids,
                        })
                    }
                    Ok(Some(_)) => {
                        warn!(user_id = %user.id, channel_id = %req.channel_id, "attempted to join non-voice channel");
                        error_payload("INVALID_ARGUMENT", "target channel is not a voice channel")
                    }
                    Ok(None) => {
                        warn!(user_id = %user.id, channel_id = %req.channel_id, "attempted to join unknown channel");
                        error_payload("NOT_FOUND", "voice channel does not exist")
                    }
                    Err(e) => error_payload("INTERNAL", e.to_string()),
                }
            }

            Some(client_envelope::Payload::LeaveVoice(_)) => {
                state.sfu.leave_voice(&user.id, connection_id).await;
                server_envelope::Payload::LeaveVoice(LeaveVoiceResponse {})
            }

            Some(client_envelope::Payload::SetVoiceState(req)) => {
                match state
                    .sfu
                    .set_voice_state(&user.id, connection_id, req.self_muted, req.self_deafened)
                    .await
                {
                    Some(_) => server_envelope::Payload::SetVoiceState(SetVoiceStateResponse {}),
                    None => error_payload("NOT_IN_VOICE", "user is not in a voice channel"),
                }
            }

            Some(client_envelope::Payload::SendMessage(req)) => {
                match state
                    .db
                    .create_message(
                        &req.channel_id,
                        &user.id,
                        &req.content,
                        req.reply_to_id.as_deref(),
                    )
                    .await
                {
                    Ok(msg) => {
                        let _ = state.chat_tx.send(ChatEvent {
                            event: Some(chat_event::Event::MessageCreated(msg.clone())),
                        });
                        server_envelope::Payload::SendMessage(SendMessageResponse {
                            message: Some(msg),
                        })
                    }
                    Err(e) => chat_db_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::ListMessages(req)) => {
                match state
                    .db
                    .list_messages(&req.channel_id, req.before_message_id.as_deref(), req.limit)
                    .await
                {
                    Ok((messages, has_more)) => {
                        server_envelope::Payload::ListMessages(ListMessagesResponse {
                            messages,
                            has_more,
                        })
                    }
                    Err(e) => chat_db_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::EditMessage(req)) => {
                match state
                    .db
                    .edit_message(&req.message_id, &user.id, &req.content)
                    .await
                {
                    Ok(msg) => {
                        let _ = state.chat_tx.send(ChatEvent {
                            event: Some(chat_event::Event::MessageEdited(msg.clone())),
                        });
                        server_envelope::Payload::EditMessage(EditMessageResponse {
                            message: Some(msg),
                        })
                    }
                    Err(e) => chat_db_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::DeleteMessage(req)) => {
                match state
                    .db
                    .delete_message(&req.message_id, &user.id, user.role)
                    .await
                {
                    Ok(channel_id) => {
                        let _ = state.chat_tx.send(ChatEvent {
                            event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
                                message_id: req.message_id,
                                channel_id,
                            })),
                        });
                        server_envelope::Payload::DeleteMessage(DeleteMessageResponse {})
                    }
                    Err(e) => chat_db_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::ToggleReaction(req)) => {
                match state
                    .db
                    .toggle_reaction(&req.message_id, &user.id, &req.emoji)
                    .await
                {
                    Ok((channel_id, reactions)) => {
                        let _ = state.chat_tx.send(ChatEvent {
                            event: Some(chat_event::Event::ReactionsUpdated(ReactionsUpdated {
                                message_id: req.message_id.clone(),
                                channel_id: channel_id.clone(),
                                reactions: reactions.clone(),
                            })),
                        });
                        server_envelope::Payload::ToggleReaction(ToggleReactionResponse {
                            message_id: req.message_id,
                            channel_id,
                            reactions,
                        })
                    }
                    Err(e) => chat_db_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::MarkRead(req)) => {
                match state
                    .db
                    .mark_read(&user.id, &req.channel_id, &req.last_read_message_id)
                    .await
                {
                    Ok(()) => server_envelope::Payload::MarkRead(MarkReadResponse {}),
                    Err(e) => chat_db_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::StartVideoStream(req)) => {
                let kind = VideoStreamKind::try_from(req.kind)
                    .unwrap_or(VideoStreamKind::VideoStreamScreen);
                let codec = VideoCodec::try_from(req.codec).unwrap_or(VideoCodec::H264);
                match state
                    .sfu
                    .start_video_stream(
                        &user.id,
                        connection_id,
                        StartVideoStreamParams {
                            kind,
                            codec,
                            width: req.width,
                            height: req.height,
                            fps_num: req.fps_num,
                            chroma_444: req.chroma_444,
                            with_audio: req.with_audio,
                        },
                    )
                    .await
                {
                    Ok(stream) => {
                        server_envelope::Payload::StartVideoStream(StartVideoStreamResponse {
                            stream: Some(stream),
                        })
                    }
                    Err(e) => sfu_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::StopVideoStream(req)) => {
                match state
                    .sfu
                    .stop_video_stream(&user.id, connection_id, req.video_track_id)
                    .await
                {
                    Ok(()) => server_envelope::Payload::StopVideoStream(StopVideoStreamResponse {}),
                    Err(e) => sfu_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::SubscribeVideo(req)) => {
                match state
                    .sfu
                    .subscribe_video(
                        &user.id,
                        connection_id,
                        req.video_track_id,
                        req.include_audio,
                    )
                    .await
                {
                    Ok(stream) => {
                        server_envelope::Payload::SubscribeVideo(SubscribeVideoResponse {
                            stream: Some(stream),
                        })
                    }
                    Err(e) => sfu_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::UnsubscribeVideo(req)) => {
                match state
                    .sfu
                    .unsubscribe_video(&user.id, connection_id, req.video_track_id)
                    .await
                {
                    Ok(()) => {
                        server_envelope::Payload::UnsubscribeVideo(UnsubscribeVideoResponse {})
                    }
                    Err(e) => sfu_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::RequestKeyframe(req)) => {
                let _ = state
                    .sfu
                    .request_keyframe(&user.id, connection_id, req.track_id)
                    .await;
                continue;
            }

            None => error_payload("INVALID_ARGUMENT", "empty request payload"),
        };

        if outbound_tx
            .send(ServerEnvelope {
                reply_to,
                payload: Some(response_payload),
            })
            .await
            .is_err()
        {
            return Ok(());
        }
    }
}

async fn build_user_list(
    state: &ServerState,
    assume_online_user_id: Option<&str>,
) -> anyhow::Result<Vec<entmoot_proto::wire::UserInfo>> {
    let rows = state.db.list_users().await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let online =
            assume_online_user_id == Some(row.id.as_str()) || state.roster.is_online(&row.id).await;
        out.push(row.to_wire(online));
    }
    Ok(out)
}

async fn send_auth_err(
    send: &mut quinn::SendStream,
    code: AuthErrorCode,
    message: impl Into<String>,
) -> Result<(), FramingError> {
    write_proto(
        send,
        &ServerAuthResponse {
            result: Some(server_auth_response::Result::Err(AuthError {
                code: code as i32,
                message: message.into(),
            })),
        },
    )
    .await
}

fn error_payload(code: &str, message: impl Into<String>) -> server_envelope::Payload {
    server_envelope::Payload::Error(ErrorResponse {
        code: code.to_string(),
        message: message.into(),
    })
}

fn sfu_err_payload(user_id: &str, err: SfuError) -> server_envelope::Payload {
    match err {
        SfuError::NotInVoice => error_payload("NOT_IN_VOICE", err.to_string()),
        SfuError::StreamNotFound => error_payload("NOT_FOUND", err.to_string()),
        SfuError::NotStreamOwner => {
            warn!(%user_id, "refused unauthorized video stream stop");
            error_payload("FORBIDDEN", err.to_string())
        }
        SfuError::InvalidParams(_) => error_payload("INVALID_ARGUMENT", err.to_string()),
    }
}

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

async fn run_video_egress(
    conn: quinn::Connection,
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

                let (cmd_tx, cmd_rx) = mpsc::channel::<GopWriteCmd>(32);
                let (cancel_tx, cancel_rx) = watch::channel(false);
                tokio::spawn(run_single_gop_writer(
                    conn.clone(),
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

async fn run_video_ingress(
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
    let _ = sfu
        .forward_video_gop_start(&user_id, connection_id, gop_header, raw_gop_bytes)
        .await;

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

fn chat_db_err_payload(user_id: &str, err: ChatDbError) -> server_envelope::Payload {
    match err {
        ChatDbError::NotFound(msg) => error_payload("NOT_FOUND", msg),
        ChatDbError::Forbidden(msg) => {
            warn!(%user_id, reason = msg, "refused unauthorized chat action");
            error_payload("FORBIDDEN", msg)
        }
        ChatDbError::InvalidArgument(msg) => error_payload("INVALID_ARGUMENT", msg),
        ChatDbError::Sqlx(e) => {
            warn!(%user_id, error = %e, "SQLite chat query error");
            error_payload("INTERNAL", "internal database error")
        }
    }
}

fn is_valid_display_name(name: &str) -> bool {
    let len = name.chars().count();
    (1..=32).contains(&len)
}

fn is_admin_or_owner(role: Role) -> bool {
    matches!(role, Role::Admin | Role::Owner)
}

fn auth_error_message(code: AuthErrorCode) -> &'static str {
    match code {
        AuthErrorCode::AuthErrorInvalidInvite => "invite code does not exist",
        AuthErrorCode::AuthErrorInviteExpired => "invite code has expired",
        AuthErrorCode::AuthErrorInviteExhausted => "invite code has no remaining uses",
        _ => "authentication failed",
    }
}

#[cfg(test)]
mod tests {
    use entmoot_proto::wire::VoiceParticipant;

    use super::*;

    fn channel(id: &str, people: &[&str]) -> VoiceChannelParticipants {
        VoiceChannelParticipants {
            channel_id: id.to_string(),
            participants: people
                .iter()
                .map(|user_id| VoiceParticipant {
                    user_id: user_id.to_string(),
                    ..VoiceParticipant::default()
                })
                .collect(),
        }
    }

    #[test]
    fn resync_resends_occupied_channels_and_empties_vacated_ones() {
        let occupied: HashSet<String> = ["lounge".to_string(), "lobby".to_string()].into();
        let snapshot = vec![channel("lobby", &["bob"]), channel("studio", &["carol"])];
        let mut updates = resync_voice_channels(&occupied, snapshot);
        updates.sort_by(|a, b| a.channel_id.cmp(&b.channel_id));
        assert_eq!(
            updates,
            vec![
                channel("lobby", &["bob"]),
                channel("lounge", &[]),
                channel("studio", &["carol"]),
            ]
        );
    }

    fn member(id: &str, name: &str) -> UserInfo {
        UserInfo {
            id: id.to_string(),
            display_name: name.to_string(),
            ..UserInfo::default()
        }
    }

    #[tokio::test]
    async fn roster_broadcasts_first_connection_last_disconnect_and_renames() {
        let roster = OnlineRoster::default();
        let mut rx = roster.subscribe();

        roster.mark_online(member("bob", "Bob")).await;
        let update = rx.try_recv().unwrap();
        assert_eq!((update.id.as_str(), update.online), ("bob", true));

        // A second device with the same profile changes nothing others can see.
        roster.mark_online(member("bob", "Bob")).await;
        assert!(rx.try_recv().is_err());

        // A third connection under a new name is pushed as a profile change.
        roster.mark_online(member("bob", "Robert")).await;
        let update = rx.try_recv().unwrap();
        assert_eq!(
            (update.display_name.as_str(), update.online),
            ("Robert", true)
        );

        roster.mark_offline("bob").await;
        roster.mark_offline("bob").await;
        assert!(rx.try_recv().is_err());
        assert!(roster.is_online("bob").await);

        // The last disconnect is pushed with the latest profile.
        roster.mark_offline("bob").await;
        let update = rx.try_recv().unwrap();
        assert_eq!(
            (update.display_name.as_str(), update.online),
            ("Robert", false)
        );
        assert!(!roster.is_online("bob").await);

        // Disconnects of users who are not online are ignored.
        roster.mark_offline("bob").await;
        assert!(rx.try_recv().is_err());
    }
}
