//! Async headless client actor coordinating QUIC sessions, live voice calls, local mic tests,
//! global Push-to-Talk hotkeys, and profile storage.
//!
//! Designed so any frontend (`entmoot-app` Iced GUI, CLI, or TUI) communicates exclusively via
//! [`ClientCommand`] and [`ClientUpdate`] channels without owning networking or audio internals.
//!
//! Internally the actor loop is organized by domain:
//! - `messages` — public [`ClientCommand`] / [`ClientUpdate`] IPC contract.
//! - `connection` — viewed/background connection slots, background reconnect tasks, and server
//!   event routing.
//! - `chat` — text chat sync, channels, invites, moderation, and file attachments.
//! - `voice` — voice room calls, audio device/DSP settings, Push-to-Talk, mic test, and 20 Hz
//!   telemetry.
//! - `video` — screen share and webcam publishing, remote stream viewing, PLI recovery, and
//!   source enumeration.
//! - `avatar` — local image/avatar cache initialization and avatar blob sync across servers.
//! - `profile` — our display name, saved and set across servers.

mod avatar;
mod chat;
mod connection;
mod messages;
mod moderation;
mod profile;
mod soundboard;
mod video;
mod voice;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use entmoot_audio::{LocalMicTest, SoundPlayer, default_backend};
use entmoot_video::{VideoCapabilities, probe_capabilities};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::avatar::LocalAvatar;
use crate::identity::ClientIdentity;
use crate::ptt::GlobalPttListener;
use crate::storage::{ClientConfig, ClientProfileStore, SavedInputMode, StorageError};
use crate::video::WebcamShareConfig;

use self::updater_bridge::UpdateController;

use self::avatar::AvatarEvent;
use self::connection::{
    ActiveConnection, ConnectDone, ReconnectDone, Servers, Slot, next_server_event,
};
use self::soundboard::{PlayingClips, SoundboardEvent};
use self::video::{LocalStream, PendingPublish};

pub use self::messages::{ClientCommand, ClientUpdate, Departure, ListedInvite};

/// Internal channels carrying results from background worker tasks back into the actor loop.
struct InternalSenders {
    /// Global OS Push-to-Talk key state (latest press/release always wins).
    ptt_event_tx: watch::Sender<bool>,
    /// Video decoder recovery keyframe (PLI) requests, keyed by remote video track ID.
    video_pli_tx: mpsc::UnboundedSender<u32>,
    /// Completed screen/webcam capture startups ready to open an encoder and publish.
    publish_ready_tx: mpsc::Sender<PendingPublish>,
    /// Completed or abandoned background server reconnect tasks.
    reconnect_tx: mpsc::Sender<ReconnectDone>,
    /// Completed connects to a server, as asked with [`ClientCommand::Connect`].
    connect_tx: mpsc::Sender<ConnectDone>,
    /// Completed local avatar decoding and background avatar blob upload tasks.
    avatar_tx: mpsc::Sender<AvatarEvent>,
    /// Completed soundboard clip downloads/decodes and upload preparations.
    soundboard_tx: mpsc::Sender<SoundboardEvent>,
}

/// Receiving halves paired with [`InternalSenders`], polled by [`run_client_actor`].
struct InternalReceivers {
    ptt_event_rx: watch::Receiver<bool>,
    video_pli_rx: mpsc::UnboundedReceiver<u32>,
    publish_ready_rx: mpsc::Receiver<PendingPublish>,
    reconnect_rx: mpsc::Receiver<ReconnectDone>,
    connect_rx: mpsc::Receiver<ConnectDone>,
    avatar_rx: mpsc::Receiver<AvatarEvent>,
    soundboard_rx: mpsc::Receiver<SoundboardEvent>,
}

fn internal_channels() -> (InternalSenders, InternalReceivers) {
    let (ptt_event_tx, ptt_event_rx) = watch::channel(false);
    let (video_pli_tx, video_pli_rx) = mpsc::unbounded_channel::<u32>();
    let (publish_ready_tx, publish_ready_rx) = mpsc::channel::<PendingPublish>(4);
    let (reconnect_tx, reconnect_rx) = mpsc::channel::<ReconnectDone>(2);
    let (connect_tx, connect_rx) = mpsc::channel::<ConnectDone>(2);
    let (avatar_tx, avatar_rx) = mpsc::channel::<AvatarEvent>(4);
    let (soundboard_tx, soundboard_rx) = mpsc::channel::<SoundboardEvent>(16);
    (
        InternalSenders {
            ptt_event_tx,
            video_pli_tx,
            publish_ready_tx,
            reconnect_tx,
            connect_tx,
            avatar_tx,
            soundboard_tx,
        },
        InternalReceivers {
            ptt_event_rx,
            video_pli_rx,
            publish_ready_rx,
            reconnect_rx,
            connect_rx,
            avatar_rx,
            soundboard_rx,
        },
    )
}

/// Runs the headless Entmoot client event loop until `cmd_rx` is closed.
///
/// Uses an unbounded command channel so high-frequency UI interactions (e.g. volume sliders)
/// can never drop critical state-changing commands such as mute or disconnect.
pub async fn run_client_actor(
    store: ClientProfileStore,
    mut cmd_rx: mpsc::UnboundedReceiver<ClientCommand>,
    update_tx: mpsc::Sender<ClientUpdate>,
) {
    let update_tx = UpdateSender(update_tx);
    let startup_store = store.clone();
    let (identity_res, config_res, backup_res) = tokio::task::spawn_blocking(move || {
        let identity = startup_store.load_or_create_identity();
        let config = startup_store.load_config();
        let backup = if config.is_err() {
            Some(startup_store.backup_corrupt_config())
        } else {
            None
        };
        (identity, config, backup)
    })
    .await
    .expect("startup profile loader panicked");

    let identity = match identity_res {
        Ok(id) => id,
        Err(e) => {
            update_tx
                .emit(ClientUpdate::Error(format!(
                    "Failed to load Ed25519 identity: {e}"
                )))
                .await;
            ClientIdentity::generate()
        }
    };
    let config = match config_res {
        Ok(cfg) => cfg,
        Err(e) => {
            warn!(error = %e, "failed to load client config; backing up corrupt file");
            let backup_note = match backup_res {
                Some(Ok(Some(path))) => format!(" (backed up to {})", path.display()),
                Some(Ok(None)) | None => String::new(),
                Some(Err(backup_err)) => {
                    warn!(error = %backup_err, "failed to back up corrupt config file");
                    String::new()
                }
            };
            update_tx
                .emit(ClientUpdate::Error(format!(
                    "Failed to load config.toml: {e}{backup_note}. Using defaults."
                )))
                .await;
            ClientConfig::default()
        }
    };

    let pk = identity.public_key_bytes();
    let public_key_short = format!(
        "{:02x}{:02x}{:02x}{:02x}…{:02x}{:02x}",
        pk[0], pk[1], pk[2], pk[3], pk[30], pk[31]
    );
    info!(
        identity = %store.identity_path().display(),
        public_key = %public_key_short,
        "client profile loaded"
    );
    update_tx
        .emit(ClientUpdate::ProfileLoaded {
            config: config.clone(),
            public_key_short,
        })
        .await;

    let (channels, mut rx) = internal_channels();

    let video_capabilities = tokio::task::spawn_blocking(probe_capabilities)
        .await
        .unwrap_or_default();
    let (updater, mut update_stream) = updater_bridge::start(store.update_cache_dir());

    let sound_player = SoundPlayer::new(
        Arc::new(default_backend()),
        config.playback_device_id.clone(),
    );

    let mut actor = ActorState {
        store,
        identity,
        config,
        servers: Servers::default(),
        mic_test: None,
        sound_player,
        soundboard_pcm_cache: HashMap::new(),
        soundboard_loading: HashSet::new(),
        soundboard_call_clips: PlayingClips::default(),
        soundboard_previews: PlayingClips::default(),
        last_deafen_cue: None,
        ptt_listener: None,
        channels,
        next_reconnect_id: 0,
        next_connect_id: 0,
        avatar: None,
        avatar_request: 0,
        server_avatar_request: 0,
        pending_screen_share: false,
        pending_webcam: false,
        active_webcam_config: WebcamShareConfig::default(),
        video_capabilities,
        self_muted: false,
        self_deafened: false,
        stream_ducking_enabled: true,
        stream_ducking_gain: 0.35,
        audio_reconnecting: false,
        updater,
        update_tx,
    };

    actor.load_initial_caches().await;
    actor.emit_device_list().await;
    actor.emit_video_sources().await;
    if actor.config.input_mode == SavedInputMode::PushToTalk {
        actor.rebind_global_ptt().await;
    }

    let mut telemetry_tick = tokio::time::interval(Duration::from_millis(50));
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut downlink_ping_tick = tokio::time::interval(Duration::from_millis(500));
    downlink_ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        actor.close_idle_background().await;
        let needs_ticks = actor.servers.voice().is_some() || actor.mic_test.is_some();

        tokio::select! {
            maybe_cmd = cmd_rx.recv() => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                actor.handle_command(cmd).await;
            }
            Ok(()) = rx.ptt_event_rx.changed() => {
                let pressed = *rx.ptt_event_rx.borrow_and_update();
                actor.apply_ptt_pressed(pressed).await;
            }
            maybe_pli_track = rx.video_pli_rx.recv() => {
                if let Some(track_id) = maybe_pli_track {
                    actor.handle_video_pli(track_id).await;
                }
            }
            maybe_done = rx.publish_ready_rx.recv() => {
                if let Some(done) = maybe_done {
                    actor.finish_start_stream(done).await;
                }
            }
            maybe_done = rx.reconnect_rx.recv() => {
                if let Some(done) = maybe_done {
                    actor.finish_reconnect(done).await;
                }
            }
            maybe_done = rx.connect_rx.recv() => {
                if let Some(done) = maybe_done {
                    actor.finish_connect(done).await;
                }
            }
            maybe_event = rx.avatar_rx.recv() => {
                if let Some(event) = maybe_event {
                    actor.handle_avatar_event(event).await;
                }
            }
            maybe_event = rx.soundboard_rx.recv() => {
                if let Some(event) = maybe_event {
                    actor.handle_soundboard_event(event).await;
                }
            }
            signal = update_stream.next() => {
                if let Some(update) = actor
                    .updater
                    .handle_signal(signal, actor.config.check_for_updates)
                {
                    actor.update_tx.emit(update).await;
                }
            }
            maybe_event = next_server_event(actor.servers.viewed.as_mut()) => {
                actor.handle_server_event(Slot::Viewed, maybe_event).await;
            }
            maybe_event = next_server_event(actor.servers.background.as_mut()) => {
                actor.handle_server_event(Slot::Background, maybe_event).await;
            }
            _ = telemetry_tick.tick(), if needs_ticks => {
                actor.handle_telemetry_tick().await;
            }
            _ = downlink_ping_tick.tick(), if actor.servers.voice().is_some() => {
                actor.handle_downlink_ping_tick().await;
            }
        }
    }

    actor.shutdown().await;
}

/// Sender for [`ClientUpdate`]s to the UI.
///
/// Send errors are ignored: the receiver only closes when the UI is shutting down, and the
/// actor ends soon after because its command channel closes too.
#[derive(Clone)]
pub(crate) struct UpdateSender(mpsc::Sender<ClientUpdate>);

impl UpdateSender {
    /// Sends `update`, waiting for space in the channel.
    pub(crate) async fn emit(&self, update: ClientUpdate) {
        let _ = self.0.send(update).await;
    }

    /// Sends `update` only if the channel has space, for periodic telemetry that is fine to
    /// drop when the UI falls behind.
    pub(crate) fn try_emit(&self, update: ClientUpdate) {
        let _ = self.0.try_send(update);
    }
}

struct ActorState {
    store: ClientProfileStore,
    identity: ClientIdentity,
    config: ClientConfig,
    servers: Servers,
    mic_test: Option<LocalMicTest>,
    sound_player: SoundPlayer,
    /// Decoded 48 kHz stereo PCM clips keyed by BLAKE3 blob hash.
    soundboard_pcm_cache: HashMap<String, Arc<[f32]>>,
    /// Blob hashes currently being downloaded/decoded for soundboard playback.
    soundboard_loading: HashSet<String>,
    /// Clips playing in our voice call, so one played again before it ends is dropped.
    soundboard_call_clips: PlayingClips,
    /// Clips we are previewing, so one previewed again before it ends is dropped.
    soundboard_previews: PlayingClips,
    /// When a deafen/undeafen cue last played, to avoid stacking an unmute cue on top of
    /// undeafen when unmuting automatically clears deafen.
    last_deafen_cue: Option<Instant>,
    ptt_listener: Option<GlobalPttListener>,
    channels: InternalSenders,
    next_reconnect_id: u64,
    /// Tells a connect's result from that of one it replaced.
    next_connect_id: u64,
    /// Our avatar, set on every server we connect to.
    avatar: Option<LocalAvatar>,
    /// Counts [`ClientCommand::SetAvatar`]s, so an avatar made for an earlier one is dropped.
    avatar_request: u64,
    server_avatar_request: u64,
    pending_screen_share: bool,
    pending_webcam: bool,
    active_webcam_config: WebcamShareConfig,
    video_capabilities: VideoCapabilities,
    self_muted: bool,
    self_deafened: bool,
    stream_ducking_enabled: bool,
    stream_ducking_gain: f32,
    /// Whether the voice engine was reopening a microphone or speakers at the last telemetry
    /// tick; the device list is refreshed when that changes.
    audio_reconnecting: bool,
    /// App update checks and installs.
    updater: UpdateController,
    update_tx: UpdateSender,
}

impl ActorState {
    pub(super) async fn save_config(&self) -> Result<(), StorageError> {
        let store = self.store.clone();
        let config = self.config.clone();
        tokio::task::spawn_blocking(move || store.save_config(&config))
            .await
            .map_err(|e| std::io::Error::other(format!("config save task failed: {e}")))?
    }

    async fn handle_command(&mut self, cmd: ClientCommand) {
        match cmd {
            // Connection lifecycle
            ClientCommand::Connect { uri, display_name } => {
                self.connect(uri, display_name).await;
            }
            ClientCommand::CancelConnect { host, port } => {
                self.cancel_connect(&host, port).await;
            }
            ClientCommand::Disconnect => self.disconnect().await,
            ClientCommand::LeaveServer => self.leave_server().await,
            ClientCommand::RemoveSavedServer { host, port } => {
                self.remove_saved_server(&host, port).await;
            }

            // Voice, audio settings, PTT, and mic test
            ClientCommand::JoinVoice { channel_id } => self.join_viewed_voice(channel_id).await,
            ClientCommand::LeaveVoice => self.leave_voice().await,
            ClientCommand::SetSelfMuted(muted) => self.set_self_muted(muted).await,
            ClientCommand::SetSelfDeafened(deafened) => self.set_self_deafened(deafened).await,
            ClientCommand::SetPttPressed(pressed) => self.apply_ptt_pressed(pressed).await,
            ClientCommand::SetSavedInputMode(mode) => self.set_saved_input_mode(mode).await,
            ClientCommand::SetVadThresholdDbfs(threshold) => {
                self.set_vad_threshold_dbfs(threshold).await;
            }
            ClientCommand::SetPttKey(key) => self.set_ptt_key(key).await,
            ClientCommand::SetBitrateKbps(kbps) => self.set_bitrate_kbps(kbps).await,
            ClientCommand::SetDspConfig(dsp_cfg) => self.set_dsp_config(dsp_cfg).await,
            ClientCommand::SetCaptureDevice(device_id) => self.set_capture_device(device_id).await,
            ClientCommand::SetPlaybackDevice(device_id) => {
                self.set_playback_device(device_id).await;
            }
            ClientCommand::SetSoundsEnabled(enabled) => self.set_sounds_enabled(enabled).await,
            ClientCommand::SetSoundVolume(volume) => self.set_sound_volume(volume).await,
            ClientCommand::PreviewSound(effect) => self.preview_sound(effect),
            ClientCommand::SetSoundboardVolume(volume) => self.set_soundboard_volume(volume).await,
            ClientCommand::SetSoundboardMuted(muted) => self.set_soundboard_muted(muted).await,
            ClientCommand::CreateSoundboardSound { name, emoji, path } => {
                self.create_soundboard_sound(name, emoji, path).await;
            }
            ClientCommand::RenameSoundboardSound { sound_id, name } => {
                self.rename_soundboard_sound(sound_id, name).await;
            }
            ClientCommand::SetSoundboardSoundEmoji { sound_id, emoji } => {
                self.set_soundboard_sound_emoji(sound_id, emoji).await;
            }
            ClientCommand::DeleteSoundboardSound { sound_id } => {
                self.delete_soundboard_sound(sound_id).await;
            }
            ClientCommand::PlaySoundboardSound { sound_id } => {
                self.play_soundboard_sound(sound_id).await;
            }
            ClientCommand::PreviewSoundboardSound { sound_id } => {
                self.preview_soundboard_sound(&sound_id);
            }
            ClientCommand::RefreshDevices => self.emit_device_list().await,
            ClientCommand::StartMicTest => self.start_mic_test().await,
            ClientCommand::StopMicTest => self.stop_mic_test().await,
            ClientCommand::SetTrackVolume { track_id, volume } => {
                self.set_track_volume(track_id, volume);
            }
            ClientCommand::SetTrackMuted { track_id, muted } => {
                self.set_track_muted(track_id, muted).await;
            }
            ClientCommand::SetStreamDucking { enabled, gain } => {
                self.set_stream_ducking(enabled, gain);
            }

            // Chat, channels, invites, moderation, and attachments
            ClientCommand::CreateInvite {
                role,
                max_uses,
                expires_in_secs,
            } => self.create_invite(role, max_uses, expires_in_secs).await,
            ClientCommand::CreateChannel {
                name,
                kind,
                bitrate_cap_kbps,
            } => self.create_channel(name, kind, bitrate_cap_kbps).await,
            ClientCommand::UpdateChannel {
                channel_id,
                changes,
            } => self.update_channel(channel_id, changes).await,
            ClientCommand::DeleteChannel { channel_id } => self.delete_channel(channel_id).await,
            ClientCommand::KickFromVoice { user_id } => self.kick_from_voice(user_id).await,
            ClientCommand::RemoveMember { user_id, ban } => self.remove_member(user_id, ban).await,
            ClientCommand::SetMemberRole { user_id, role } => {
                self.set_member_role(user_id, role).await;
            }
            ClientCommand::ListInvites => self.list_invites().await,
            ClientCommand::RevokeInvite { code } => self.revoke_invite(code).await,
            ClientCommand::ListBans => self.list_bans().await,
            ClientCommand::Unban { user_id } => self.unban(user_id).await,
            ClientCommand::MoveVoiceUser {
                user_id,
                target_channel_id,
            } => self.move_voice_user(user_id, target_channel_id).await,
            ClientCommand::RefreshState => self.refresh_state().await,
            ClientCommand::LoadMessages {
                channel_id,
                page,
                limit,
            } => self.load_messages(channel_id, page, limit).await,
            ClientCommand::SearchMessages {
                query,
                before_message_id,
                limit,
            } => self.search_messages(query, before_message_id, limit).await,
            ClientCommand::SendMessage {
                channel_id,
                content,
                reply_to_id,
                attachments,
            } => {
                self.send_message(channel_id, content, reply_to_id, attachments)
                    .await;
            }
            ClientCommand::AttachFiles { channel_id, paths } => {
                self.attach_files(&channel_id, paths);
            }
            ClientCommand::AttachClipboard { channel_id } => self.attach_clipboard(&channel_id),
            ClientCommand::CancelUpload { upload_id } => self.cancel_upload(upload_id),
            ClientCommand::LoadImage { hash } => self.load_image(hash),
            ClientCommand::SaveAttachment {
                attachment_id,
                hash,
                dest,
            } => self.save_attachment(attachment_id, hash, dest),
            ClientCommand::EditMessage {
                message_id,
                content,
            } => self.edit_message(message_id, content).await,
            ClientCommand::DeleteMessage { message_id } => self.delete_message(message_id).await,
            ClientCommand::ToggleReaction { message_id, emoji } => {
                self.toggle_reaction(message_id, emoji).await;
            }
            ClientCommand::MarkRead {
                channel_id,
                last_read_message_id,
            } => self.mark_read(channel_id, last_read_message_id).await,

            // Display name, avatar cache & server sync
            ClientCommand::SetDisplayName(name) => self.set_display_name(name).await,
            ClientCommand::SetAvatar { path } => self.set_avatar(path).await,
            ClientCommand::SetServerAvatar { path } => self.set_server_avatar(path).await,

            // Video publishing, viewing, and source probing
            ClientCommand::RefreshVideoSources => {
                let _ = self.emit_video_sources().await;
            }
            ClientCommand::RefreshShareSources => self.emit_share_sources_with_thumbnails().await,
            ClientCommand::StartScreenShare(config) => self.start_screen_share(config).await,
            ClientCommand::StopScreenShare => self.stop_local_stream(LocalStream::Screen).await,
            ClientCommand::SetScreenShareBitrateKbps(kbps) => {
                self.set_screen_share_bitrate_kbps(kbps);
            }
            ClientCommand::SetStreamQuality { kind, quality } => {
                self.set_stream_quality(kind, quality).await;
            }
            ClientCommand::StartWebcam(config) => self.begin_start_webcam(config).await,
            ClientCommand::StopWebcam => self.stop_local_stream(LocalStream::Webcam).await,
            ClientCommand::SetWebcamDevice(device_id) => self.set_webcam_device(device_id).await,
            ClientCommand::WatchVideoStream {
                track_id,
                include_audio,
            } => self.watch_video_stream(track_id, include_audio).await,
            ClientCommand::StopWatchingVideoStream { track_id } => {
                self.stop_watching_video_stream(track_id).await;
            }

            // Diagnostics preferences & app updater
            ClientCommand::SetShowStreamInfo(show) => {
                self.config.show_stream_info = show;
                if let Err(e) = self.save_config().await {
                    warn!(error = %e, "failed to persist client config");
                }
                debug!(show, "saved stream information visibility");
            }
            ClientCommand::SetShowAudioInfo(show) => {
                self.config.show_audio_info = show;
                if let Err(e) = self.save_config().await {
                    warn!(error = %e, "failed to persist client config");
                }
                debug!(show, "saved audio information visibility");
            }
            #[cfg(feature = "self-update")]
            ClientCommand::CheckForUpdates => {
                if let Some(update) = self.updater.check(true) {
                    self.update_tx.emit(update).await;
                }
            }
            ClientCommand::SetCheckForUpdates(enabled) => {
                self.config.check_for_updates = enabled;
                if let Err(e) = self.save_config().await {
                    warn!(error = %e, "failed to persist client config");
                }
                info!(enabled, "saved automatic update checks");
                if enabled && let Some(update) = self.updater.check(false) {
                    self.update_tx.emit(update).await;
                }
            }
            #[cfg(feature = "self-update")]
            ClientCommand::InstallUpdate => {
                if let Some(update) = self.updater.install() {
                    self.update_tx.emit(update).await;
                }
            }
        }
    }

    /// Clean shutdown when UI exits: transmit QUIC CONNECTION_CLOSE first so the server removes
    /// us from voice immediately rather than waiting for local teardown or the 30s idle timeout.
    async fn shutdown(mut self) {
        let mut open_conns: Vec<ActiveConnection> =
            [self.servers.viewed.take(), self.servers.background.take()]
                .into_iter()
                .flatten()
                .collect();
        for conn in &mut open_conns {
            conn.attachments.stop_all();
            conn.session.initiate_close();
        }
        if !open_conns.is_empty() {
            tokio::task::yield_now().await;
        }

        if let Some(ptt) = self.ptt_listener.take() {
            let _ = tokio::task::spawn_blocking(move || drop(ptt)).await;
        }
        let sound_player = self.sound_player;
        let _ = tokio::task::spawn_blocking(move || sound_player.stop()).await;
        if let Some(test) = self.mic_test.take() {
            let _ = tokio::task::spawn_blocking(move || test.stop()).await;
        }
        for conn in open_conns {
            if let Some(voice) = conn.voice {
                voice.shutdown().await;
            }
            let _ = tokio::time::timeout(Duration::from_millis(500), conn.session.close()).await;
        }
    }
}

#[cfg(feature = "self-update")]
mod updater_bridge {
    use std::path::PathBuf;

    use entmoot_updater::{self as update, UpdateEvent, Updater};
    use tokio::sync::mpsc;

    use super::ClientUpdate;

    pub(super) struct UpdateController(Updater);

    pub(super) struct UpdateStream {
        rx: mpsc::UnboundedReceiver<UpdateEvent>,
        tick: tokio::time::Interval,
    }

    pub(super) fn start(cache_dir: PathBuf) -> (UpdateController, UpdateStream) {
        let (updater, rx) = Updater::new(cache_dir);
        update::spawn_cleanup();
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + update::FIRST_CHECK_DELAY,
            update::CHECK_INTERVAL,
        );
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        (UpdateController(updater), UpdateStream { rx, tick })
    }

    impl UpdateController {
        pub(super) fn check(&mut self, manual: bool) -> Option<ClientUpdate> {
            self.0.check(manual).map(ClientUpdate::UpdateStatus)
        }

        pub(super) fn install(&mut self) -> Option<ClientUpdate> {
            self.0.install().map(ClientUpdate::UpdateStatus)
        }

        pub(super) fn handle_signal(
            &mut self,
            signal: UpdateSignal,
            check_for_updates: bool,
        ) -> Option<ClientUpdate> {
            match signal {
                UpdateSignal::Tick => check_for_updates.then(|| self.check(false)).flatten(),
                UpdateSignal::Event(event) => self.0.handle(event).map(ClientUpdate::UpdateStatus),
            }
        }
    }

    pub(super) enum UpdateSignal {
        Tick,
        Event(UpdateEvent),
    }

    impl UpdateStream {
        pub(super) async fn next(&mut self) -> UpdateSignal {
            tokio::select! {
                _ = self.tick.tick() => UpdateSignal::Tick,
                maybe_event = self.rx.recv() => match maybe_event {
                    Some(event) => UpdateSignal::Event(event),
                    None => std::future::pending().await,
                },
            }
        }
    }
}

#[cfg(not(feature = "self-update"))]
mod updater_bridge {
    use std::path::PathBuf;

    use super::ClientUpdate;

    pub(super) struct UpdateController;
    pub(super) struct UpdateStream;
    pub(super) enum UpdateSignal {}

    pub(super) fn start(_cache_dir: PathBuf) -> (UpdateController, UpdateStream) {
        (UpdateController, UpdateStream)
    }

    impl UpdateController {
        pub(super) fn check(&mut self, _manual: bool) -> Option<ClientUpdate> {
            None
        }

        pub(super) fn handle_signal(
            &mut self,
            signal: UpdateSignal,
            _check_for_updates: bool,
        ) -> Option<ClientUpdate> {
            match signal {}
        }
    }

    impl UpdateStream {
        pub(super) async fn next(&mut self) -> UpdateSignal {
            std::future::pending().await
        }
    }
}
