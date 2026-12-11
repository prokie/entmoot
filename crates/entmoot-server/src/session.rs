//! Authenticated QUIC peer session lifecycle, control RPC handling, and SFU media bridge.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use ed25519_dalek::{Signature, VerifyingKey};
use entmoot_net::framing::{
    FramingError, MAX_HANDSHAKE_FRAME_BYTES, read_proto, read_proto_with_limit, write_proto,
};
use entmoot_proto::PROTOCOL_VERSION;
use entmoot_proto::auth::{AUTH_NONCE_LEN, build_auth_signing_payload};
use entmoot_proto::invite::CertFingerprint;
use entmoot_proto::wire::{
    AuthError, AuthErrorCode, AuthSuccess, ChannelInfo, ChannelKind, ChannelList, ChatEvent,
    ClientAuth, ClientCapabilities, ClientEnvelope, ClientHello, CreateChannelResponse,
    CreateInviteResponse, DeleteChannelResponse, DeleteMessageResponse, EditMessageResponse,
    ErrorResponse, JoinVoiceResponse, LeaveServerResponse, LeaveVoiceResponse,
    ListChannelsResponse, ListMessagesResponse, ListUsersResponse, MarkReadResponse, MemberLeft,
    MessageDeleted, Pong, ReactionsUpdated, Role, SendMessageResponse, ServerAuthResponse,
    ServerChallenge, ServerEnvelope, SetAvatarResponse, SetVoiceStateResponse,
    StartVideoStreamResponse, StopVideoStreamResponse, SubscribeVideoResponse,
    ToggleReactionResponse, UnsubscribeVideoResponse, UpdateChannelResponse, UserInfo, VideoCodec,
    VideoStreamKind, VoiceChannelParticipants, VoiceRoomEvent, chat_event, client_envelope,
    server_auth_response, server_envelope,
};
use entmoot_sfu::{
    DatagramSendError, DatagramSink, JoinVoicePeer, SfuError, SfuRegistry, StartVideoStreamParams,
    ViewerVideoMessage,
};
use rand::Rng;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, info, warn};

use crate::attachments::resolve_attachments;
use crate::avatars::{AvatarError, set_avatar};
use crate::blob_transfer::run_blob_streams;
use crate::blobs::BlobStore;
use crate::channels::{ChannelDirectory, ChannelError, ChannelUpdate};
use crate::db::{ChatDbError, Database, LeaveServerError, UserRow, unix_now_us};
use crate::presence::{MemberUpdate, OnlineRoster};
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
    /// Uploaded files, by BLAKE3 hash.
    pub blobs: BlobStore,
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
            capabilities,
            voice_channels,
            presence,
            mut channels_rx,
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
    let (voice_ev_tx, mut voice_ev_rx) = mpsc::channel::<VoiceRoomEvent>(256);
    let mut chat_rx = state.chat_tx.subscribe();
    let VoiceChannelFeed {
        rx: mut voice_channels_rx,
        mut occupied,
    } = voice_channels;
    let PresenceFeed {
        rx: mut presence_rx,
        mut members,
    } = presence;
    let mut voice_channels_open = true;
    let mut presence_open = true;
    let mut channels_open = true;
    let bridge_state = Arc::clone(&state);
    let bridge_sfu = Arc::clone(&state.sfu);
    let bridge_conn = conn.clone();
    let bridge_user_id = user.id.clone();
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
                    let updates = match update {
                        Ok(update) => vec![update],
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "presence subscriber lagged; resending all members");
                            // Subscribe before reading the roster again, as at auth.
                            presence_rx = bridge_state.roster.subscribe();
                            match build_user_list(&bridge_state, None).await {
                                Ok(users) => resync_members(&members, users),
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
                    for update in updates {
                        let (payload, we_left) = match update {
                            MemberUpdate::Updated(user) => {
                                members.insert(user.id.clone());
                                (server_envelope::Payload::UserUpdated(user), false)
                            }
                            MemberUpdate::Left { user_id } => {
                                members.remove(&user_id);
                                let we_left = user_id == bridge_user_id;
                                let left = MemberLeft { user_id };
                                (server_envelope::Payload::MemberLeft(left), we_left)
                            }
                        };
                        let envelope = ServerEnvelope {
                            reply_to: 0,
                            payload: Some(payload),
                        };
                        if event_outbound_tx.send(envelope).await.is_err() {
                            return;
                        }
                        if we_left {
                            // Our user left, here or on another connection, and is no longer a
                            // member. The client should close the connection when it reads that.
                            let _ = tokio::time::timeout(
                                LEFT_SERVER_CLOSE_GRACE,
                                bridge_conn.closed(),
                            )
                            .await;
                            info!(
                                connection_id,
                                user_id = %bridge_user_id,
                                "closing the connection of a member who left"
                            );
                            bridge_conn.close(0u32.into(), b"left server");
                            return;
                        }
                    }
                }
                changed = channels_rx.changed(), if channels_open => {
                    if changed.is_err() {
                        channels_open = false;
                        continue;
                    }
                    let channels = channels_rx.borrow_and_update().clone();
                    let envelope = ServerEnvelope {
                        reply_to: 0,
                        payload: Some(server_envelope::Payload::ChannelsUpdated(ChannelList {
                            channels,
                        })),
                    };
                    if event_outbound_tx.send(envelope).await.is_err() {
                        return;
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
                            // The client cannot tell which messages, edits or deletions it
                            // missed. Reconnecting makes it load the history again.
                            warn!(
                                connection_id,
                                user_id = %bridge_user_id,
                                skipped,
                                "chat event subscriber lagged; closing the connection"
                            );
                            bridge_conn.close(0u32.into(), b"fell behind on events");
                            break;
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
    let ctx = ControlSessionCtx {
        outbound_tx: &outbound_tx,
        voice_ev_tx: &voice_ev_tx,
        video_tx: &video_tx,
        sink: &sink,
        connection_id,
        user: &user,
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

/// A user who passed the handshake, plus their subscription to voice channel changes.
struct Authenticated {
    user: UserRow,
    capabilities: Option<ClientCapabilities>,
    voice_channels: VoiceChannelFeed,
    presence: PresenceFeed,
    /// Channel list changes after the channels sent in `AuthSuccess`.
    channels_rx: watch::Receiver<Vec<ChannelInfo>>,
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

/// Presence, profile and membership updates after the member list sent in `AuthSuccess`.
struct PresenceFeed {
    rx: broadcast::Receiver<MemberUpdate>,
    /// Members the client was last told about.
    members: HashSet<String>,
}

/// Updates that bring a client that last saw `members` in step with `users`, the full member
/// list: every member, plus a [`MemberUpdate::Left`] for each one who left meanwhile.
fn resync_members(members: &HashSet<String>, users: Vec<UserInfo>) -> Vec<MemberUpdate> {
    let current: HashSet<&str> = users.iter().map(|u| u.id.as_str()).collect();
    let left: Vec<MemberUpdate> = members
        .iter()
        .filter(|id| !current.contains(id.as_str()))
        .map(|id| MemberUpdate::Left {
            user_id: id.clone(),
        })
        .collect();
    users
        .into_iter()
        .map(MemberUpdate::Updated)
        .chain(left)
        .collect()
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
    let capabilities = sanitize_capabilities(hello.capabilities);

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
                    "joining the server requires a valid invite code",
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

    // 3. Build initial snapshot (channels + user roster with live presence). Subscribe to channel
    // changes first so none falls between the snapshot and the subscription.
    let channels_rx = state.channels.subscribe();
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

    let members = users.iter().map(|u| u.id.clone()).collect();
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
        capabilities,
        voice_channels: VoiceChannelFeed {
            rx: voice_channels_rx,
            occupied,
        },
        presence: PresenceFeed {
            rx: presence_rx,
            members,
        },
        channels_rx,
    }))
}

/// How a control stream ended, other than by an error.
enum SessionEnd {
    /// The client finished the stream or the connection is going away.
    Closed,
    /// The client left the server, and the reply saying so is queued.
    LeftServer,
}

struct ControlSessionCtx<'a> {
    outbound_tx: &'a mpsc::Sender<ServerEnvelope>,
    voice_ev_tx: &'a mpsc::Sender<VoiceRoomEvent>,
    video_tx: &'a mpsc::Sender<ViewerVideoMessage>,
    sink: &'a Arc<dyn DatagramSink>,
    connection_id: u64,
    user: &'a UserRow,
    capabilities: Option<&'a ClientCapabilities>,
    state: &'a ServerState,
}

async fn control_loop(
    recv: &mut quinn::RecvStream,
    ctx: &ControlSessionCtx<'_>,
) -> Result<SessionEnd, FramingError> {
    let ControlSessionCtx {
        outbound_tx,
        voice_ev_tx,
        video_tx,
        sink,
        connection_id,
        user,
        capabilities,
        state,
    } = *ctx;
    loop {
        let envelope: ClientEnvelope = match read_proto(recv).await {
            Ok(env) => env,
            Err(FramingError::UnexpectedEof) => return Ok(SessionEnd::Closed),
            Err(e) => return Err(e),
        };

        let reply_to = envelope.request_id;
        let mut left_server = false;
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
                Err(e) => db_err_payload(&user.id, "list channels", e),
            },

            Some(client_envelope::Payload::CreateChannel(req)) => {
                if !is_admin_or_owner(user.role) {
                    warn!(user_id = %user.id, "non-admin attempted to create channel");
                    error_payload("FORBIDDEN", "only admins and owners can create channels")
                } else {
                    let kind = ChannelKind::try_from(req.kind).unwrap_or(ChannelKind::ChannelText);
                    match state
                        .channels
                        .create(&req.name, kind, req.bitrate_cap_kbps)
                        .await
                    {
                        Ok(ch) => {
                            info!(user_id = %user.id, channel_id = %ch.id, name = %ch.name, ?kind, "channel created");
                            server_envelope::Payload::CreateChannel(CreateChannelResponse {
                                channel: Some(ch.to_wire()),
                            })
                        }
                        Err(e) => channel_err_payload(&user.id, e),
                    }
                }
            }

            Some(client_envelope::Payload::UpdateChannel(req)) => {
                if !is_admin_or_owner(user.role) {
                    warn!(user_id = %user.id, channel_id = %req.channel_id, "non-admin attempted to change channel");
                    error_payload("FORBIDDEN", "only admins and owners can change channels")
                } else {
                    let update = ChannelUpdate {
                        name: req.name,
                        bitrate_cap_kbps: req.bitrate_cap_kbps,
                        position: req.position,
                    };
                    match state.channels.update(&req.channel_id, update).await {
                        Ok(ch) => {
                            info!(
                                user_id = %user.id,
                                channel_id = %ch.id,
                                name = %ch.name,
                                position = ch.position,
                                bitrate_cap_kbps = ch.bitrate_cap_kbps,
                                "channel changed"
                            );
                            server_envelope::Payload::UpdateChannel(UpdateChannelResponse {
                                channel: Some(ch.to_wire()),
                            })
                        }
                        Err(e) => channel_err_payload(&user.id, e),
                    }
                }
            }

            Some(client_envelope::Payload::DeleteChannel(req)) => {
                if !is_admin_or_owner(user.role) {
                    warn!(user_id = %user.id, channel_id = %req.channel_id, "non-admin attempted to delete channel");
                    error_payload("FORBIDDEN", "only admins and owners can delete channels")
                } else {
                    match state.channels.delete(&req.channel_id).await {
                        Ok(ch) => {
                            let removed_from_voice = if ch.kind == ChannelKind::ChannelVoice {
                                state.sfu.close_voice_room(&ch.id).await
                            } else {
                                0
                            };
                            info!(
                                user_id = %user.id,
                                channel_id = %ch.id,
                                name = %ch.name,
                                removed_from_voice,
                                "channel deleted"
                            );
                            server_envelope::Payload::DeleteChannel(DeleteChannelResponse {})
                        }
                        Err(e) => channel_err_payload(&user.id, e),
                    }
                }
            }

            Some(client_envelope::Payload::SetAvatar(req)) => {
                match set_avatar(&state.blobs, &state.db, &user.id, req.image_hash.as_deref()).await
                {
                    Ok(change) => {
                        if change.changed {
                            info!(user_id = %user.id, avatar = ?change.avatar_hash, "avatar changed");
                            state
                                .roster
                                .set_avatar(&user.id, change.avatar_hash.clone())
                                .await;
                        }
                        server_envelope::Payload::SetAvatar(SetAvatarResponse {
                            avatar_hash: change.avatar_hash,
                        })
                    }
                    Err(e) => avatar_err_payload(&user.id, e),
                }
            }

            Some(client_envelope::Payload::LeaveServer(_)) => {
                match state.db.leave_server(&user.id).await {
                    Ok(()) => {
                        info!(user_id = %user.id, connection_id, "member left the server");
                        state.roster.member_left(&user.id).await;
                        left_server = true;
                        server_envelope::Payload::LeaveServer(LeaveServerResponse {})
                    }
                    Err(LeaveServerError::LastOwner) => {
                        warn!(user_id = %user.id, "refused to let the server's last owner leave");
                        error_payload(
                            "FORBIDDEN",
                            "the server's last owner cannot leave; invite another owner first",
                        )
                    }
                    Err(LeaveServerError::Sqlx(e)) => db_err_payload(&user.id, "leave server", e),
                }
            }

            Some(client_envelope::Payload::ListUsers(_)) => {
                match build_user_list(state, None).await {
                    Ok(users) => server_envelope::Payload::ListUsers(ListUsersResponse { users }),
                    Err(e) => db_err_payload(&user.id, "list users", e),
                }
            }

            Some(client_envelope::Payload::CreateInvite(req)) => {
                // Everyone can invite people, but not into a higher role than their own.
                let requested_role = Role::try_from(req.role).unwrap_or(Role::Member);
                if !can_invite_as(user.role, requested_role) {
                    warn!(
                        user_id = %user.id,
                        role = ?user.role,
                        ?requested_role,
                        "refused an invite for a higher role than the inviter's"
                    );
                    error_payload(
                        "FORBIDDEN",
                        "you can only invite people as members or your own role",
                    )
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
                        Ok(inv) => server_envelope::Payload::CreateInvite(CreateInviteResponse {
                            code: inv.code,
                            role: inv.role as i32,
                            max_uses: inv.max_uses,
                            expires_at_ms: inv.expires_at_ms,
                            public_host: state.public_host.clone(),
                            public_port: u32::from(state.public_port),
                        }),
                        Err(e) => db_err_payload(&user.id, "create invite", e),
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
                                    capabilities: capabilities.cloned(),
                                    sink: Arc::clone(sink),
                                    events_tx: voice_ev_tx.clone(),
                                    video_tx: video_tx.clone(),
                                },
                            )
                            .await;
                        // A channel deleted between the lookup and the join has had its room
                        // closed already, so this join would leave us in a room nobody can see.
                        if matches!(
                            state.db.find_channel_by_id(&outcome.channel_id).await,
                            Ok(None)
                        ) {
                            state.sfu.leave_voice(&user.id, connection_id).await;
                            warn!(user_id = %user.id, channel_id = %outcome.channel_id, "voice channel was deleted while joining");
                            error_payload("NOT_FOUND", "voice channel does not exist")
                        } else {
                            server_envelope::Payload::JoinVoice(JoinVoiceResponse {
                                channel_id: outcome.channel_id,
                                assigned_voice_track_id: outcome.assigned_voice_track_id,
                                participants: outcome.participants,
                                active_streams: outcome.active_streams,
                                active_speaker_user_ids: outcome.active_speaker_user_ids,
                            })
                        }
                    }
                    Ok(Some(_)) => {
                        warn!(user_id = %user.id, channel_id = %req.channel_id, "attempted to join non-voice channel");
                        error_payload("INVALID_ARGUMENT", "target channel is not a voice channel")
                    }
                    Ok(None) => {
                        warn!(user_id = %user.id, channel_id = %req.channel_id, "attempted to join unknown channel");
                        error_payload("NOT_FOUND", "voice channel does not exist")
                    }
                    Err(e) => db_err_payload(&user.id, "join voice", e),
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
                // Keeps the attached blobs from being swept before the message refers to them.
                let pin = if req.attachments.is_empty() {
                    None
                } else {
                    Some(state.blobs.pin().await)
                };
                let created =
                    match resolve_attachments(&state.blobs, &state.db, &req.attachments).await {
                        Ok(attachments) => {
                            state
                                .db
                                .create_message(
                                    &req.channel_id,
                                    &user.id,
                                    &req.content,
                                    req.reply_to_id.as_deref(),
                                    &attachments,
                                )
                                .await
                        }
                        Err(e) => Err(e),
                    };
                drop(pin);
                match created {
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
            return Ok(SessionEnd::Closed);
        }
        if left_server {
            return Ok(SessionEnd::LeftServer);
        }
    }
}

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

/// Logs a failed database query behind `request` and answers with a generic error, so the
/// client never sees SQLite's messages.
fn db_err_payload(
    user_id: &str,
    request: &'static str,
    err: impl std::fmt::Display,
) -> server_envelope::Payload {
    warn!(%user_id, request, error = %err, "database query failed");
    error_payload("INTERNAL", "internal database error")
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

fn channel_err_payload(user_id: &str, err: ChannelError) -> server_envelope::Payload {
    match err {
        ChannelError::NotFound => error_payload("NOT_FOUND", "channel does not exist"),
        ChannelError::InvalidArgument(msg) => {
            debug!(%user_id, reason = %msg, "rejected channel change");
            error_payload("INVALID_ARGUMENT", msg)
        }
        ChannelError::Internal(e) => {
            warn!(%user_id, error = %e, "channel change failed");
            error_payload("INTERNAL", "internal database error")
        }
    }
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
        ChatDbError::Internal(e) => {
            warn!(%user_id, error = %e, "chat storage error");
            error_payload("INTERNAL", "internal storage error")
        }
    }
}

fn avatar_err_payload(user_id: &str, err: AvatarError) -> server_envelope::Payload {
    match err {
        AvatarError::InvalidHash(msg) => {
            debug!(%user_id, reason = %msg, "rejected avatar image hash");
            error_payload("INVALID_ARGUMENT", format!("image: {msg}"))
        }
        AvatarError::NotUploaded => error_payload("NOT_FOUND", "the image was not uploaded"),
        AvatarError::NotAnImage => {
            debug!(%user_id, "rejected avatar that is not an image");
            error_payload(
                "INVALID_ARGUMENT",
                "the avatar must be a PNG, JPEG, GIF or WebP image",
            )
        }
        AvatarError::QuotaExceeded => {
            warn!(%user_id, "no room under the blob quota for an avatar");
            error_payload("QUOTA_EXCEEDED", "the server has no room for more files")
        }
        AvatarError::Internal(e) => {
            warn!(%user_id, error = %e, "failed to set an avatar");
            error_payload("INTERNAL", "internal storage error")
        }
    }
}

/// Filters and deduplicates a client's advertised codec lists so untrusted handshakes cannot
/// bloat relayed `VoiceParticipant` snapshots with duplicates or unknown enum values.
fn sanitize_capabilities(caps: Option<ClientCapabilities>) -> Option<ClientCapabilities> {
    let caps = caps?;
    let dedup_codecs = |raw: Vec<i32>| -> Vec<i32> {
        let mut out = Vec::with_capacity(3);
        for value in raw {
            if VideoCodec::try_from(value).is_ok() && !out.contains(&value) {
                out.push(value);
            }
        }
        out
    };
    Some(ClientCapabilities {
        supported_video_decoders: dedup_codecs(caps.supported_video_decoders),
        supported_video_encoders: dedup_codecs(caps.supported_video_encoders),
        max_audio_bitrate_kbps: caps.max_audio_bitrate_kbps,
    })
}

fn is_valid_display_name(name: &str) -> bool {
    let len = name.chars().count();
    (1..=32).contains(&len)
}

fn is_admin_or_owner(role: Role) -> bool {
    matches!(role, Role::Admin | Role::Owner)
}

/// Whether someone with `inviter`'s role may create an invite that grants `invited`: anyone can
/// invite members, admins can also invite admins, and only owners can invite owners.
fn can_invite_as(inviter: Role, invited: Role) -> bool {
    match invited {
        Role::Member => true,
        Role::Admin => is_admin_or_owner(inviter),
        Role::Owner => inviter == Role::Owner,
    }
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

    #[test]
    fn invites_never_grant_a_higher_role_than_the_inviters() {
        use entmoot_proto::wire::Role::{Admin, Member, Owner};
        assert!(can_invite_as(Member, Member));
        assert!(!can_invite_as(Member, Admin));
        assert!(!can_invite_as(Member, Owner));
        assert!(can_invite_as(Admin, Member));
        assert!(can_invite_as(Admin, Admin));
        assert!(!can_invite_as(Admin, Owner));
        assert!(can_invite_as(Owner, Owner));
    }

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

    fn member(id: &str) -> UserInfo {
        UserInfo {
            id: id.to_string(),
            ..UserInfo::default()
        }
    }

    #[test]
    fn member_resync_resends_members_and_reports_who_left() {
        let members: HashSet<String> = ["alice".to_string(), "bob".to_string()].into();
        let updates = resync_members(&members, vec![member("alice"), member("carol")]);
        assert_eq!(
            updates,
            vec![
                MemberUpdate::Updated(member("alice")),
                MemberUpdate::Updated(member("carol")),
                MemberUpdate::Left {
                    user_id: "bob".to_string()
                },
            ]
        );
    }

    #[test]
    fn sanitize_capabilities_deduplicates_and_drops_unknown_codecs() {
        assert_eq!(sanitize_capabilities(None), None);
        let cleaned = sanitize_capabilities(Some(ClientCapabilities {
            supported_video_decoders: vec![
                VideoCodec::Av1 as i32,
                99,
                VideoCodec::Av1 as i32,
                VideoCodec::H264 as i32,
                -1,
            ],
            supported_video_encoders: vec![VideoCodec::Hevc as i32, VideoCodec::Hevc as i32, 42],
            max_audio_bitrate_kbps: 510,
        }))
        .unwrap();
        assert_eq!(
            cleaned.supported_video_decoders,
            vec![VideoCodec::Av1 as i32, VideoCodec::H264 as i32]
        );
        assert_eq!(
            cleaned.supported_video_encoders,
            vec![VideoCodec::Hevc as i32]
        );
        assert_eq!(cleaned.max_audio_bitrate_kbps, 510);
    }
}
