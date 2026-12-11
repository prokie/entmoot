//! Authenticated QUIC control session and media datagram I/O for a headless Entmoot client.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use entmoot_net::NetError;
use entmoot_net::framing::{FramingError, read_proto, write_proto};
use entmoot_net::tls::{TlsTrustMode, peer_leaf_fingerprint};
use entmoot_net::transport::{build_client_config, create_client_endpoint};
use entmoot_proto::PROTOCOL_VERSION;
use entmoot_proto::auth::AUTH_NONCE_LEN;
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::{CertFingerprint, InviteUri};
use entmoot_proto::media::{AudioPacketHeader, MediaHeaderError, VideoFrameHeader, VideoGopHeader};
use entmoot_proto::wire::{
    AuthErrorCode, BanInfo, ChannelInfo, ChannelKind, ChatEvent, ChatMessage, ClientAuth,
    ClientCapabilities, ClientEnvelope, ClientHello, CreateChannelRequest, CreateInviteRequest,
    CreateInviteResponse, DeleteChannelRequest, DeleteMessageRequest, EditMessageRequest,
    JoinVoiceRequest, JoinVoiceResponse, KickFromVoiceRequest, LeaveServerRequest,
    LeaveVoiceRequest, ListBansRequest, ListChannelsRequest, ListInvitesRequest,
    ListInvitesResponse, ListMessagesRequest, ListUsersRequest, MarkReadRequest,
    MoveVoiceUserRequest, NewAttachment, Ping, ReactionSummary, ReadStateInfo, RemoveMemberRequest,
    RequestKeyframe, RevokeInviteRequest, Role, SendMessageRequest, ServerAuthResponse,
    ServerChallenge, ServerEnvelope, SetAvatarRequest, SetDisplayNameRequest, SetMemberRoleRequest,
    SetServerAvatarRequest, SetVoiceStateRequest, StartVideoStreamRequest, StopVideoStreamRequest,
    SubscribeVideoRequest, ToggleReactionRequest, UnbanRequest, UnsubscribeVideoRequest,
    UpdateChannelRequest, UserInfo, VideoStreamInfo, VoiceChannelParticipants, VoiceRoomEvent,
    client_envelope, server_auth_response, server_envelope,
};
use thiserror::Error;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::blobs::BlobTransport;
use crate::identity::ClientIdentity;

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
}

/// Changes to a channel sent with [`ClientSession::update_channel`]; `None` keeps the value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelChanges {
    /// New name.
    pub name: Option<String>,
    /// New voice bitrate cap in kbps (ignored for text channels).
    pub bitrate_cap_kbps: Option<u32>,
    /// New index among the channels of the same kind (`0` = first).
    pub position: Option<u32>,
    /// New AFK timeout in seconds: non-zero makes the channel the server's AFK channel, `0`
    /// an ordinary one (ignored for text channels).
    pub afk_timeout_secs: Option<u32>,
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
        /// Byte count declared in [`VideoFrameHeader::payload_len`].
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

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<ServerEnvelope>>>>;

/// Cloneable handle for sending and receiving unreliable audio QUIC datagrams concurrently
/// with control-stream RPCs on [`ClientSession`].
#[derive(Clone)]
pub struct VoiceDatagramTransport {
    connection: quinn::Connection,
}

impl VoiceDatagramTransport {
    /// Returns the maximum encoded audio payload size (excluding the 18-byte binary header)
    /// that currently fits inside a single QUIC datagram on this connection.
    pub fn max_audio_payload_bytes(&self) -> Option<usize> {
        self.connection
            .max_datagram_size()
            .and_then(|mtu| mtu.checked_sub(AudioPacketHeader::ENCODED_LEN))
    }

    /// Sends an encoded audio frame as an unreliable QUIC datagram (RFC 9221).
    pub fn send_audio_datagram(
        &self,
        header: AudioPacketHeader,
        opus_payload: &[u8],
    ) -> Result<(), ClientError> {
        let mut buf = BytesMut::with_capacity(AudioPacketHeader::ENCODED_LEN + opus_payload.len());
        header.encode(&mut buf);
        buf.extend_from_slice(opus_payload);
        self.connection.send_datagram(buf.freeze())?;
        Ok(())
    }

    /// Receives the next audio datagram from the SFU, returning its parsed header and payload slice.
    pub async fn recv_audio_datagram(&self) -> Result<(AudioPacketHeader, Bytes), ClientError> {
        let mut raw = self.connection.read_datagram().await?;
        let header = AudioPacketHeader::decode(&mut raw)?;
        Ok((header, raw))
    }
}

/// Cloneable handle for publishing and receiving MoQ-style GOP-per-QUIC-uni-stream video frames
/// concurrently with control RPCs and audio datagrams.
#[derive(Clone)]
pub struct VideoStreamTransport {
    connection: quinn::Connection,
}

impl VideoStreamTransport {
    /// Opens a fresh unidirectional QUIC stream for a new video GOP and writes its 20-byte
    /// [`VideoGopHeader`].
    pub async fn open_gop_stream(
        &self,
        header: VideoGopHeader,
    ) -> Result<VideoGopSender, ClientError> {
        let mut send = self.connection.open_uni().await?;
        let _ = send.set_priority((header.gop_id & 0x7FFF_FFFF) as i32);
        let mut hdr_buf = BytesMut::with_capacity(VideoGopHeader::ENCODED_LEN);
        header.encode(&mut hdr_buf);
        send.write_all(&hdr_buf).await?;
        Ok(VideoGopSender { send })
    }

    /// Accepts the next incoming unidirectional QUIC video GOP stream from the SFU and parses its
    /// 20-byte [`VideoGopHeader`].
    ///
    /// An error here may come from a single stream (reset or malformed header), not only from the
    /// connection. Long-running accept loops should use [`Self::accept_pending_gop_stream`] and
    /// [`PendingGopStream::read_header`] so one bad stream does not end the loop.
    pub async fn accept_gop_stream(&self) -> Result<VideoGopReceiver, ClientError> {
        self.accept_pending_gop_stream().await?.read_header().await
    }

    /// Accepts the next incoming unidirectional QUIC stream without reading its header.
    ///
    /// Returns an error only when the connection itself can no longer accept streams.
    pub async fn accept_pending_gop_stream(&self) -> Result<PendingGopStream, ClientError> {
        let recv = self.connection.accept_uni().await?;
        Ok(PendingGopStream { recv })
    }
}

/// Incoming GOP uni-stream whose [`VideoGopHeader`] has not been read yet.
pub struct PendingGopStream {
    recv: quinn::RecvStream,
}

impl PendingGopStream {
    /// Reads and parses the stream's 20-byte [`VideoGopHeader`].
    ///
    /// Errors affect only this stream: the SFU resets GOP streams it cancels, sometimes before
    /// the header is complete.
    pub async fn read_header(mut self) -> Result<VideoGopReceiver, ClientError> {
        let mut hdr_buf = [0u8; VideoGopHeader::ENCODED_LEN];
        if !read_exact_video(&mut self.recv, &mut hdr_buf).await? {
            return Err(ClientError::Disconnected);
        }
        let mut slice = hdr_buf.as_slice();
        let header = VideoGopHeader::decode(&mut slice)?;
        Ok(VideoGopReceiver {
            header,
            recv: self.recv,
        })
    }
}

/// Active publisher handle for writing encoded video frames into a single GOP QUIC uni-stream.
pub struct VideoGopSender {
    send: quinn::SendStream,
}

impl VideoGopSender {
    /// Writes one 18-byte [`VideoFrameHeader`] followed by its encoded access-unit payload bytes.
    pub async fn send_frame(
        &mut self,
        header: VideoFrameHeader,
        payload: &[u8],
    ) -> Result<(), ClientError> {
        if header.payload_len as usize != payload.len() {
            return Err(ClientError::VideoFrameLengthMismatch {
                expected: header.payload_len as usize,
                actual: payload.len(),
            });
        }
        let mut hdr_buf = BytesMut::with_capacity(VideoFrameHeader::ENCODED_LEN);
        header.encode(&mut hdr_buf);
        self.send.write_all(&hdr_buf).await?;
        self.send.write_all(payload).await?;
        Ok(())
    }

    /// Gracefully finishes the GOP stream (called when rotating to the next keyframe/GOP).
    pub fn finish(mut self) {
        let _ = self.send.finish();
    }

    /// Immediately aborts the GOP stream (`RESET_STREAM`).
    pub fn reset(mut self) {
        let _ = self.send.reset(0u32.into());
    }
}

/// Active viewer handle for reading encoded video frames from a single incoming GOP QUIC stream.
pub struct VideoGopReceiver {
    header: VideoGopHeader,
    recv: quinn::RecvStream,
}

impl VideoGopReceiver {
    /// Returns the parsed 20-byte [`VideoGopHeader`] for this stream.
    pub const fn header(&self) -> VideoGopHeader {
        self.header
    }

    /// Reads the next encoded video frame from this GOP stream, returning `Ok(None)` on clean FIN.
    pub async fn recv_frame(&mut self) -> Result<Option<(VideoFrameHeader, Bytes)>, ClientError> {
        let mut hdr_buf = [0u8; VideoFrameHeader::ENCODED_LEN];
        if !read_exact_or_eof_video(&mut self.recv, &mut hdr_buf).await? {
            return Ok(None);
        }
        let mut slice = hdr_buf.as_slice();
        let frame_hdr = VideoFrameHeader::decode(&mut slice)?;

        let payload_len = frame_hdr.payload_len as usize;
        let mut payload = BytesMut::with_capacity(payload_len.min(64 * 1024));
        let mut chunk = [0u8; 32 * 1024];
        while payload.len() < payload_len {
            let to_read = (payload_len - payload.len()).min(chunk.len());
            match self.recv.read(&mut chunk[..to_read]).await? {
                Some(0) => continue,
                Some(n) => payload.extend_from_slice(&chunk[..n]),
                None => return Err(ClientError::Disconnected),
            }
        }
        Ok(Some((frame_hdr, payload.freeze())))
    }
}

async fn read_exact_video(
    recv: &mut quinn::RecvStream,
    buf: &mut [u8],
) -> Result<bool, ClientError> {
    let mut offset = 0;
    while offset < buf.len() {
        match recv.read(&mut buf[offset..]).await? {
            Some(0) => continue,
            Some(n) => offset += n,
            None => return Ok(false),
        }
    }
    Ok(true)
}

async fn read_exact_or_eof_video(
    recv: &mut quinn::RecvStream,
    buf: &mut [u8],
) -> Result<bool, ClientError> {
    let mut offset = 0;
    while offset < buf.len() {
        match recv.read(&mut buf[offset..]).await? {
            Some(0) => continue,
            Some(n) => offset += n,
            None if offset == 0 => return Ok(false),
            None => return Err(ClientError::Disconnected),
        }
    }
    Ok(true)
}

/// Live authenticated session with a single self-hosted Entmoot server.
pub struct ClientSession {
    endpoint: quinn::Endpoint,
    connection: quinn::Connection,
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
        let remote_addr = resolve_socket_addr(uri).await?;
        let local_bind = match remote_addr.ip() {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };

        let trust = match uri.fingerprint {
            Some(fp) => TlsTrustMode::Pinned(fp),
            None => TlsTrustMode::WebPki,
        };
        let client_cfg = build_client_config(trust)?;
        let endpoint = create_client_endpoint(local_bind)?;

        let connection = endpoint
            .connect_with(client_cfg, remote_addr, &uri.host)?
            .await?;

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
                invite_code: uri.invite_code.clone(),
            },
        )
        .await?;

        // 4. Read ServerAuthResponse
        let auth_resp: ServerAuthResponse = read_proto(&mut recv).await?;
        match auth_resp.result {
            Some(server_auth_response::Result::Ok(ok)) => {
                let self_user = ok.self_user.ok_or_else(|| {
                    ClientError::UnexpectedResponse("AuthSuccess missing self_user".into())
                })?;
                info!(
                    %remote_addr,
                    server_name = %ok.server_name,
                    user_id = %self_user.id,
                    "connected and authenticated to Entmoot server"
                );

                // Spawn background reader task to demux RPC replies (`reply_to > 0`)
                // from server-pushed events (`reply_to == 0`).
                let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
                let (event_tx, event_rx) = mpsc::channel(256);
                let reader_pending = Arc::clone(&pending);
                let reader_task = tokio::spawn(async move {
                    loop {
                        match read_proto::<ServerEnvelope>(&mut recv).await {
                            Ok(env) if env.reply_to > 0 => {
                                let tx = reader_pending.lock().await.remove(&env.reply_to);
                                if let Some(tx) = tx {
                                    let _ = tx.send(env);
                                }
                            }
                            Ok(env) => match env.payload {
                                Some(server_envelope::Payload::VoiceEvent(ev)) => {
                                    if event_tx.try_send(ServerEvent::VoiceRoom(ev)).is_err() {
                                        warn!("client event queue full; dropped VoiceRoomEvent");
                                    }
                                }
                                Some(server_envelope::Payload::ChatEvent(ev)) => {
                                    if event_tx.try_send(ServerEvent::Chat(ev)).is_err() {
                                        warn!("client event queue full; dropped ChatEvent");
                                    }
                                }
                                Some(server_envelope::Payload::VoiceChannelParticipants(ev)) => {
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
                                    if event_tx.try_send(ServerEvent::UserUpdated(user)).is_err() {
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
                                        warn!("client event queue full; dropped ChannelsUpdated");
                                    }
                                }
                                Some(server_envelope::Payload::ServerAvatarUpdated(ev)) => {
                                    if event_tx
                                        .try_send(ServerEvent::ServerAvatarUpdated(ev.avatar_hash))
                                        .is_err()
                                    {
                                        warn!(
                                            "client event queue full; dropped ServerAvatarUpdated"
                                        );
                                    }
                                }
                                _ => {}
                            },
                            Err(e) => {
                                debug!(error = %e, "client control reader stopped");
                                break;
                            }
                        }
                    }
                    // Fail any pending RPC callers cleanly on disconnect.
                    reader_pending.lock().await.clear();
                });

                Ok(Self {
                    endpoint,
                    connection,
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
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected Pong, got {other:?}"
            ))),
        }
    }

    /// Fetches the current list of channels from the server.
    pub async fn list_channels(&mut self) -> Result<Vec<ChannelInfo>, ClientError> {
        match self
            .request(client_envelope::Payload::ListChannels(
                ListChannelsRequest {},
            ))
            .await?
        {
            server_envelope::Payload::ListChannels(resp) => Ok(resp.channels),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListChannelsResponse, got {other:?}"
            ))),
        }
    }

    /// Creates a new text or voice channel (requires Admin or Owner role).
    pub async fn create_channel(
        &mut self,
        name: impl Into<String>,
        kind: ChannelKind,
        bitrate_cap_kbps: u32,
    ) -> Result<ChannelInfo, ClientError> {
        match self
            .request(client_envelope::Payload::CreateChannel(
                CreateChannelRequest {
                    name: name.into(),
                    kind: kind as i32,
                    bitrate_cap_kbps,
                },
            ))
            .await?
        {
            server_envelope::Payload::CreateChannel(resp) => resp.channel.ok_or_else(|| {
                ClientError::UnexpectedResponse("CreateChannelResponse missing channel".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected CreateChannelResponse, got {other:?}"
            ))),
        }
    }

    /// Changes a channel's name, voice bitrate cap or position (requires Admin or Owner role).
    pub async fn update_channel(
        &mut self,
        channel_id: impl Into<String>,
        changes: ChannelChanges,
    ) -> Result<ChannelInfo, ClientError> {
        match self
            .request(client_envelope::Payload::UpdateChannel(
                UpdateChannelRequest {
                    channel_id: channel_id.into(),
                    name: changes.name,
                    bitrate_cap_kbps: changes.bitrate_cap_kbps,
                    position: changes.position,
                    afk_timeout_secs: changes.afk_timeout_secs,
                },
            ))
            .await?
        {
            server_envelope::Payload::UpdateChannel(resp) => resp.channel.ok_or_else(|| {
                ClientError::UnexpectedResponse("UpdateChannelResponse missing channel".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected UpdateChannelResponse, got {other:?}"
            ))),
        }
    }

    /// Deletes a channel and all of its messages (requires Admin or Owner role).
    pub async fn delete_channel(
        &mut self,
        channel_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::DeleteChannel(
                DeleteChannelRequest {
                    channel_id: channel_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::DeleteChannel(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected DeleteChannelResponse, got {other:?}"
            ))),
        }
    }

    /// Leaves the server: we stop being a member, and need a new invite to come back. The server
    /// closes the connection shortly after; call [`Self::close`].
    pub async fn leave_server(&mut self) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::LeaveServer(LeaveServerRequest {}))
            .await?
        {
            server_envelope::Payload::LeaveServer(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected LeaveServerResponse, got {other:?}"
            ))),
        }
    }

    /// Renames us to `display_name` (trimmed by the server, then 1 to 32 characters) and returns
    /// the name as stored. Rejected with `INVALID_ARGUMENT` for other lengths.
    pub async fn set_display_name(&mut self, display_name: &str) -> Result<String, ClientError> {
        match self
            .request(client_envelope::Payload::SetDisplayName(
                SetDisplayNameRequest {
                    display_name: display_name.to_string(),
                },
            ))
            .await?
        {
            server_envelope::Payload::SetDisplayName(resp) => Ok(resp.display_name),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetDisplayNameResponse, got {other:?}"
            ))),
        }
    }

    /// Sets our avatar from the uploaded image `image` (see [`BlobTransport::upload`]), or removes
    /// it when that is `None`, and returns the avatar's blob. Rejected with `NOT_FOUND` if the
    /// image was not uploaded, unless it is the image the current avatar was made from.
    pub async fn set_avatar(
        &mut self,
        image: Option<BlobHash>,
    ) -> Result<Option<String>, ClientError> {
        match self
            .request(client_envelope::Payload::SetAvatar(SetAvatarRequest {
                image_hash: image.map(|hash| hash.to_string()),
            }))
            .await?
        {
            server_envelope::Payload::SetAvatar(resp) => Ok(resp.avatar_hash),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetAvatarResponse, got {other:?}"
            ))),
        }
    }

    /// Sets the server's avatar from the uploaded image `image` (Admin/Owner only), or removes it
    /// when that is `None`, and returns the server avatar's blob. Rejected with `NOT_FOUND` if
    /// the image was not uploaded, unless it is the image the current server avatar was made from.
    pub async fn set_server_avatar(
        &mut self,
        image: Option<BlobHash>,
    ) -> Result<Option<String>, ClientError> {
        match self
            .request(client_envelope::Payload::SetServerAvatar(
                SetServerAvatarRequest {
                    image_hash: image.map(|hash| hash.to_string()),
                },
            ))
            .await?
        {
            server_envelope::Payload::SetServerAvatar(resp) => Ok(resp.avatar_hash),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetServerAvatarResponse, got {other:?}"
            ))),
        }
    }

    /// Fetches the current server member roster with live online presence.
    pub async fn list_users(&mut self) -> Result<Vec<UserInfo>, ClientError> {
        match self
            .request(client_envelope::Payload::ListUsers(ListUsersRequest {}))
            .await?
        {
            server_envelope::Payload::ListUsers(resp) => Ok(resp.users),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListUsersResponse, got {other:?}"
            ))),
        }
    }

    /// Creates a new server invite code (requires Admin or Owner role).
    pub async fn create_invite(
        &mut self,
        role: Role,
        max_uses: u32,
        expires_in_secs: u64,
    ) -> Result<CreateInviteResponse, ClientError> {
        match self
            .request(client_envelope::Payload::CreateInvite(
                CreateInviteRequest {
                    role: role as i32,
                    max_uses,
                    expires_in_secs,
                },
            ))
            .await?
        {
            server_envelope::Payload::CreateInvite(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected CreateInviteResponse, got {other:?}"
            ))),
        }
    }

    /// Joins a voice channel and receives the SFU-assigned `voice_track_id` and participant list.
    pub async fn join_voice(
        &mut self,
        channel_id: impl Into<String>,
        self_muted: bool,
        self_deafened: bool,
    ) -> Result<JoinVoiceResponse, ClientError> {
        match self
            .request(client_envelope::Payload::JoinVoice(JoinVoiceRequest {
                channel_id: channel_id.into(),
                self_muted,
                self_deafened,
            }))
            .await?
        {
            server_envelope::Payload::JoinVoice(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected JoinVoiceResponse, got {other:?}"
            ))),
        }
    }

    /// Leaves the currently joined voice channel.
    pub async fn leave_voice(&mut self) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::LeaveVoice(LeaveVoiceRequest {}))
            .await?
        {
            server_envelope::Payload::LeaveVoice(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected LeaveVoiceResponse, got {other:?}"
            ))),
        }
    }

    /// Removes `user_id` from the voice channel they are in (requires Admin or Owner role;
    /// Admins cannot remove Owners).
    pub async fn kick_from_voice(&mut self, user_id: impl Into<String>) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::KickFromVoice(
                KickFromVoiceRequest {
                    user_id: user_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::KickFromVoice(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected KickFromVoiceResponse, got {other:?}"
            ))),
        }
    }

    /// Moves `user_id` from their current voice channel to `target_channel_id` (requires Admin or
    /// Owner role; Admins cannot move Owners).
    pub async fn move_voice_user(
        &mut self,
        user_id: impl Into<String>,
        target_channel_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::MoveVoiceUser(
                MoveVoiceUserRequest {
                    user_id: user_id.into(),
                    target_channel_id: target_channel_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::MoveVoiceUser(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected MoveVoiceUserResponse, got {other:?}"
            ))),
        }
    }

    /// Removes `user_id` from the server, banning them with `ban` (requires Admin or Owner
    /// role; Owners can remove anyone but themselves, Admins only Members).
    pub async fn remove_member(
        &mut self,
        user_id: impl Into<String>,
        ban: bool,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::RemoveMember(
                RemoveMemberRequest {
                    user_id: user_id.into(),
                    ban,
                },
            ))
            .await?
        {
            server_envelope::Payload::RemoveMember(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected RemoveMemberResponse, got {other:?}"
            ))),
        }
    }

    /// Gives `user_id` `role` and returns them as they are now (requires Admin or Owner role;
    /// Owners can give anyone but themselves any role, Admins only make Members into Admins).
    pub async fn set_member_role(
        &mut self,
        user_id: impl Into<String>,
        role: Role,
    ) -> Result<UserInfo, ClientError> {
        match self
            .request(client_envelope::Payload::SetMemberRole(
                SetMemberRoleRequest {
                    user_id: user_id.into(),
                    role: role as i32,
                },
            ))
            .await?
        {
            server_envelope::Payload::SetMemberRole(resp) => resp.user.ok_or_else(|| {
                ClientError::UnexpectedResponse("SetMemberRoleResponse missing user".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetMemberRoleResponse, got {other:?}"
            ))),
        }
    }

    /// Lists the invites that can still be used, newest first (requires Admin or Owner role;
    /// Admins see no invites for Owners).
    pub async fn list_invites(&mut self) -> Result<ListInvitesResponse, ClientError> {
        match self
            .request(client_envelope::Payload::ListInvites(ListInvitesRequest {}))
            .await?
        {
            server_envelope::Payload::ListInvites(resp) => Ok(resp),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListInvitesResponse, got {other:?}"
            ))),
        }
    }

    /// Deletes the invite `code`, so nobody can join with it any more (requires Admin or Owner
    /// role; only Owners can revoke invites for Owners).
    pub async fn revoke_invite(&mut self, code: impl Into<String>) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::RevokeInvite(
                RevokeInviteRequest { code: code.into() },
            ))
            .await?
        {
            server_envelope::Payload::RevokeInvite(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected RevokeInviteResponse, got {other:?}"
            ))),
        }
    }

    /// Lists the people banned from the server, most recently banned first (requires Admin or
    /// Owner role).
    pub async fn list_bans(&mut self) -> Result<Vec<BanInfo>, ClientError> {
        match self
            .request(client_envelope::Payload::ListBans(ListBansRequest {}))
            .await?
        {
            server_envelope::Payload::ListBans(resp) => Ok(resp.bans),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListBansResponse, got {other:?}"
            ))),
        }
    }

    /// Lifts the ban on `user_id` (requires Admin or Owner role). They still need a new invite
    /// to come back.
    pub async fn unban(&mut self, user_id: impl Into<String>) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::Unban(UnbanRequest {
                user_id: user_id.into(),
            }))
            .await?
        {
            server_envelope::Payload::Unban(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected UnbanResponse, got {other:?}"
            ))),
        }
    }

    /// Updates self-mute and self-deafen state in the active voice channel.
    pub async fn set_voice_state(
        &mut self,
        self_muted: bool,
        self_deafened: bool,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::SetVoiceState(
                SetVoiceStateRequest {
                    self_muted,
                    self_deafened,
                },
            ))
            .await?
        {
            server_envelope::Payload::SetVoiceState(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SetVoiceStateResponse, got {other:?}"
            ))),
        }
    }

    /// Sends a new text message (optionally replying to an existing message) in a text channel.
    pub async fn send_message(
        &mut self,
        channel_id: impl Into<String>,
        content: impl Into<String>,
        reply_to_id: Option<String>,
    ) -> Result<ChatMessage, ClientError> {
        self.send_message_with_attachments(channel_id, content, reply_to_id, Vec::new())
            .await
    }

    /// Sends a new message with files uploaded beforehand through [`Self::blob_transport`].
    /// `content` may be empty when there are attachments.
    pub async fn send_message_with_attachments(
        &mut self,
        channel_id: impl Into<String>,
        content: impl Into<String>,
        reply_to_id: Option<String>,
        attachments: Vec<NewAttachment>,
    ) -> Result<ChatMessage, ClientError> {
        match self
            .request(client_envelope::Payload::SendMessage(SendMessageRequest {
                channel_id: channel_id.into(),
                content: content.into(),
                reply_to_id,
                attachments,
            }))
            .await?
        {
            server_envelope::Payload::SendMessage(resp) => resp.message.ok_or_else(|| {
                ClientError::UnexpectedResponse("SendMessageResponse missing message".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SendMessageResponse, got {other:?}"
            ))),
        }
    }

    /// Fetches a chronological page of messages from a text channel, optionally strictly older
    /// than `before_message_id`. Returns `(messages, has_more)`.
    pub async fn list_messages(
        &mut self,
        channel_id: impl Into<String>,
        before_message_id: Option<String>,
        limit: u32,
    ) -> Result<(Vec<ChatMessage>, bool), ClientError> {
        match self
            .request(client_envelope::Payload::ListMessages(
                ListMessagesRequest {
                    channel_id: channel_id.into(),
                    before_message_id,
                    limit,
                },
            ))
            .await?
        {
            server_envelope::Payload::ListMessages(resp) => Ok((resp.messages, resp.has_more)),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ListMessagesResponse, got {other:?}"
            ))),
        }
    }

    /// Edits the text content of an existing message authored by the authenticated user.
    pub async fn edit_message(
        &mut self,
        message_id: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<ChatMessage, ClientError> {
        match self
            .request(client_envelope::Payload::EditMessage(EditMessageRequest {
                message_id: message_id.into(),
                content: content.into(),
            }))
            .await?
        {
            server_envelope::Payload::EditMessage(resp) => resp.message.ok_or_else(|| {
                ClientError::UnexpectedResponse("EditMessageResponse missing message".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected EditMessageResponse, got {other:?}"
            ))),
        }
    }

    /// Soft-deletes a message (allowed for the message author, Admins, and Owners).
    pub async fn delete_message(
        &mut self,
        message_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::DeleteMessage(
                DeleteMessageRequest {
                    message_id: message_id.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::DeleteMessage(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected DeleteMessageResponse, got {other:?}"
            ))),
        }
    }

    /// Toggles an emoji reaction on a message and returns the updated grouped reaction list.
    pub async fn toggle_reaction(
        &mut self,
        message_id: impl Into<String>,
        emoji: impl Into<String>,
    ) -> Result<Vec<ReactionSummary>, ClientError> {
        match self
            .request(client_envelope::Payload::ToggleReaction(
                ToggleReactionRequest {
                    message_id: message_id.into(),
                    emoji: emoji.into(),
                },
            ))
            .await?
        {
            server_envelope::Payload::ToggleReaction(resp) => Ok(resp.reactions),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected ToggleReactionResponse, got {other:?}"
            ))),
        }
    }

    /// Advances the authenticated user's read marker for a text channel.
    pub async fn mark_read(
        &mut self,
        channel_id: impl Into<String>,
        last_read_message_id: impl Into<String>,
    ) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::MarkRead(MarkReadRequest {
                channel_id: channel_id.into(),
                last_read_message_id: last_read_message_id.into(),
            }))
            .await?
        {
            server_envelope::Payload::MarkRead(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected MarkReadResponse, got {other:?}"
            ))),
        }
    }

    /// Publishes a screen-share or webcam video stream in the currently joined voice channel.
    pub async fn start_video_stream(
        &mut self,
        req: StartVideoStreamRequest,
    ) -> Result<VideoStreamInfo, ClientError> {
        match self
            .request(client_envelope::Payload::StartVideoStream(req))
            .await?
        {
            server_envelope::Payload::StartVideoStream(resp) => resp.stream.ok_or_else(|| {
                ClientError::UnexpectedResponse("StartVideoStreamResponse missing stream".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected StartVideoStreamResponse, got {other:?}"
            ))),
        }
    }

    /// Stops a previously published video stream owned by this session.
    pub async fn stop_video_stream(&mut self, video_track_id: u32) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::StopVideoStream(
                StopVideoStreamRequest { video_track_id },
            ))
            .await?
        {
            server_envelope::Payload::StopVideoStream(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected StopVideoStreamResponse, got {other:?}"
            ))),
        }
    }

    /// Opts in to watching an active video stream (and optionally its paired screen/game audio).
    pub async fn subscribe_video(
        &mut self,
        video_track_id: u32,
        include_audio: bool,
    ) -> Result<VideoStreamInfo, ClientError> {
        match self
            .request(client_envelope::Payload::SubscribeVideo(
                SubscribeVideoRequest {
                    video_track_id,
                    include_audio,
                },
            ))
            .await?
        {
            server_envelope::Payload::SubscribeVideo(resp) => resp.stream.ok_or_else(|| {
                ClientError::UnexpectedResponse("SubscribeVideoResponse missing stream".into())
            }),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected SubscribeVideoResponse, got {other:?}"
            ))),
        }
    }

    /// Unsubscribes from watching a video stream.
    pub async fn unsubscribe_video(&mut self, video_track_id: u32) -> Result<(), ClientError> {
        match self
            .request(client_envelope::Payload::UnsubscribeVideo(
                UnsubscribeVideoRequest { video_track_id },
            ))
            .await?
        {
            server_envelope::Payload::UnsubscribeVideo(_) => Ok(()),
            other => Err(ClientError::UnexpectedResponse(format!(
                "expected UnsubscribeVideoResponse, got {other:?}"
            ))),
        }
    }

    /// Sends a Picture Loss Indication (PLI) asking the publisher of `track_id` for an immediate
    /// IDR keyframe.
    pub async fn request_keyframe(&mut self, track_id: u32) -> Result<(), ClientError> {
        write_proto(
            &mut self.send,
            &ClientEnvelope {
                request_id: 0,
                payload: Some(client_envelope::Payload::RequestKeyframe(RequestKeyframe {
                    track_id,
                })),
            },
        )
        .await?;
        Ok(())
    }

    /// Returns a cloneable [`VoiceDatagramTransport`] sharing this session's QUIC connection.
    pub fn datagram_transport(&self) -> VoiceDatagramTransport {
        VoiceDatagramTransport {
            connection: self.connection.clone(),
        }
    }

    /// Returns a snapshot of the QUIC path to the server, shared by voice, video and control.
    pub fn path_telemetry(&self) -> PathTelemetry {
        let stats = self.connection.stats();
        PathTelemetry {
            rtt: stats.path.rtt,
            cwnd: stats.path.cwnd,
            congestion_events: stats.path.congestion_events,
            sent_packets: stats.path.sent_packets,
            lost_packets: stats.path.lost_packets,
            tx_bytes: stats.udp_tx.bytes,
            rx_bytes: stats.udp_rx.bytes,
        }
    }

    /// Returns a cloneable [`BlobTransport`] for uploads and downloads on this session's QUIC
    /// connection.
    pub fn blob_transport(&self) -> BlobTransport {
        BlobTransport::new(self.connection.clone())
    }

    /// Returns a cloneable [`VideoStreamTransport`] sharing this session's QUIC connection.
    pub fn video_transport(&self) -> VideoStreamTransport {
        VideoStreamTransport {
            connection: self.connection.clone(),
        }
    }

    /// Sends an encoded audio frame as an unreliable QUIC datagram (RFC 9221).
    pub fn send_audio_datagram(
        &self,
        header: AudioPacketHeader,
        opus_payload: &[u8],
    ) -> Result<(), ClientError> {
        self.datagram_transport()
            .send_audio_datagram(header, opus_payload)
    }

    /// Receives the next audio datagram from the SFU, returning its parsed header and payload slice.
    pub async fn recv_audio_datagram(&self) -> Result<(AudioPacketHeader, Bytes), ClientError> {
        self.datagram_transport().recv_audio_datagram().await
    }

    /// Queues a QUIC `CONNECTION_CLOSE` frame without waiting for the endpoint to finish draining.
    ///
    /// Call [`Self::close`] afterward to abort the reader task and flush the endpoint.
    pub fn initiate_close(&mut self) {
        let _ = self.send.finish();
        self.connection.close(0u32.into(), b"client disconnect");
    }

    /// Gracefully closes the QUIC session and releases the local UDP endpoint.
    pub async fn close(mut self) {
        info!(user_id = %self.self_user.id, "closing Entmoot client session");
        self.initiate_close();
        self.reader_task.abort();
        self.endpoint.wait_idle().await;
    }

    async fn request(
        &mut self,
        payload: client_envelope::Payload,
    ) -> Result<server_envelope::Payload, ClientError> {
        let request_id = self.next_request_id;
        self.next_request_id += 1;

        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(request_id, tx);

        if let Err(e) = write_proto(
            &mut self.send,
            &ClientEnvelope {
                request_id,
                payload: Some(payload),
            },
        )
        .await
        {
            self.pending.lock().await.remove(&request_id);
            return Err(e.into());
        }

        let reply = rx.await.map_err(|_| ClientError::Disconnected)?;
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
    /// Sent packets declared lost (uplink loss; downlink loss is only visible to the server).
    pub lost_packets: u64,
    /// UDP bytes sent to the server.
    pub tx_bytes: u64,
    /// UDP bytes received from the server.
    pub rx_bytes: u64,
}

async fn resolve_socket_addr(uri: &InviteUri) -> Result<SocketAddr, std::io::Error> {
    let target = uri.socket_host_port();
    tokio::net::lookup_host(&target)
        .await?
        .next()
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AddrNotAvailable,
                format!("DNS lookup returned no addresses for {target}"),
            )
        })
}
