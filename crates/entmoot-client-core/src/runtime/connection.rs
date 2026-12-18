//! Server connection slots, background reconnection, and inbound server event routing.

use std::path::PathBuf;
use std::time::Duration;

use entmoot_audio::SoundEffect;
use entmoot_proto::cert::CertFingerprint;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{
    AuthErrorCode, ChannelInfo, ReadStateInfo, SoundboardSoundInfo, UserInfo,
    VoiceChannelParticipants,
};
use rand::RngExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::attachments::{Attachments, server_cache_dir};
use crate::client::{ClientError, ClientSession, ServerEvent};
use crate::identity::ClientIdentity;
use crate::storage::SavedServer;
use crate::video::capabilities_to_proto;

use super::voice::{ActiveVoice, capped_voice_bitrate_kbps};
use super::{ActorState, ClientUpdate, Departure, UpdateSender};

/// Delays before successive reconnect attempts; the last one repeats.
const RECONNECT_DELAYS: [Duration; 6] = [
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// How long one reconnect attempt may take before it counts as failed.
const RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(15);

/// How long connecting as asked may take before it counts as failed. A stopped server never
/// answers (QUIC ignores ICMP port-unreachable), so without this a click on one would wait out
/// the whole idle timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct ActiveConnection {
    pub(super) session: ClientSession,
    pub(super) host: String,
    pub(super) port: u16,
    /// Pinned TOFU SHA-256 fingerprint (`None` when connected via WebPKI CA validation).
    pub(super) pinned_fingerprint: Option<CertFingerprint>,
    /// Current server avatar blob hash, kept current from `ServerAvatarUpdated` pushes.
    pub(super) server_avatar_hash: Option<String>,
    /// The server's channels, kept current from its pushes (for voice bitrate caps).
    pub(super) channels: Vec<ChannelInfo>,
    /// Who is in each occupied voice channel, kept current from the server's pushes.
    pub(super) voice_channels: Vec<VoiceChannelParticipants>,
    /// Soundboard clips available on this server, kept current from `SoundboardUpdated` pushes.
    pub(super) soundboard_sounds: Vec<SoundboardSoundInfo>,
    /// Local disk cache directory for this server's downloaded soundboard blobs.
    pub(super) soundboard_cache_dir: PathBuf,
    /// Our read markers, kept current as we mark channels read.
    pub(super) read_states: Vec<ReadStateInfo>,
    pub(super) voice: Option<ActiveVoice>,
    /// Uploads, image loads and saves on this connection.
    pub(super) attachments: Attachments,
}

impl ActiveConnection {
    /// Opus bitrate to send voice at in `channel_id`: `preferred_kbps`, lowered to the channel's
    /// cap.
    pub(super) fn voice_bitrate_kbps(&self, channel_id: &str, preferred_kbps: u32) -> u32 {
        let cap_kbps = self
            .channels
            .iter()
            .find(|c| c.id == channel_id)
            .map_or(0, |c| c.bitrate_cap_kbps);
        capped_voice_bitrate_kbps(preferred_kbps, cap_kbps)
    }

    /// Notes who is in a voice channel now.
    pub(super) fn track_voice_channel(&mut self, occupants: &VoiceChannelParticipants) {
        self.voice_channels
            .retain(|c| c.channel_id != occupants.channel_id);
        if !occupants.participants.is_empty() {
            self.voice_channels.push(occupants.clone());
        }
    }

    /// Notes that we read `channel_id` up to `last_read_message_id`.
    pub(super) fn track_read(&mut self, channel_id: String, last_read_message_id: String) {
        match self
            .read_states
            .iter_mut()
            .find(|r| r.channel_id == channel_id)
        {
            Some(state) => state.last_read_message_id = last_read_message_id,
            None => self.read_states.push(ReadStateInfo {
                channel_id,
                last_read_message_id,
            }),
        }
    }
}

/// The connections the actor holds.
#[derive(Default)]
pub(super) struct Servers {
    /// The server the UI shows.
    pub(super) viewed: Option<ActiveConnection>,
    /// The server of a voice call that continues while the UI shows another server. It is
    /// closed once that call ends.
    pub(super) background: Option<ActiveConnection>,
    /// The viewed server, while reconnecting to it after its connection dropped (`viewed` is
    /// then `None`).
    pub(super) viewed_reconnect: Option<Reconnect>,
    /// The background call's server, while reconnecting to it (`background` is then `None`).
    pub(super) background_reconnect: Option<Reconnect>,
    /// The server we are connecting to as asked, once connected shown in place of `viewed`.
    pub(super) pending_connect: Option<PendingConnect>,
}

/// One of the [`Servers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Viewed,
    Background,
}

impl Servers {
    pub(super) fn take(&mut self, slot: Slot) -> Option<ActiveConnection> {
        match slot {
            Slot::Viewed => self.viewed.take(),
            Slot::Background => self.background.take(),
        }
    }

    pub(super) fn get_mut(&mut self, slot: Slot) -> Option<&mut ActiveConnection> {
        match slot {
            Slot::Viewed => self.viewed.as_mut(),
            Slot::Background => self.background.as_mut(),
        }
    }

    /// The connection we are in voice on.
    pub(super) fn voice_server(&self) -> Option<&ActiveConnection> {
        self.background
            .iter()
            .chain(&self.viewed)
            .find(|c| c.voice.is_some())
    }

    /// The connection we are in voice on.
    pub(super) fn voice_server_mut(&mut self) -> Option<&mut ActiveConnection> {
        self.background
            .iter_mut()
            .chain(&mut self.viewed)
            .find(|c| c.voice.is_some())
    }

    pub(super) fn voice(&self) -> Option<&ActiveVoice> {
        self.voice_server().and_then(|c| c.voice.as_ref())
    }

    pub(super) fn voice_mut(&mut self) -> Option<&mut ActiveVoice> {
        self.voice_server_mut().and_then(|c| c.voice.as_mut())
    }

    pub(super) fn reconnect_mut(&mut self, slot: Slot) -> &mut Option<Reconnect> {
        match slot {
            Slot::Viewed => &mut self.viewed_reconnect,
            Slot::Background => &mut self.background_reconnect,
        }
    }

    /// The slot whose server we are reconnecting to that matches `pred`.
    pub(super) fn reconnect_slot(&self, pred: impl Fn(&Reconnect) -> bool) -> Option<Slot> {
        if self.viewed_reconnect.as_ref().is_some_and(&pred) {
            Some(Slot::Viewed)
        } else if self.background_reconnect.as_ref().is_some_and(&pred) {
            Some(Slot::Background)
        } else {
            None
        }
    }

    /// Whether we are connected, connecting or reconnecting to the server at `host:port`.
    pub(super) fn holds(&self, host: &str, port: u16) -> bool {
        [&self.viewed, &self.background]
            .into_iter()
            .flatten()
            .any(|c| c.host == host && c.port == port)
            || self.reconnect_slot(|r| r.is(host, port)).is_some()
            || self
                .pending_connect
                .as_ref()
                .is_some_and(|p| p.is(host, port))
    }
}

/// A server whose connection dropped, being reconnected to by a background task. Dropping it
/// stops the task.
pub(super) struct Reconnect {
    /// Tells this reconnect's result from that of one it replaced.
    pub(super) id: u64,
    /// Invite-free address with the pinned fingerprint, if any.
    pub(super) uri: InviteUri,
    pub(super) server_name: String,
    /// The voice channel to rejoin once reconnected.
    pub(super) voice_channel_id: Option<String>,
    task: JoinHandle<()>,
}

impl Reconnect {
    pub(super) fn is(&self, host: &str, port: u16) -> bool {
        self.uri.host() == host && self.uri.port() == port
    }
}

impl Drop for Reconnect {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The end of a [`Reconnect`]: a new session, or the error that made it give up.
pub(super) struct ReconnectDone {
    id: u64,
    result: Result<ClientSession, ClientError>,
}

/// A server being connected to as asked, by a background task. Dropping it stops the task.
pub(super) struct PendingConnect {
    /// Tells this connect's result from that of one it replaced.
    id: u64,
    uri: InviteUri,
    /// The display name we authenticate with, trimmed.
    display_name: String,
    task: JoinHandle<()>,
}

impl PendingConnect {
    fn is(&self, host: &str, port: u16) -> bool {
        self.uri.host() == host && self.uri.port() == port
    }
}

impl Drop for PendingConnect {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The end of a [`PendingConnect`]: a new session, or why connecting failed.
pub(super) struct ConnectDone {
    id: u64,
    result: Result<ClientSession, ClientError>,
}

/// Connects to the server at `uri`, giving up after [`CONNECT_TIMEOUT`], and sends the result
/// to `done_tx`.
async fn connect_task(
    id: u64,
    uri: InviteUri,
    identity: ClientIdentity,
    display_name: String,
    capabilities: entmoot_proto::wire::ClientCapabilities,
    done_tx: mpsc::Sender<ConnectDone>,
) {
    let connect = ClientSession::connect(&uri, &identity, &display_name, capabilities);
    let result = tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .unwrap_or(Err(ClientError::Timeout("the server to answer")));
    let _ = done_tx.send(ConnectDone { id, result }).await;
}

/// What a reconnect task needs to connect.
struct ReconnectParams {
    id: u64,
    uri: InviteUri,
    identity: ClientIdentity,
    display_name: String,
    capabilities: entmoot_proto::wire::ClientCapabilities,
    /// Whether the first attempt starts at once, rather than after the first delay.
    immediate: bool,
}

/// Tries to connect with `params` until it succeeds or fails in a way that retrying cannot fix,
/// then sends the result to `done_tx`.
async fn reconnect_task(
    params: ReconnectParams,
    update_tx: UpdateSender,
    done_tx: mpsc::Sender<ReconnectDone>,
) {
    let ReconnectParams {
        id,
        uri,
        identity,
        display_name,
        capabilities,
        immediate,
    } = params;
    let target = uri.socket_host_port();
    let mut attempt = 0u32;
    let result = loop {
        let delay = if immediate && attempt == 0 {
            Duration::ZERO
        } else {
            reconnect_delay(attempt)
        };
        tokio::time::sleep(delay).await;
        attempt += 1;
        update_tx
            .emit(ClientUpdate::Reconnecting {
                host: uri.host().to_string(),
                port: uri.port(),
                attempt,
            })
            .await;
        let connect = ClientSession::connect(&uri, &identity, &display_name, capabilities.clone());
        let result = tokio::time::timeout(RECONNECT_ATTEMPT_TIMEOUT, connect)
            .await
            .unwrap_or(Err(ClientError::Timeout("the server to answer")));
        match result {
            Ok(session) => break Ok(session),
            Err(e) if is_retryable(&e) => {
                debug!(%target, attempt, error = %e, "reconnect attempt failed");
            }
            Err(e) => break Err(e),
        }
    };
    let _ = done_tx.send(ReconnectDone { id, result }).await;
}

/// The delay before the reconnect attempt after `failed` failed ones, with up to 20% jitter so
/// clients do not all come back at once when a server restarts.
fn reconnect_delay(failed: u32) -> Duration {
    let base = RECONNECT_DELAYS[(failed as usize).min(RECONNECT_DELAYS.len() - 1)];
    base.mul_f64(rand::rng().random_range(0.8..=1.0))
}

/// Whether a failed reconnect may succeed later: not when the server refuses us (we left, or
/// it no longer speaks our protocol), or its certificate no longer matches the pinned one.
fn is_retryable(e: &ClientError) -> bool {
    match e {
        ClientError::AuthRejected { code, .. } => *code == AuthErrorCode::AuthErrorInternal,
        ClientError::Connection(
            quinn::ConnectionError::TransportError(_) | quinn::ConnectionError::VersionMismatch,
        )
        | ClientError::Net(_) => false,
        _ => true,
    }
}

/// Why connecting failed, in a few words for the UI to show next to the server.
fn failure_reason(e: &ClientError) -> String {
    use quinn::ConnectionError as Quic;

    let reason = match e {
        ClientError::Timeout(_) | ClientError::Connection(Quic::TimedOut) => "Timed out",
        ClientError::Io(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
            "Connection refused"
        }
        // Only resolving the server's address fails with a bare I/O error.
        ClientError::Io(_) => "Address not found",
        ClientError::Connection(Quic::Reset) => "Connection reset",
        ClientError::Connection(Quic::ConnectionClosed(_) | Quic::ApplicationClosed(_)) => {
            "Closed by the server"
        }
        ClientError::Connection(Quic::VersionMismatch) => "Incompatible version",
        // TLS failures reach us only as text, such as rustls' "invalid peer certificate: …"
        // when a pinned fingerprint no longer matches.
        ClientError::Connection(Quic::TransportError(te)) if te.reason.contains("certificate") => {
            "Certificate rejected"
        }
        ClientError::Connection(Quic::TransportError(_)) => "Handshake failed",
        ClientError::AuthRejected { code, message } => match code {
            AuthErrorCode::AuthErrorBanned => "Banned from this server",
            AuthErrorCode::AuthErrorInviteRequired => "Not a member",
            AuthErrorCode::AuthErrorProtocolMismatch => "Incompatible version",
            _ => return capitalized(message),
        },
        e => return capitalized(&e.to_string()),
    };
    reason.to_string()
}

/// `s` with its first letter capitalized.
fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// The next event from `conn`; never, without a connection.
pub(super) async fn next_server_event(conn: Option<&mut ActiveConnection>) -> Option<ServerEvent> {
    match conn {
        Some(conn) => conn.session.next_event().await,
        None => std::future::pending().await,
    }
}

impl ActorState {
    pub(super) async fn connect(&mut self, uri: InviteUri, display_name: String) {
        // The last server asked for wins.
        if let Some(prev) = self.servers.pending_connect.take() {
            self.connect_cancelled(prev, "connecting to another server")
                .await;
        }
        // A server we are reconnecting to: bring it into view and try again now.
        if let Some(slot) = self
            .servers
            .reconnect_slot(|r| r.is(uri.host(), uri.port()))
        {
            if slot == Slot::Background {
                if let Some(promoted) = self.servers.background_reconnect.take() {
                    let closed_viewed = self
                        .servers
                        .viewed
                        .as_ref()
                        .is_some_and(|c| c.voice.is_none());
                    if let Some(prev) = self.servers.viewed.take() {
                        self.set_aside(prev).await;
                    }
                    if let Some(prev) = self.servers.viewed_reconnect.take() {
                        self.set_aside_reconnect(prev);
                    }
                    self.servers.viewed_reconnect = Some(promoted);
                    if closed_viewed {
                        self.update_tx.emit(ClientUpdate::Disconnected).await;
                    }
                }
                self.retry_reconnect_now(Slot::Viewed);
            } else {
                self.retry_reconnect_now(slot);
            }
            return;
        }
        let is_target =
            |conn: &ActiveConnection| conn.host == uri.host() && conn.port == uri.port();
        if self.servers.background.as_ref().is_some_and(is_target) {
            self.view_background().await;
            return;
        }
        // Reconnecting closes the viewed server first. Another viewed server stays
        // connected until this one is, and is then set aside.
        if let Some(prev) = self.servers.viewed.take_if(|c| is_target(c)) {
            self.close_connection(prev, true).await;
            self.update_tx.emit(ClientUpdate::Disconnected).await;
        }

        let target = uri.socket_host_port();
        info!(%target, "connecting to server");
        self.update_tx
            .emit(ClientUpdate::Connecting {
                host: uri.host().to_string(),
                port: uri.port(),
            })
            .await;

        // In the background, so the actor keeps serving commands (and can cancel this one).
        self.next_connect_id += 1;
        let id = self.next_connect_id;
        let name = display_name.trim().to_string();
        let task = tokio::spawn(connect_task(
            id,
            uri.clone(),
            self.identity.clone(),
            name.clone(),
            capabilities_to_proto(&self.video_capabilities),
            self.channels.connect_tx.clone(),
        ));
        self.servers.pending_connect = Some(PendingConnect {
            id,
            uri,
            display_name: name,
            task,
        });
    }

    /// Stops connecting to the server at `host:port`, as asked.
    pub(super) async fn cancel_connect(&mut self, host: &str, port: u16) {
        match self.servers.pending_connect.take_if(|p| p.is(host, port)) {
            Some(pending) => self.connect_cancelled(pending, "as asked").await,
            None => debug!(%host, port, "no connect to the server to cancel"),
        }
    }

    /// Stops `pending` (for reason `why`, logged) and tells the UI.
    async fn connect_cancelled(&self, pending: PendingConnect, why: &'static str) {
        let target = pending.uri.socket_host_port();
        info!(%target, why, "stopped connecting to the server");
        self.update_tx
            .emit(ClientUpdate::ConnectCancelled {
                host: pending.uri.host().to_string(),
                port: pending.uri.port(),
            })
            .await;
    }

    /// Handles the end of a connect: shows the new server, or tells the UI why it failed.
    pub(super) async fn finish_connect(&mut self, done: ConnectDone) {
        let Some(mut pending) = self.servers.pending_connect.take_if(|p| p.id == done.id) else {
            // Cancelled or replaced after it finished.
            if let Ok(session) = done.result {
                session.close().await;
            }
            return;
        };
        let uri = pending.uri.clone();
        let name = std::mem::take(&mut pending.display_name);
        let target = uri.socket_host_port();
        match done.result {
            Ok(session) => {
                let server_name = session.server_name().to_string();
                let server_fingerprint = session.server_fingerprint();

                if !name.is_empty() && name != self.config.display_name {
                    self.config.display_name.clone_from(&name);
                    self.update_tx
                        .emit(ClientUpdate::DisplayNameChanged(name))
                        .await;
                }
                // Preserve WebPKI trust (`None`) for CA-signed domains so certificate
                // renewals do not break reconnect; pin SHA-256 only for TOFU URIs.
                let pinned_fingerprint = uri.fingerprint().map(|_| server_fingerprint);
                let server_avatar_hash = session.server_avatar_hash().map(str::to_string);
                let host = uri.host().to_string();
                let port = uri.port();
                self.config.upsert_server(SavedServer {
                    name: server_name.clone(),
                    host: host.clone(),
                    port,
                    fingerprint: pinned_fingerprint,
                    avatar_hash: server_avatar_hash,
                });
                if let Err(e) = self.save_config().await {
                    warn!(error = %e, "failed to persist client config");
                }

                let conn = self.open_connection(session, host, port, pinned_fingerprint);
                let connected = self.connected_update(&conn, conn.session.initial_users().to_vec());
                if let Some(prev) = self.servers.viewed.replace(conn) {
                    self.set_aside(prev).await;
                }
                if let Some(prev) = self.servers.viewed_reconnect.take() {
                    self.set_aside_reconnect(prev);
                }
                self.update_tx.emit(connected).await;
                self.sync_avatar_on_connect(Slot::Viewed).await;
            }
            Err(e) => {
                warn!(%target, error = %e, "failed to connect to server");
                self.update_tx
                    .emit(ClientUpdate::ConnectFailed {
                        host: uri.host().to_string(),
                        port: uri.port(),
                        reason: failure_reason(&e),
                    })
                    .await;
            }
        }
    }

    pub(super) async fn disconnect(&mut self) {
        if let Some(pending) = self.servers.pending_connect.take() {
            self.connect_cancelled(pending, "disconnected").await;
        }
        if let Some(conn) = self.servers.viewed.take() {
            self.close_connection(conn, true).await;
        }
        if let Some(r) = self.servers.viewed_reconnect.take() {
            info!(server = %r.server_name, "stopped reconnecting to the server");
        }
        self.update_tx.emit(ClientUpdate::Disconnected).await;
        self.view_background().await;
    }

    pub(super) async fn leave_server(&mut self) {
        let Some(conn) = self.servers.viewed.as_mut() else {
            return;
        };
        if let Err(e) = conn.session.leave_server().await {
            self.update_tx
                .emit(ClientUpdate::Error(format!("Leave server failed: {e}")))
                .await;
            return;
        }
        if let Some(conn) = self.servers.viewed.take() {
            self.finish_leaving(conn, Slot::Viewed, Departure::Left)
                .await;
        }
    }

    /// Handles `event` from the server in `slot`; `None` means its connection closed.
    pub(super) async fn handle_server_event(&mut self, slot: Slot, event: Option<ServerEvent>) {
        let viewed = slot == Slot::Viewed;
        match event {
            Some(ServerEvent::VoiceRoom(ev)) => {
                self.handle_voice_room_event(slot, ev).await;
            }
            Some(ServerEvent::ChannelsUpdated(channels)) => {
                self.apply_channels_updated(slot, channels).await;
            }
            Some(ServerEvent::SoundboardUpdated(sounds)) => {
                if let Some(conn) = self.servers.get_mut(slot) {
                    conn.soundboard_sounds = sounds.clone();
                }
                if viewed {
                    self.update_tx
                        .emit(ClientUpdate::SoundboardUpdated(sounds))
                        .await;
                }
            }
            Some(ServerEvent::ServerAvatarUpdated(avatar_hash)) => {
                let mut target = None;
                if let Some(conn) = self.servers.get_mut(slot) {
                    conn.server_avatar_hash = avatar_hash.clone();
                    target = Some((conn.host.clone(), conn.port));
                }
                if let Some((host, port)) = target {
                    if self
                        .config
                        .set_server_avatar(&host, port, avatar_hash.clone())
                        && let Err(e) = self.save_config().await
                    {
                        warn!(error = %e, "failed to persist client config");
                    }
                    self.update_tx
                        .emit(ClientUpdate::ServerAvatarUpdated {
                            host,
                            port,
                            avatar_hash,
                            saved_servers: self.config.servers.clone(),
                        })
                        .await;
                }
            }
            Some(ServerEvent::VoiceChannelParticipants(ev)) => {
                if let Some(conn) = self.servers.get_mut(slot) {
                    conn.track_voice_channel(&ev);
                }
                if viewed {
                    self.update_tx
                        .emit(ClientUpdate::VoiceChannelParticipantsUpdated(ev))
                        .await;
                }
            }
            // The UI shows only the viewed server's chat and members, and reloads them when it
            // comes back to the background server.
            Some(ServerEvent::Chat(ev)) => {
                if viewed {
                    self.handle_viewed_chat_event(ev).await;
                }
            }
            Some(ServerEvent::UserUpdated(user)) => {
                if viewed {
                    debug!(user_id = %user.id, online = user.online, "member presence updated");
                    self.update_tx.emit(ClientUpdate::UserUpdated(user)).await;
                }
            }
            Some(ServerEvent::MemberLeft {
                user_id,
                removed_by,
                banned,
            }) => {
                let we_left = self
                    .servers
                    .get_mut(slot)
                    .is_some_and(|conn| conn.session.self_user().id == user_id);
                if we_left {
                    // On another device, or an admin removed us; the server closes this
                    // connection soon.
                    let departure = match (removed_by, banned) {
                        (None, _) => Departure::Left,
                        (Some(_), false) => Departure::Removed,
                        (Some(_), true) => Departure::Banned,
                    };
                    if let Some(conn) = self.servers.take(slot) {
                        self.finish_leaving(conn, slot, departure).await;
                    }
                } else if viewed {
                    debug!(%user_id, "member left the server");
                    self.update_tx
                        .emit(ClientUpdate::MemberLeft { user_id })
                        .await;
                }
            }
            None => {
                if let Some(conn) = self.servers.take(slot) {
                    self.connection_lost(slot, conn).await;
                }
            }
        }
    }

    /// Closes `conn`, the server in `slot`, which we left or were removed from, and removes it
    /// from the saved servers.
    async fn finish_leaving(&mut self, conn: ActiveConnection, slot: Slot, departure: Departure) {
        let server_name = conn.session.server_name().to_string();
        match departure {
            Departure::Left => info!(server = %server_name, ?slot, "left the server"),
            Departure::Removed | Departure::Banned => {
                info!(server = %server_name, ?slot, ?departure, "removed from the server");
            }
        }
        if self.config.remove_server(&conn.host, conn.port)
            && let Err(e) = self.save_config().await
        {
            warn!(error = %e, "failed to persist client config");
        }
        self.close_connection(conn, true).await;
        if slot == Slot::Viewed {
            self.update_tx.emit(ClientUpdate::Disconnected).await;
        }
        self.update_tx
            .emit(ClientUpdate::LeftServer {
                server_name,
                saved_servers: self.config.servers.clone(),
                departure,
            })
            .await;
        if slot == Slot::Viewed {
            self.view_background().await;
        }
    }

    /// Removes the saved server at `(host, port)` unless we are connected to it.
    pub(super) async fn remove_saved_server(&mut self, host: &str, port: u16) {
        if self.servers.holds(host, port) {
            warn!(%host, port, "refused to remove a saved server we are connected to");
            self.update_tx
                .emit(ClientUpdate::Error(
                    "Disconnect from this server before removing it.".into(),
                ))
                .await;
            return;
        }
        let Some(server_name) = self
            .config
            .servers
            .iter()
            .find(|s| s.host == host && s.port == port)
            .map(|s| s.name.clone())
        else {
            debug!(%host, port, "no saved server to remove");
            return;
        };
        self.config.remove_server(host, port);
        if let Err(e) = self.save_config().await {
            warn!(error = %e, "failed to persist client config");
        }
        info!(server = %server_name, %host, port, "removed saved server");
        self.update_tx
            .emit(ClientUpdate::SavedServerRemoved {
                server_name,
                saved_servers: self.config.servers.clone(),
            })
            .await;
    }

    /// Closes `conn`, ending our voice call on it, if any.
    pub(super) async fn close_connection(&self, conn: ActiveConnection, play_leave_sound: bool) {
        if let Some(voice) = conn.voice {
            voice.shutdown().await;
            self.sound_player.stop_soundboard();
            if play_leave_sound {
                self.play_sound(SoundEffect::VoiceLeave);
            }
            self.update_tx.emit(ClientUpdate::VoiceLeft).await;
        }
        conn.session.close().await;
    }

    /// Keeps `prev`, a server the UI no longer shows, connected while we are in voice on it,
    /// and closes it otherwise.
    async fn set_aside(&mut self, mut prev: ActiveConnection) {
        if prev.voice.is_none() {
            prev.session.close().await;
            return;
        }
        info!(
            server = prev.session.server_name(),
            "keeping the voice call's server connected in the background"
        );
        // As when leaving a server: its uploads, image loads and saves stop.
        prev.attachments.stop_all();
        if let Some(older) = self.servers.background.replace(prev) {
            error!("voice calls on two servers; ending the older one");
            self.close_connection(older, true).await;
        }
    }

    /// Closes the background server once its voice call has ended.
    pub(super) async fn close_idle_background(&mut self) {
        if let Some(conn) = self.servers.background.take_if(|c| c.voice.is_none()) {
            info!(
                server = conn.session.server_name(),
                "voice call ended; disconnecting from its server in the background"
            );
            conn.session.close().await;
        }
    }

    /// Shows the background server again, closing the viewed one.
    async fn view_background(&mut self) {
        let Some(mut conn) = self.servers.background.take() else {
            return;
        };
        if let Some(prev) = self.servers.viewed.take() {
            self.close_connection(prev, false).await;
        }
        if let Some(prev) = self.servers.viewed_reconnect.take() {
            self.set_aside_reconnect(prev);
        }
        info!(
            server = conn.session.server_name(),
            "showing the voice call's server again"
        );
        // Presence changes were not followed in the background.
        let users = match conn.session.list_users().await {
            Ok(users) => users,
            Err(e) => {
                warn!(error = %e, "failed to refresh the members of the voice call's server");
                conn.session.initial_users().to_vec()
            }
        };
        self.update_tx
            .emit(self.connected_update(&conn, users))
            .await;
        self.servers.viewed = Some(conn);
    }

    /// The [`ClientUpdate::Connected`] showing `conn` with members `users`.
    fn connected_update(&self, conn: &ActiveConnection, users: Vec<UserInfo>) -> ClientUpdate {
        ClientUpdate::Connected {
            server_name: conn.session.server_name().to_string(),
            server_avatar_hash: conn.server_avatar_hash.clone(),
            host: conn.host.clone(),
            port: conn.port,
            server_fingerprint: conn.session.server_fingerprint(),
            self_user: conn.session.self_user().clone(),
            channels: conn.channels.clone(),
            users,
            read_states: conn.read_states.clone(),
            voice_channels: conn.voice_channels.clone(),
            soundboard_sounds: conn.soundboard_sounds.clone(),
            saved_servers: self.config.servers.clone(),
        }
    }

    /// Wraps a new `session` with the server at `host:port`.
    fn open_connection(
        &self,
        session: ClientSession,
        host: String,
        port: u16,
        pinned_fingerprint: Option<CertFingerprint>,
    ) -> ActiveConnection {
        let fingerprint_hex = session.server_fingerprint().to_colon_hex().replace(':', "");
        let fp_prefix = &fingerprint_hex[..fingerprint_hex.len().min(32)];
        let attachments = Attachments::new(
            session.blob_transport(),
            server_cache_dir(&self.store.image_cache_dir(), fp_prefix),
            self.update_tx.clone(),
        );
        let soundboard_cache_dir = server_cache_dir(&self.store.soundboard_cache_dir(), fp_prefix);
        ActiveConnection {
            server_avatar_hash: session.server_avatar_hash().map(str::to_string),
            channels: session.initial_channels().to_vec(),
            voice_channels: session.initial_voice_channels().to_vec(),
            soundboard_sounds: session.initial_soundboard_sounds().to_vec(),
            soundboard_cache_dir,
            read_states: session.initial_read_states().to_vec(),
            session,
            host,
            port,
            pinned_fingerprint,
            voice: None,
            attachments,
        }
    }

    /// Handles `conn`, the server in `slot`, closing unexpectedly: ends our call on it and
    /// starts reconnecting to it, to rejoin the call too.
    async fn connection_lost(&mut self, slot: Slot, conn: ActiveConnection) {
        let server_name = conn.session.server_name().to_string();
        let voice_channel_id = conn.voice.as_ref().map(|v| v.channel_id.clone());
        let uri =
            match InviteUri::try_new(conn.host.clone(), conn.port, conn.pinned_fingerprint, None) {
                Ok(uri) => uri,
                Err(e) => {
                    error!(
                        server = %server_name,
                        host = %conn.host,
                        port = conn.port,
                        error = %e,
                        "cannot build reconnect InviteUri for lost connection"
                    );
                    conn.session.close().await;
                    return;
                }
            };
        if slot == Slot::Background && voice_channel_id.is_none() {
            // Kept only for a call that has ended.
            debug!(server = %server_name, "background server without a call closed");
            conn.session.close().await;
            return;
        }
        warn!(
            server = %server_name,
            ?slot,
            voice_channel_id = voice_channel_id.as_deref().unwrap_or(""),
            "connection to server lost; reconnecting"
        );
        // The UI keeps showing the call while we rejoin it.
        if let Some(voice) = conn.voice {
            voice.shutdown().await;
            self.sound_player.stop_soundboard();
            self.play_sound(SoundEffect::VoiceLeave);
        }
        conn.session.close().await;
        self.update_tx
            .emit(ClientUpdate::ConnectionLost {
                host: uri.host().to_string(),
                port: uri.port(),
            })
            .await;
        let reconnect = self.spawn_reconnect(uri, server_name, voice_channel_id, false);
        if let Some(older) = self.servers.reconnect_mut(slot).replace(reconnect) {
            error!(server = %older.server_name, "replaced a reconnect still running");
        }
    }

    /// Starts reconnecting to the server at `uri` in the background.
    fn spawn_reconnect(
        &mut self,
        uri: InviteUri,
        server_name: String,
        voice_channel_id: Option<String>,
        immediate: bool,
    ) -> Reconnect {
        self.next_reconnect_id += 1;
        let id = self.next_reconnect_id;
        let params = ReconnectParams {
            id,
            uri: uri.clone(),
            identity: self.identity.clone(),
            display_name: self.config.display_name.clone(),
            capabilities: capabilities_to_proto(&self.video_capabilities),
            immediate,
        };
        let task = tokio::spawn(reconnect_task(
            params,
            self.update_tx.clone(),
            self.channels.reconnect_tx.clone(),
        ));
        Reconnect {
            id,
            uri,
            server_name,
            voice_channel_id,
            task,
        }
    }

    /// Restarts the reconnect in `slot` with an attempt right away.
    fn retry_reconnect_now(&mut self, slot: Slot) {
        let Some(old) = self.servers.reconnect_mut(slot).take() else {
            return;
        };
        info!(server = %old.server_name, "reconnecting now, as asked");
        let reconnect = self.spawn_reconnect(
            old.uri.clone(),
            old.server_name.clone(),
            old.voice_channel_id.clone(),
            true,
        );
        *self.servers.reconnect_mut(slot) = Some(reconnect);
    }

    /// Keeps reconnecting to `prev`, the viewed server, in the background if we are to rejoin
    /// a call there, now that the UI shows another server; stops otherwise.
    fn set_aside_reconnect(&mut self, prev: Reconnect) {
        if prev.voice_channel_id.is_none() {
            info!(server = %prev.server_name, "stopped reconnecting to the server no longer shown");
            return;
        }
        info!(
            server = %prev.server_name,
            "reconnecting to the voice call's server in the background"
        );
        if let Some(older) = self.servers.background_reconnect.replace(prev) {
            error!(server = %older.server_name, "voice calls on two servers; ending the older one");
        }
    }

    /// Handles the end of a reconnect: puts the new connection back where the old one was and
    /// rejoins its call, or tells the UI we gave up.
    pub(super) async fn finish_reconnect(&mut self, done: ReconnectDone) {
        let Some(slot) = self.servers.reconnect_slot(|r| r.id == done.id) else {
            // Cancelled or restarted after it finished.
            if let Ok(session) = done.result {
                session.close().await;
            }
            return;
        };
        let Some(reconnect) = self.servers.reconnect_mut(slot).take() else {
            return;
        };
        let server_name = reconnect.server_name.clone();
        let session = match done.result {
            Ok(session) => session,
            Err(e) => {
                warn!(server = %server_name, ?slot, error = %e, "gave up reconnecting to the server");
                // Before the server is dropped, so the UI can tell a lost connection from a
                // failed one.
                self.update_tx
                    .emit(ClientUpdate::ConnectFailed {
                        host: reconnect.uri.host().to_string(),
                        port: reconnect.uri.port(),
                        reason: failure_reason(&e),
                    })
                    .await;
                match slot {
                    Slot::Viewed => {
                        self.update_tx.emit(ClientUpdate::Disconnected).await;
                        self.view_background().await;
                    }
                    Slot::Background => self.update_tx.emit(ClientUpdate::VoiceLeft).await,
                }
                return;
            }
        };
        info!(server = %session.server_name(), ?slot, "reconnected to the server");
        let uri = &reconnect.uri;
        let conn = self.open_connection(
            session,
            uri.host().to_string(),
            uri.port(),
            uri.fingerprint(),
        );
        if self
            .config
            .set_server_avatar(uri.host(), uri.port(), conn.server_avatar_hash.clone())
            && let Err(e) = self.save_config().await
        {
            warn!(error = %e, "failed to persist client config");
        }
        match slot {
            Slot::Viewed => {
                let users = conn.session.initial_users().to_vec();
                self.update_tx
                    .emit(self.connected_update(&conn, users))
                    .await;
                self.servers.viewed = Some(conn);
            }
            Slot::Background => self.servers.background = Some(conn),
        }
        if let Some(channel_id) = reconnect.voice_channel_id.clone() {
            info!(%channel_id, "rejoining voice after reconnecting");
            if !self.join_voice(slot, channel_id).await {
                // A background server is closed at once, as it is kept only for its call.
                self.update_tx.emit(ClientUpdate::VoiceLeft).await;
            }
        }
        self.sync_avatar_on_connect(slot).await;
    }

    /// Applies a new channel list for the server in `slot`, leaving voice first if our voice
    /// channel is no longer in it (the server removes everyone from a deleted channel's room).
    pub(super) async fn apply_channels_updated(&mut self, slot: Slot, channels: Vec<ChannelInfo>) {
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        conn.voice_channels
            .retain(|v| channels.iter().any(|c| c.id == v.channel_id));
        conn.channels = channels.clone();
        let mut left_voice = false;
        if let Some(channel_id) = conn.voice.as_ref().map(|v| v.channel_id.clone())
            && !channels.iter().any(|c| c.id == channel_id)
        {
            info!(%channel_id, "voice channel was deleted; leaving voice");
            if let Some(voice) = conn.voice.take() {
                voice.shutdown().await;
                left_voice = true;
            }
            // Normally a no-op, as the server already removed us from the room.
            if let Err(e) = conn.session.leave_voice().await {
                debug!(error = %e, "leave after voice channel deletion failed");
            }
            self.update_tx.emit(ClientUpdate::VoiceLeft).await;
        }
        if left_voice {
            self.play_sound(SoundEffect::VoiceLeave);
        }
        // Our voice channel's cap may have changed.
        self.sync_voice_bitrate().await;
        if slot == Slot::Viewed {
            self.update_tx
                .emit(ClientUpdate::ChannelsUpdated(channels))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_reasons_are_short() {
        let reason = |e: ClientError| failure_reason(&e);
        assert_eq!(reason(ClientError::Timeout("the server")), "Timed out");
        assert_eq!(
            reason(ClientError::Connection(quinn::ConnectionError::TimedOut)),
            "Timed out"
        );
        assert_eq!(
            reason(ClientError::Io(
                std::io::ErrorKind::ConnectionRefused.into()
            )),
            "Connection refused"
        );
        assert_eq!(
            reason(ClientError::Io(std::io::Error::other("no such host"))),
            "Address not found"
        );
        let rejected = |code, message: &str| ClientError::AuthRejected {
            code,
            message: message.into(),
        };
        assert_eq!(
            reason(rejected(AuthErrorCode::AuthErrorBanned, "you are banned")),
            "Banned from this server"
        );
        assert_eq!(
            reason(rejected(AuthErrorCode::AuthErrorInviteRequired, "invite")),
            "Not a member"
        );
        assert_eq!(
            reason(rejected(
                AuthErrorCode::AuthErrorInviteExpired,
                "invite code has expired"
            )),
            "Invite code has expired"
        );
        assert_eq!(
            reason(ClientError::MissingServerCertificate),
            "Server certificate missing on established QUIC connection"
        );
    }
}
