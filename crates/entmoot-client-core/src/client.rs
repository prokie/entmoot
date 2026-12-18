//! Authenticated QUIC control session and media datagram I/O for a headless Entmoot client.

mod chat;
mod media;
mod server;
mod voice;

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use entmoot_net::NetError;
use entmoot_net::framing::{FramingError, read_proto, write_proto};
use entmoot_net::tls::{TlsTrustMode, peer_leaf_fingerprint};
use entmoot_net::transport::{
    build_bulk_client_config, build_client_config, create_client_endpoint,
};
use entmoot_proto::auth::AUTH_NONCE_LEN;
use entmoot_proto::cert::CertFingerprint;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::media::{AudioPacketHeader, MediaHeaderError};
use entmoot_proto::wire::{
    AuthErrorCode, BulkAttachRequest, BulkAttachResponse, ChannelInfo, ChatEvent, ClientAuth,
    ClientCapabilities, ClientEnvelope, ClientHello, Ping, ReadStateInfo, ServerAuthResponse,
    ServerChallenge, ServerEnvelope, SoundboardSoundInfo, UserInfo, VoiceChannelParticipants,
    VoiceRoomEvent, client_envelope, server_auth_response, server_envelope,
};
use entmoot_proto::{BULK_ATTACH_TOKEN_LEN, PROTOCOL_VERSION};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::blobs::BlobTransport;
use crate::identity::ClientIdentity;

pub use self::chat::MessagePage;
pub use self::media::{
    PendingGopStream, VideoGopReceiver, VideoGopSender, VideoStreamTransport,
    VoiceDatagramTransport,
};
pub use self::server::ChannelChanges;

/// Asynchronous server-pushed events delivered over the control stream (`reply_to == 0`).
#[derive(Debug, Clone)]
pub enum ServerEvent {
    /// Voice channel membership or mute/deafen state change.
    VoiceRoom(VoiceRoomEvent),
    /// Real-time text chat creation, edit, deletion, or reaction update.
    Chat(ChatEvent),
    /// Someone joined, left, muted or deafened in a voice channel (sent whether or not this
    /// client is in voice).
    VoiceChannelParticipants(VoiceChannelParticipants),
    /// A member came online, went offline, joined the server or changed their profile.
    UserUpdated(UserInfo),
    /// A member left the server or was removed from it. When that is our own user (who left on
    /// another connection, or was removed), the server closes this connection soon.
    MemberLeft {
        /// Who left.
        user_id: String,
        /// The Admin or Owner who removed them, if they did not leave by themselves.
        removed_by: Option<String>,
        /// Whether they were banned.
        banned: bool,
    },
    /// A channel was created, changed or deleted; the complete new channel list.
    ChannelsUpdated(Vec<ChannelInfo>),
    /// The server's avatar was set or removed.
    ServerAvatarUpdated(Option<String>),
    /// A soundboard clip was added or deleted; the complete new soundboard list.
    SoundboardUpdated(Vec<SoundboardSoundInfo>),
}

/// Errors returned while connecting, authenticating, issuing RPCs, or exchanging media datagrams.
#[derive(Debug, Error)]
pub enum ClientError {
    /// Failed to resolve server hostname or bind local UDP socket.
    #[error("network address error: {0}")]
    Io(#[from] std::io::Error),
    /// QUIC/TLS configuration failed.
    #[error("transport configuration error: {0}")]
    Net(#[from] NetError),
    /// Could not initiate QUIC connection.
    #[error("QUIC connect error: {0}")]
    Connect(#[from] quinn::ConnectError),
    /// Active QUIC connection failed (including TLS fingerprint rejection).
    #[error("QUIC connection error: {0}")]
    Connection(#[from] quinn::ConnectionError),
    /// Stream framing or Protobuf decode failed.
    #[error("framing error: {0}")]
    Framing(#[from] FramingError),
    /// QUIC datagram send error.
    #[error("QUIC datagram send error: {0}")]
    DatagramSend(#[from] quinn::SendDatagramError),
    /// QUIC unidirectional media stream write failed.
    #[error("QUIC stream write error: {0}")]
    StreamWrite(#[from] quinn::WriteError),
    /// QUIC unidirectional media stream read failed.
    #[error("QUIC stream read error: {0}")]
    StreamRead(#[from] quinn::ReadError),
    /// Video frame header `payload_len` did not match the supplied payload slice.
    #[error("video frame payload length mismatch: header declares {expected}, got {actual}")]
    VideoFrameLengthMismatch {
        /// Byte count declared in [`entmoot_proto::media::VideoFrameHeader::payload_len`].
        expected: usize,
        /// Actual slice length supplied by caller.
        actual: usize,
    },
    /// Received malformed binary media packet header.
    #[error("malformed media header: {0}")]
    MediaHeader(#[from] MediaHeaderError),
    /// Server did not present a readable peer certificate.
    #[error("server certificate missing on established QUIC connection")]
    MissingServerCertificate,
    /// The server's authentication challenge nonce had the wrong length.
    #[error("server auth nonce is {0} bytes, expected {expected}", expected = AUTH_NONCE_LEN)]
    InvalidChallengeNonce(usize),
    /// Server rejected the authentication handshake.
    #[error("authentication rejected ({code:?}): {message}")]
    AuthRejected {
        /// Structured error code returned by the server.
        code: AuthErrorCode,
        /// Human-readable rejection reason.
        message: String,
    },
    /// Server rejected an authenticated control RPC.
    #[error("server rejected request ({code}): {message}")]
    ServerRejected {
        /// Machine-readable error code (e.g. `FORBIDDEN`).
        code: String,
        /// Human-readable error message.
        message: String,
    },
    /// Server closed the control stream before replying to an in-flight RPC.
    #[error("control stream closed while awaiting server reply")]
    Disconnected,
    /// A QUIC stream was used after it was finished or reset.
    #[error("QUIC stream already closed: {0}")]
    StreamClosed(#[from] quinn::ClosedStream),
    /// The server did not answer or make progress in time.
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    /// A downloaded blob's bytes do not hash to the requested hash.
    #[error("downloaded blob does not match its hash")]
    BlobHashMismatch,

    /// A downloaded or pasted image could not be decoded.
    #[error("image could not be decoded: {0}")]
    ImageDecode(#[from] image::ImageError),
    /// A blob download ended with a different number of bytes than announced.
    #[error("blob download announced {expected} bytes but delivered {received}")]
    BlobSizeMismatch {
        /// Bytes the server announced.
        expected: u64,
        /// Bytes received.
        received: u64,
    },
    /// Server sent a reply that did not match the pending request.
    #[error("unexpected response from server: {0}")]
    UnexpectedResponse(String),
}

/// Maximum time an authenticated control RPC waits for a server reply.
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
/// Maximum time [`ClientSession::close`] waits for the local UDP endpoint to drain.
const CLOSE_IDLE_TIMEOUT: Duration = Duration::from_millis(500);

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<ServerEnvelope>>>>;

pub(super) fn payload_variant_name(payload: &server_envelope::Payload) -> &'static str {
    use server_envelope::Payload as P;
    match payload {
        P::Pong(_) => "Pong",
        P::Error(_) => "Error",
        P::ListChannels(_) => "ListChannelsResponse",
        P::CreateChannel(_) => "CreateChannelResponse",
        P::ListUsers(_) => "ListUsersResponse",
        P::CreateInvite(_) => "CreateInviteResponse",
        P::JoinVoice(_) => "JoinVoiceResponse",
        P::LeaveVoice(_) => "LeaveVoiceResponse",
        P::SetVoiceState(_) => "SetVoiceStateResponse",
        P::VoiceEvent(_) => "VoiceRoomEvent",
        P::SendMessage(_) => "SendMessageResponse",
        P::ListMessages(_) => "ListMessagesResponse",
        P::EditMessage(_) => "EditMessageResponse",
        P::DeleteMessage(_) => "DeleteMessageResponse",
        P::ToggleReaction(_) => "ToggleReactionResponse",
        P::MarkRead(_) => "MarkReadResponse",
        P::ChatEvent(_) => "ChatEvent",
        P::StartVideoStream(_) => "StartVideoStreamResponse",
        P::StopVideoStream(_) => "StopVideoStreamResponse",
        P::SubscribeVideo(_) => "SubscribeVideoResponse",
        P::UnsubscribeVideo(_) => "UnsubscribeVideoResponse",
        P::VoiceChannelParticipants(_) => "VoiceChannelParticipants",
        P::UserUpdated(_) => "UserUpdated",
        P::UpdateChannel(_) => "UpdateChannelResponse",
        P::DeleteChannel(_) => "DeleteChannelResponse",
        P::ChannelsUpdated(_) => "ChannelsUpdated",
        P::LeaveServer(_) => "LeaveServerResponse",
        P::MemberLeft(_) => "MemberLeft",
        P::SetAvatar(_) => "SetAvatarResponse",
        P::KickFromVoice(_) => "KickFromVoiceResponse",
        P::MoveVoiceUser(_) => "MoveVoiceUserResponse",
        P::RemoveMember(_) => "RemoveMemberResponse",
        P::SetMemberRole(_) => "SetMemberRoleResponse",
        P::ListInvites(_) => "ListInvitesResponse",
        P::RevokeInvite(_) => "RevokeInviteResponse",
        P::ListBans(_) => "ListBansResponse",
        P::Unban(_) => "UnbanResponse",
        P::SetServerAvatar(_) => "SetServerAvatarResponse",
        P::ServerAvatarUpdated(_) => "ServerAvatarUpdated",
        P::SetDisplayName(_) => "SetDisplayNameResponse",
        P::CreateSoundboardSound(_) => "CreateSoundboardSoundResponse",
        P::DeleteSoundboardSound(_) => "DeleteSoundboardSoundResponse",
        P::PlaySoundboardSound(_) => "PlaySoundboardSoundResponse",
        P::SoundboardUpdated(_) => "SoundboardUpdated",
        P::RenameSoundboardSound(_) => "RenameSoundboardSoundResponse",
        P::SetSoundboardSoundEmoji(_) => "SetSoundboardSoundEmojiResponse",
        P::SearchMessages(_) => "SearchMessagesResponse",
    }
}

pub(super) fn unexpected_response(expected: &str, other: &server_envelope::Payload) -> ClientError {
    ClientError::UnexpectedResponse(format!(
        "expected {expected}, got {}",
        payload_variant_name(other)
    ))
}

async fn write_control_proto(
    send: &mut quinn::SendStream,
    envelope: &ClientEnvelope,
) -> Result<(), ClientError> {
    tokio::time::timeout(RPC_TIMEOUT, write_proto(send, envelope))
        .await
        .map_err(|_| ClientError::Timeout("control stream write"))??;
    Ok(())
}

/// Removes an in-flight RPC entry from [`PendingMap`] if the request is cancelled, times out,
/// or fails while writing.
struct PendingGuard<'a> {
    pending: &'a PendingMap,
    request_id: u64,
    armed: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.request_id);
        }
    }
}

/// Server-reported primary-connection packet counters updated from `Pong` frames.
#[derive(Default)]
struct DownlinkCounters {
    sent_packets: u64,
    lost_packets: u64,
    sample_seq: u64,
}

/// Live authenticated session with a single self-hosted Entmoot server.
pub struct ClientSession {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
    bulk_connection: Option<quinn::Connection>,
    downlink: Arc<std::sync::Mutex<DownlinkCounters>>,
    send: quinn::SendStream,
    pending: PendingMap,
    event_rx: mpsc::Receiver<ServerEvent>,
    reader_task: JoinHandle<()>,
    next_request_id: u64,
    server_fingerprint: CertFingerprint,
    server_name: String,
    server_avatar_hash: Option<String>,
    self_user: UserInfo,
    initial_channels: Vec<ChannelInfo>,
    initial_users: Vec<UserInfo>,
    initial_read_states: Vec<ReadStateInfo>,
    initial_voice_channels: Vec<VoiceChannelParticipants>,
    initial_soundboard_sounds: Vec<SoundboardSoundInfo>,
}

impl ClientSession {
    /// Connects to an Entmoot server described by an [`InviteUri`], verifies its TLS identity
    /// (TOFU SHA-256 fingerprint pinning or WebPKI), and completes Ed25519 challenge-response auth.
    pub async fn connect(
        uri: &InviteUri,
        identity: &ClientIdentity,
        display_name: &str,
        capabilities: ClientCapabilities,
    ) -> Result<Self, ClientError> {
        let addrs = resolve_socket_addrs(uri).await?;
        let trust = match uri.fingerprint() {
            Some(fp) => TlsTrustMode::Pinned(fp),
            None => TlsTrustMode::WebPki,
        };
        let client_cfg = build_client_config(trust)?;

        let mut v4_endpoint: Option<quinn::Endpoint> = None;
        let mut v6_endpoint: Option<quinn::Endpoint> = None;
        let mut last_err: Option<ClientError> = None;
        let mut connected = None;

        for addr in addrs {
            let endpoint = match addr.ip() {
                IpAddr::V4(_) => {
                    if let Some(ep) = v4_endpoint.as_ref() {
                        ep
                    } else {
                        let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);
                        v4_endpoint.insert(create_client_endpoint(bind)?)
                    }
                }
                IpAddr::V6(_) => {
                    if let Some(ep) = v6_endpoint.as_ref() {
                        ep
                    } else {
                        let bind = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0);
                        v6_endpoint.insert(create_client_endpoint(bind)?)
                    }
                }
            };
            match endpoint.connect_with(client_cfg.clone(), addr, uri.host()) {
                Ok(connecting) => match connecting.await {
                    Ok(connection) => {
                        let chosen_ep = match addr.ip() {
                            IpAddr::V4(_) => v4_endpoint.take().expect("v4 endpoint created"),
                            IpAddr::V6(_) => v6_endpoint.take().expect("v6 endpoint created"),
                        };
                        connected = Some((chosen_ep, addr, connection));
                        break;
                    }
                    Err(e) => {
                        let err = ClientError::Connection(e);
                        if is_fatal_connect_error(&err) {
                            return Err(err);
                        }
                        debug!(%addr, error = %err, "QUIC connect attempt failed; trying next address");
                        last_err = Some(err);
                    }
                },
                Err(e) => {
                    let err = ClientError::Connect(e);
                    debug!(%addr, error = %err, "failed to start QUIC connect; trying next address");
                    last_err = Some(err);
                }
            }
        }

        let (endpoint, remote_addr, connection) = match connected {
            Some(parts) => parts,
            None => {
                return Err(last_err.unwrap_or_else(|| {
                    ClientError::Io(std::io::Error::new(
                        std::io::ErrorKind::AddrNotAvailable,
                        format!("no reachable addresses for {}", uri.socket_host_port()),
                    ))
                }));
            }
        };

        let server_fingerprint =
            peer_leaf_fingerprint(&connection).ok_or(ClientError::MissingServerCertificate)?;

        let (mut send, mut recv) = connection.open_bi().await?;

        // 1. Send ClientHello
        write_proto(
            &mut send,
            &ClientHello {
                protocol_version: PROTOCOL_VERSION,
                capabilities: Some(capabilities),
            },
        )
        .await?;

        // 2. Receive ServerChallenge and sign (domain || nonce || server_cert_sha256)
        let challenge: ServerChallenge = read_proto(&mut recv).await?;
        let nonce: &[u8; AUTH_NONCE_LEN] = challenge.nonce.as_slice().try_into().map_err(|_| {
            debug!(
                len = challenge.nonce.len(),
                "server sent a malformed auth nonce"
            );
            ClientError::InvalidChallengeNonce(challenge.nonce.len())
        })?;
        let signature = identity.sign_auth_challenge(nonce, &server_fingerprint);

        // 3. Send ClientAuth
        write_proto(
            &mut send,
            &ClientAuth {
                public_key: identity.public_key_bytes().to_vec(),
                signature: signature.to_vec(),
                display_name: display_name.to_string(),
                invite_code: uri.invite_code().map(str::to_string),
            },
        )
        .await?;

        // 4. Read ServerAuthResponse
        let auth_resp: ServerAuthResponse = read_proto(&mut recv).await?;
        match auth_resp.result {
            Some(server_auth_response::Result::Ok(ok)) => {
                let ok = *ok;
                let self_user = ok.self_user.ok_or_else(|| {
                    ClientError::UnexpectedResponse("AuthSuccess missing self_user".into())
                })?;

                let bulk_connection = match ok.bulk_token {
                    Some(token) => {
                        match attach_bulk_connection(
                            &endpoint,
                            trust,
                            remote_addr,
                            uri.host(),
                            token,
                        )
                        .await
                        {
                            Ok(bulk) => {
                                info!(
                                    %remote_addr,
                                    user_id = %self_user.id,
                                    "attached bulk media QUIC connection"
                                );
                                Some(bulk)
                            }
                            Err(e) => {
                                warn!(%remote_addr, user_id = %self_user.id, error = %e, "failed to attach bulk media QUIC connection");
                                connection.close(0u32.into(), b"bulk attach failed");
                                return Err(e);
                            }
                        }
                    }
                    None => None,
                };

                info!(
                    %remote_addr,
                    server_name = %ok.server_name,
                    user_id = %self_user.id,
                    "connected and authenticated to Entmoot server"
                );

                // Spawn background reader task to demux RPC replies (`reply_to > 0`)
                // from server-pushed events (`reply_to == 0`).
                let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
                let downlink = Arc::new(Mutex::new(DownlinkCounters::default()));
                let (event_tx, event_rx) = mpsc::channel(256);
                let reader_pending = Arc::clone(&pending);
                let reader_downlink = Arc::clone(&downlink);
                let reader_conn = connection.clone();
                let reader_bulk = bulk_connection.clone();
                let reader_task = tokio::spawn(async move {
                    let bulk_closed = async {
                        match reader_bulk {
                            Some(ref bulk) => bulk.closed().await,
                            None => std::future::pending().await,
                        }
                    };
                    tokio::pin!(bulk_closed);
                    loop {
                        let env_res = tokio::select! {
                            res = read_proto::<ServerEnvelope>(&mut recv) => res,
                            err = &mut bulk_closed => {
                                if reader_conn.close_reason().is_none() {
                                    warn!(error = %err, "bulk QUIC connection lost; closing primary session");
                                    reader_conn.close(0u32.into(), b"bulk connection lost");
                                }
                                break;
                            }
                        };
                        match env_res {
                            Ok(env) => {
                                if let Some(server_envelope::Payload::Pong(ref pong)) = env.payload
                                    && pong.server_sent_packets > 0
                                {
                                    let mut dl =
                                        reader_downlink.lock().unwrap_or_else(|e| e.into_inner());
                                    dl.sent_packets = pong.server_sent_packets;
                                    dl.lost_packets = pong.server_lost_packets;
                                    dl.sample_seq += 1;
                                }
                                if env.reply_to > 0 {
                                    let tx = reader_pending
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .remove(&env.reply_to);
                                    if let Some(tx) = tx {
                                        let _ = tx.send(env);
                                    }
                                    continue;
                                }
                                match env.payload {
                                    Some(server_envelope::Payload::VoiceEvent(ev)) => {
                                        if event_tx.try_send(ServerEvent::VoiceRoom(ev)).is_err() {
                                            warn!(
                                                "client event queue full; dropped VoiceRoomEvent"
                                            );
                                        }
                                    }
                                    Some(server_envelope::Payload::ChatEvent(ev)) => {
                                        if event_tx.try_send(ServerEvent::Chat(ev)).is_err() {
                                            warn!("client event queue full; dropped ChatEvent");
                                        }
                                    }
                                    Some(server_envelope::Payload::VoiceChannelParticipants(
                                        ev,
                                    )) => {
                                        if event_tx
                                            .try_send(ServerEvent::VoiceChannelParticipants(ev))
                                            .is_err()
                                        {
                                            warn!(
                                                "client event queue full; dropped VoiceChannelParticipants"
                                            );
                                        }
                                    }
                                    Some(server_envelope::Payload::UserUpdated(user)) => {
                                        if event_tx
                                            .try_send(ServerEvent::UserUpdated(user))
                                            .is_err()
                                        {
                                            warn!("client event queue full; dropped UserUpdated");
                                        }
                                    }
                                    Some(server_envelope::Payload::MemberLeft(left)) => {
                                        if event_tx
                                            .try_send(ServerEvent::MemberLeft {
                                                user_id: left.user_id,
                                                removed_by: left.removed_by_user_id,
                                                banned: left.banned,
                                            })
                                            .is_err()
                                        {
                                            warn!("client event queue full; dropped MemberLeft");
                                        }
                                    }
                                    Some(server_envelope::Payload::ChannelsUpdated(list)) => {
                                        if event_tx
                                            .try_send(ServerEvent::ChannelsUpdated(list.channels))
                                            .is_err()
                                        {
                                            warn!(
                                                "client event queue full; dropped ChannelsUpdated"
                                            );
                                        }
                                    }
                                    Some(server_envelope::Payload::ServerAvatarUpdated(ev)) => {
                                        if event_tx
                                            .try_send(ServerEvent::ServerAvatarUpdated(
                                                ev.avatar_hash,
                                            ))
                                            .is_err()
                                        {
                                            warn!(
                                                "client event queue full; dropped ServerAvatarUpdated"
                                            );
                                        }
                                    }
                                    Some(server_envelope::Payload::SoundboardUpdated(list)) => {
                                        if event_tx
                                            .try_send(ServerEvent::SoundboardUpdated(list.sounds))
                                            .is_err()
                                        {
                                            warn!(
                                                "client event queue full; dropped SoundboardUpdated"
                                            );
                                        }
                                    }
                                    _ => {}
                                }
                            }
                            Err(e) => {
                                debug!(error = %e, "client control reader stopped");
                                break;
                            }
                        }
                    }
                    // Fail any pending RPC callers cleanly on disconnect.
                    reader_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                });

                Ok(Self {
                    endpoint,
                    connection,
                    bulk_connection,
                    downlink,
                    send,
                    pending,
                    event_rx,
                    reader_task,
                    next_request_id: 1,
                    server_fingerprint,
                    server_name: ok.server_name,
                    server_avatar_hash: ok.server_avatar_hash,
                    self_user,
                    initial_channels: ok.channels,
                    initial_users: ok.users,
                    initial_read_states: ok.read_states,
                    initial_voice_channels: ok.voice_channels,
                    initial_soundboard_sounds: ok.soundboard_sounds,
                })
            }
            Some(server_auth_response::Result::Err(err)) => {
                let code = AuthErrorCode::try_from(err.code)
                    .unwrap_or(AuthErrorCode::AuthErrorUnspecified);
                warn!(%remote_addr, ?code, message = %err.message, "server rejected authentication");
                connection.close(0u32.into(), b"auth rejected");
                Err(ClientError::AuthRejected {
                    code,
                    message: err.message,
                })
            }
            None => Err(ClientError::UnexpectedResponse(
                "empty ServerAuthResponse".into(),
            )),
        }
    }

    /// Returns the verified SHA-256 fingerprint of the server's leaf TLS certificate.
    pub fn server_fingerprint(&self) -> CertFingerprint {
        self.server_fingerprint
    }

    /// Returns the human-readable name advertised by the server.
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Returns the server's avatar blob hash received in the initial auth snapshot, if any.
    pub fn server_avatar_hash(&self) -> Option<&str> {
        self.server_avatar_hash.as_deref()
    }

    /// Returns the authenticated user's profile.
    pub fn self_user(&self) -> &UserInfo {
        &self.self_user
    }

    /// Returns the channel list received in the initial auth snapshot.
    pub fn initial_channels(&self) -> &[ChannelInfo] {
        &self.initial_channels
    }

    /// Returns the user roster received in the initial auth snapshot.
    pub fn initial_users(&self) -> &[UserInfo] {
        &self.initial_users
    }

    /// Returns the per-channel read markers received in the initial auth snapshot.
    pub fn initial_read_states(&self) -> &[ReadStateInfo] {
        &self.initial_read_states
    }

    /// Returns who was in each occupied voice channel at auth time.
    pub fn initial_voice_channels(&self) -> &[VoiceChannelParticipants] {
        &self.initial_voice_channels
    }

    /// Returns the server's soundboard clips received in the initial auth snapshot.
    pub fn initial_soundboard_sounds(&self) -> &[SoundboardSoundInfo] {
        &self.initial_soundboard_sounds
    }

    /// Awaits the next asynchronous server-pushed [`ServerEvent`], or `None` on disconnect.
    pub async fn next_event(&mut self) -> Option<ServerEvent> {
        self.event_rx.recv().await
    }

    /// Measures control-stream round-trip latency via `Ping`/`Pong`.
    pub async fn ping(&mut self) -> Result<Duration, ClientError> {
        let start = Instant::now();
        let now_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);

        match self
            .request(client_envelope::Payload::Ping(Ping {
                client_time_us: now_us,
            }))
            .await?
        {
            server_envelope::Payload::Pong(pong) if pong.client_time_us == now_us => {
                Ok(start.elapsed())
            }
            other => Err(unexpected_response("Pong", &other)),
        }
    }

    /// Sends a fire-and-forget `Ping` (`request_id = 0`) so the server replies with fresh
    /// downlink packet counters without stalling the caller on a round-trip.
    pub async fn send_ping(&mut self) -> Result<(), ClientError> {
        let now_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        write_control_proto(
            &mut self.send,
            &ClientEnvelope {
                request_id: 0,
                payload: Some(client_envelope::Payload::Ping(Ping {
                    client_time_us: now_us,
                })),
            },
        )
        .await
    }

    /// Returns a cloneable [`VoiceDatagramTransport`] sharing this session's QUIC connection.
    pub fn datagram_transport(&self) -> VoiceDatagramTransport {
        VoiceDatagramTransport {
            connection: self.connection.clone(),
        }
    }

    /// Returns a snapshot of the primary QUIC path (voice datagrams and control RPCs), including
    /// the latest server-reported downlink packet counters.
    pub fn path_telemetry(&self) -> PathTelemetry {
        let mut path = stats_to_path_telemetry(self.connection.stats());
        let dl = self.downlink.lock().unwrap_or_else(|e| e.into_inner());
        if dl.sample_seq > 0 {
            path.downlink_sent_packets = dl.sent_packets;
            path.downlink_lost_packets = dl.lost_packets;
            path.downlink_sample_seq = dl.sample_seq;
        }
        path
    }

    /// Returns whether a dedicated secondary QUIC connection is attached for video and blobs.
    pub fn has_bulk_connection(&self) -> bool {
        self.bulk_connection.is_some()
    }

    /// Returns a snapshot of the secondary bulk-media QUIC path (video and blobs), if attached.
    pub fn bulk_path_telemetry(&self) -> Option<PathTelemetry> {
        self.bulk_connection
            .as_ref()
            .map(|c| stats_to_path_telemetry(c.stats()))
    }

    fn bulk_or_primary(&self) -> quinn::Connection {
        self.bulk_connection
            .as_ref()
            .unwrap_or(&self.connection)
            .clone()
    }

    /// Returns a cloneable [`BlobTransport`] for uploads and downloads, routed over the bulk
    /// connection when attached.
    pub fn blob_transport(&self) -> BlobTransport {
        BlobTransport::new(self.bulk_or_primary())
    }

    /// Returns a cloneable [`VideoStreamTransport`] for video GOP streams, routed over the bulk
    /// connection when attached.
    pub fn video_transport(&self) -> VideoStreamTransport {
        VideoStreamTransport {
            connection: self.bulk_or_primary(),
        }
    }

    /// Sends an encoded audio frame as an unreliable QUIC datagram (RFC 9221).
    pub fn send_audio_datagram(
        &self,
        header: AudioPacketHeader,
        opus_payload: &[u8],
    ) -> Result<(), ClientError> {
        media::send_audio_datagram_on(&self.connection, header, opus_payload)
    }

    /// Receives the next audio datagram from the SFU, returning its parsed header and payload slice.
    pub async fn recv_audio_datagram(&self) -> Result<(AudioPacketHeader, Bytes), ClientError> {
        media::recv_audio_datagram_on(&self.connection).await
    }

    /// Queues a QUIC `CONNECTION_CLOSE` frame without waiting for the endpoint to finish draining.
    ///
    /// Call [`Self::close`] afterward to abort the reader task and flush the endpoint.
    pub fn initiate_close(&mut self) {
        let _ = self.send.finish();
        self.connection.close(0u32.into(), b"client disconnect");
        if let Some(bulk) = &self.bulk_connection {
            bulk.close(0u32.into(), b"client disconnect");
        }
    }

    /// Gracefully closes the QUIC session and releases the local UDP endpoint.
    pub async fn close(mut self) {
        info!(user_id = %self.self_user.id, "closing Entmoot client session");
        self.initiate_close();
        self.reader_task.abort();
        let _ = tokio::time::timeout(CLOSE_IDLE_TIMEOUT, self.endpoint.wait_idle()).await;
    }

    async fn request(
        &mut self,
        payload: client_envelope::Payload,
    ) -> Result<server_envelope::Payload, ClientError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;

        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(request_id, tx);
        let mut guard = PendingGuard {
            pending: &self.pending,
            request_id,
            armed: true,
        };

        write_control_proto(
            &mut self.send,
            &ClientEnvelope {
                request_id,
                payload: Some(payload),
            },
        )
        .await?;

        let reply = match tokio::time::timeout(RPC_TIMEOUT, rx).await {
            Ok(Ok(reply)) => {
                guard.armed = false;
                reply
            }
            Ok(Err(_)) => {
                guard.armed = false;
                return Err(ClientError::Disconnected);
            }
            Err(_) => {
                warn!(request_id, "RPC timed out waiting for server reply");
                return Err(ClientError::Timeout("server RPC reply"));
            }
        };
        match reply.payload {
            Some(server_envelope::Payload::Error(err)) => {
                warn!(code = %err.code, message = %err.message, "server rejected RPC");
                Err(ClientError::ServerRejected {
                    code: err.code,
                    message: err.message,
                })
            }
            Some(payload) => Ok(payload),
            None => Err(ClientError::UnexpectedResponse(
                "empty ServerEnvelope payload".into(),
            )),
        }
    }
}

impl Drop for ClientSession {
    fn drop(&mut self) {
        self.initiate_close();
        self.reader_task.abort();
    }
}

/// Point-in-time QUIC path statistics for the connection to the server (see
/// [`ClientSession::path_telemetry`]). Counters are cumulative since the connection opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PathTelemetry {
    /// Smoothed round-trip time to the server.
    pub rtt: Duration,
    /// Current congestion window in bytes.
    pub cwnd: u64,
    /// Congestion events so far (each one shrinks the window).
    pub congestion_events: u64,
    /// QUIC packets sent to the server.
    pub sent_packets: u64,
    /// Sent packets declared lost (uplink loss).
    pub lost_packets: u64,
    /// Cumulative QUIC packets the server sent to this client on the primary connection, reported
    /// via `Pong`. Zero until reported (or on servers that predate these fields).
    pub downlink_sent_packets: u64,
    /// Cumulative server-sent QUIC packets declared lost (downlink loss), reported via `Pong`.
    pub downlink_lost_packets: u64,
    /// Monotonic counter incremented each time a fresh downlink sample arrives from the server.
    pub downlink_sample_seq: u64,
    /// UDP bytes sent to the server.
    pub tx_bytes: u64,
    /// UDP bytes received from the server.
    pub rx_bytes: u64,
}

fn stats_to_path_telemetry(stats: quinn::ConnectionStats) -> PathTelemetry {
    PathTelemetry {
        rtt: stats.path.rtt,
        cwnd: stats.path.cwnd,
        congestion_events: stats.path.congestion_events,
        sent_packets: stats.path.sent_packets,
        lost_packets: stats.path.lost_packets,
        downlink_sent_packets: 0,
        downlink_lost_packets: 0,
        downlink_sample_seq: 0,
        tx_bytes: stats.udp_tx.bytes,
        rx_bytes: stats.udp_rx.bytes,
    }
}

async fn attach_bulk_connection(
    endpoint: &quinn::Endpoint,
    trust: TlsTrustMode,
    remote_addr: SocketAddr,
    host: &str,
    token: Vec<u8>,
) -> Result<quinn::Connection, ClientError> {
    if token.len() != BULK_ATTACH_TOKEN_LEN {
        return Err(ClientError::UnexpectedResponse(format!(
            "invalid bulk_token length {}",
            token.len()
        )));
    }
    let bulk_cfg = build_bulk_client_config(trust)?;
    let bulk = endpoint.connect_with(bulk_cfg, remote_addr, host)?.await?;
    let (mut send, mut recv) = bulk.open_bi().await?;
    write_proto(&mut send, &BulkAttachRequest { token }).await?;
    let _ = send.finish();
    let resp: BulkAttachResponse = read_proto(&mut recv).await?;
    if !resp.ok {
        bulk.close(1u32.into(), b"bulk attach rejected");
        return Err(ClientError::UnexpectedResponse(
            "server rejected bulk media connection".into(),
        ));
    }
    Ok(bulk)
}

fn is_fatal_connect_error(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::Net(_)
            | ClientError::AuthRejected { .. }
            | ClientError::Connection(
                quinn::ConnectionError::TransportError(_) | quinn::ConnectionError::VersionMismatch
            )
    )
}

async fn resolve_socket_addrs(uri: &InviteUri) -> Result<Vec<SocketAddr>, std::io::Error> {
    let target = uri.socket_host_port();
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host(&target).await?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("DNS lookup returned no addresses for {target}"),
        ));
    }
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_guard_cleans_up_only_when_armed() {
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let (tx1, _rx1) = oneshot::channel();
        let (tx2, _rx2) = oneshot::channel();
        {
            let mut map = pending.lock().unwrap();
            map.insert(1, tx1);
            map.insert(2, tx2);
        }

        {
            let _armed = PendingGuard {
                pending: &pending,
                request_id: 1,
                armed: true,
            };
            let mut disarmed = PendingGuard {
                pending: &pending,
                request_id: 2,
                armed: true,
            };
            disarmed.armed = false;
        }

        let map = pending.lock().unwrap();
        assert!(!map.contains_key(&1));
        assert!(map.contains_key(&2));
    }
}
