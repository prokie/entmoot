//! Applying [`ClientUpdate`] events emitted by `entmoot-client-core`.

use std::collections::HashMap;
use std::time::Instant;

use entmoot_client_core::{
    ClientCommand, ClientUpdate, Departure, MessagePage, UpdateStatus, VideoTelemetrySnapshot,
    VoiceTelemetrySnapshot,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{ChannelKind, Role, UserInfo, VideoStreamKind, VoiceChannelParticipants};
use iced::Task;
use iced::widget::operation;

use crate::COMPOSER_INPUT_ID;
use crate::attachments::{self, ImageCache, PendingUploads, SaveState};
use crate::chat::ChatStore;
use crate::message::{ActiveStage, Message, ServerSettingsPage};
use crate::state::{ConnectedServerState, EntmootApp, LocalVideoState, MentionPicker};
use crate::stats::Counter;
use crate::subscription::parse_markdown;

impl EntmootApp {
    pub(super) fn apply_core_update(&mut self, update: ClientUpdate) -> Task<Message> {
        match update {
            ClientUpdate::UpdateStatus(status) => {
                if update_news(&self.update_status, &status) {
                    self.update_banner_dismissed = false;
                }
                self.update_status = status;
            }
            ClientUpdate::ProfileLoaded {
                config,
                public_key_short,
            } => {
                self.display_name.clone_from(&config.display_name);
                self.display_name_input = config.display_name;
                self.bitrate_kbps = config.audio_bitrate_kbps;
                self.input_mode = config.input_mode;
                self.vad_threshold_dbfs = config.vad_threshold_dbfs;
                self.ptt_key = config.ptt_key;
                self.dsp_config = config.dsp;
                self.capture_device_id = config.capture_device_id;
                self.playback_device_id = config.playback_device_id;
                self.webcam_device_id = config.webcam_device_id;
                self.sounds_enabled = config.sounds_enabled;
                self.sound_volume = config.sound_volume.clamp(0.0, 1.0);
                self.soundboard_volume = config.soundboard_volume.clamp(0.0, 1.0);
                self.soundboard_muted = config.soundboard_muted;
                self.screen_quality = config
                    .screen_share_quality
                    .sanitized(VideoStreamKind::VideoStreamScreen);
                self.webcam_quality = config
                    .webcam_quality
                    .sanitized(VideoStreamKind::VideoStreamWebcam);
                self.show_stream_info = config.show_stream_info;
                self.show_audio_info = config.show_audio_info;
                self.check_for_updates = config.check_for_updates;
                self.screen_source_remembered = config.screen_share_restore_token.is_some();
                self.saved_servers = config.servers;
                self.public_key_short = public_key_short;
            }
            ClientUpdate::DevicesUpdated(devices) => {
                self.audio_devices = devices;
            }
            ClientUpdate::PttStatusChanged(status) => {
                self.ptt_status = status;
            }
            ClientUpdate::PttPressedChanged(pressed) => {
                self.ptt_pressed = pressed;
            }
            ClientUpdate::MicTestUpdate { running, snapshot } => {
                self.mic_test_running = running;
                self.mic_test_snapshot = snapshot;
            }
            ClientUpdate::Connecting { host, port } => {
                self.connect_failures.remove(&(host.clone(), port));
                self.connecting.insert((host, port));
                self.error_banner = None;
            }
            ClientUpdate::ConnectFailed { host, port, reason } => {
                self.handle_connect_failed(host, port, reason);
            }
            // Stopped on purpose: not connected, rather than failed.
            ClientUpdate::ConnectCancelled { host, port } => {
                self.connecting.remove(&(host, port));
            }
            ClientUpdate::Connected {
                server_name,
                server_avatar_hash,
                host,
                port,
                server_fingerprint,
                self_user,
                channels,
                users,
                read_states,
                voice_channels,
                soundboard_sounds,
                saved_servers,
            } => {
                let key = (host.clone(), port);
                self.connecting.remove(&key);
                self.connect_failures.remove(&key);
                self.close_all_settings();
                self.saved_servers = saved_servers;
                if server_avatar_hash.is_none() {
                    self.server_avatars.remove(&key);
                }
                let same_server = |c: &ConnectedServerState| c.host == host && c.port == port;
                // Back to the server of our call as we left it, or to the viewed server after
                // reconnecting to it.
                let kept = match self.background.take_if(|c| same_server(c)) {
                    Some(conn) => Some(conn),
                    None => self
                        .connected
                        .take_if(|c| same_server(c) && c.reconnect_attempt.is_some())
                        .map(|mut conn| {
                            conn.set_aside();
                            conn
                        }),
                };
                // A server coming back by itself leaves another one's status card alone.
                if kept.is_none() || self.offline_server.as_ref().is_none_or(|k| *k == key) {
                    self.show_connected_server();
                }
                let previous = self.connected.take();
                // A dropped server the core stops reconnecting to, as we show another one,
                // unless it keeps our call.
                if let Some(prev) = previous.as_ref().filter(|p| {
                    p.reconnect_attempt.is_some()
                        && (kept.is_some() || p.active_voice_channel.is_none())
                }) {
                    self.connect_failures
                        .insert((prev.host.clone(), prev.port), "Connection lost".into());
                }
                if let Some(mut conn) = kept {
                    conn.reconnect_attempt = None;
                    conn.server_name = server_name;
                    conn.server_avatar_hash = server_avatar_hash;
                    conn.fingerprint = server_fingerprint;
                    conn.self_user = self_user;
                    conn.channels = channels;
                    conn.users = users;
                    conn.soundboard_sounds = soundboard_sounds;
                    let renamed = conn.chat.set_members(&conn.users);
                    conn.voice_channel_participants = voice_channels
                        .into_iter()
                        .map(|c| (c.channel_id, c.participants))
                        .collect();
                    let (load, _) = conn.forget_deleted_channels();
                    let load = load.or_else(|| {
                        conn.selected_text_channel
                            .clone()
                            .filter(|id| conn.chat.begin_initial_load(id))
                    });
                    self.connected = Some(conn);
                    if let Some(channel_id) = load {
                        self.load_messages(channel_id, MessagePage::Newest);
                    }
                    self.sync_images();
                    // Keeps the error that brought us back, if any.
                    return Task::batch(renamed.into_iter().map(parse_markdown));
                }
                self.error_banner = None;
                match previous {
                    // Our call continues while we look at another server.
                    Some(mut prev) if prev.active_voice_channel.is_some() => {
                        prev.set_aside();
                        self.background = Some(prev);
                    }
                    _ if self.background.is_none() => {
                        self.telemetry = VoiceTelemetrySnapshot::default();
                        self.rates.clear();
                        self.last_downlink_sample_seq = 0;
                    }
                    _ => {}
                }
                let first_text = channels
                    .iter()
                    .find(|c| c.kind == ChannelKind::ChannelText as i32)
                    .map(|c| c.id.clone());
                let mut chat = ChatStore::from_read_states(read_states);
                chat.set_members(&users);
                let initial_load = first_text
                    .as_ref()
                    .filter(|id| chat.begin_initial_load(id))
                    .cloned();

                self.connected = Some(ConnectedServerState {
                    server_name,
                    server_avatar_hash,
                    host,
                    port,
                    fingerprint: server_fingerprint,
                    self_user,
                    channels,
                    users,
                    selected_text_channel: first_text,
                    active_stage: ActiveStage::TextChat,
                    show_members: true,
                    chat,
                    active_voice_channel: None,
                    assigned_track_id: None,
                    voice_participants: Vec::new(),
                    voice_channel_participants: voice_channels
                        .into_iter()
                        .map(|c| (c.channel_id, c.participants))
                        .collect(),
                    active_speakers: Vec::new(),
                    voice_bitrate_kbps: 0,
                    video_streams: Vec::new(),
                    watched_streams: Vec::new(),
                    stream_viewers: HashMap::new(),
                    screen_share: LocalVideoState::Idle,
                    webcam: LocalVideoState::Idle,
                    latest_invite: None,
                    channel_dialog: None,
                    channel_drag: None,
                    voice_user_drag: None,
                    share_dialog: None,
                    confirm_leave: false,
                    confirm_removal: None,
                    confirm_owner: None,
                    server_settings: None,
                    soundboard_sounds,
                    soundboard_open: false,
                    soundboard_filter_input: String::new(),
                    soundboard_name_input: String::new(),
                    soundboard_emoji_input: String::new(),
                    emoji_picker: None,
                    soundboard_pending_file: None,
                    soundboard_uploading: false,
                    last_soundboard_played: None,
                    server_menu_open: false,
                    participant_menu: None,
                    profile: None,
                    uploads: PendingUploads::default(),
                    images: ImageCache::default(),
                    saves: HashMap::new(),
                    animation_now: Instant::now(),
                    image_viewer: None,
                    search: None,
                    files_hovering: false,
                    composer_paste: None,
                    mention_picker: MentionPicker::default(),
                    send_after_uploads: None,
                    reconnect_attempt: None,
                });

                if let Some(channel_id) = initial_load {
                    self.load_messages(channel_id, MessagePage::Newest);
                }
            }
            ClientUpdate::ConnectionLost { host, port } => {
                if self
                    .voice_server()
                    .is_some_and(|c| c.host == host && c.port == port)
                {
                    self.reset_voice_ui_state();
                }
                for conn in [self.connected.as_mut(), self.background.as_mut()]
                    .into_iter()
                    .flatten()
                    .filter(|c| c.host == host && c.port == port)
                {
                    conn.connection_lost();
                }
            }
            ClientUpdate::Reconnecting {
                host,
                port,
                attempt,
            } => {
                for conn in [self.connected.as_mut(), self.background.as_mut()]
                    .into_iter()
                    .flatten()
                    .filter(|c| c.host == host && c.port == port && c.reconnect_attempt.is_some())
                {
                    conn.reconnect_attempt = Some(attempt);
                }
            }
            ClientUpdate::Disconnected => {
                self.connected = None;
                self.capture_thumbnails.clear();
                // The join panel, or the status card shown in its place.
                self.show_join_panel = true;
                // A call on a background server continues.
                if self.background.is_none() {
                    self.reset_voice_ui_state();
                }
            }
            ClientUpdate::LeftServer {
                server_name,
                saved_servers,
                departure,
            } => {
                self.saved_servers = saved_servers;
                self.forget_unsaved_servers();
                match departure {
                    Departure::Left => self.show_toast(format!("You left {server_name}.")),
                    Departure::Removed => {
                        self.error_banner = Some(format!(
                            "You were removed from {server_name}. A new invite brings you back."
                        ));
                    }
                    Departure::Banned => {
                        self.error_banner = Some(format!("You were banned from {server_name}."));
                    }
                }
            }
            ClientUpdate::SavedServerRemoved {
                server_name,
                saved_servers,
            } => {
                self.saved_servers = saved_servers;
                self.forget_unsaved_servers();
                self.show_toast(format!("Removed {server_name} from your servers."));
            }
            ClientUpdate::ChannelsUpdated(channels) => {
                let Some(conn) = self.connected.as_mut() else {
                    return Task::none();
                };
                conn.channels = channels;
                let (load, cancelled) = conn.forget_deleted_channels();
                for upload_id in cancelled {
                    self.send_cmd(ClientCommand::CancelUpload { upload_id });
                }
                if let Some(channel_id) = load {
                    self.load_messages(channel_id, MessagePage::Newest);
                }
                self.sync_images();
            }
            ClientUpdate::ChannelCreated(channel) => {
                let Some(conn) = self.connected.as_mut() else {
                    return Task::none();
                };
                let text_channel_id =
                    (channel.kind == ChannelKind::ChannelText as i32).then(|| channel.id.clone());
                // The pushed channel list usually comes first; until it does, show the channel
                // last in its section, where the server puts new channels.
                if !conn.channels.iter().any(|c| c.id == channel.id) {
                    conn.channels.push(channel);
                    conn.channels.sort_by_key(|c| c.kind);
                }
                if let Some(channel_id) = text_channel_id {
                    return self.handle_message(Message::SelectTextChannel(channel_id));
                }
            }
            ClientUpdate::UsersUpdated(users) => {
                let renamed = self.connected.as_mut().map(|conn| {
                    conn.users = users;
                    conn.chat.set_members(&conn.users)
                });
                self.sync_images();
                return Task::batch(renamed.into_iter().flatten().map(parse_markdown));
            }
            ClientUpdate::MemberLeft { user_id } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.users.retain(|u| u.id != user_id);
                    conn.confirm_removal.take_if(|c| c.user_id == user_id);
                    conn.confirm_owner.take_if(|id| *id == user_id);
                }
                self.sync_images();
            }
            ClientUpdate::UserUpdated(user) => {
                let renamed = self.connected.as_mut().map(|conn| {
                    if user.id == conn.self_user.id {
                        // Another device of ours may have renamed us, or an admin changed our
                        // role; we stay online here.
                        conn.self_user = UserInfo {
                            online: true,
                            ..user.clone()
                        };
                        if !conn.can_manage_channels() {
                            // Invites & Bans is for Admins and Owners only.
                            if let Some(settings) = conn.server_settings.as_mut() {
                                settings.invites = None;
                                settings.bans = None;
                                if settings.page == ServerSettingsPage::InvitesAndBans {
                                    settings.page = ServerSettingsPage::Overview;
                                }
                            }
                            conn.confirm_removal = None;
                        }
                        if conn.self_user.role != Role::Owner as i32 {
                            conn.confirm_owner = None;
                        }
                    }
                    let renamed = conn.chat.set_members(std::slice::from_ref(&user));
                    for stream in conn
                        .video_streams
                        .iter_mut()
                        .filter(|s| s.owner_user_id == user.id)
                    {
                        stream.owner_display_name.clone_from(&user.display_name);
                    }
                    match conn.users.iter_mut().find(|u| u.id == user.id) {
                        Some(existing) => *existing = user,
                        None => conn.users.push(user),
                    }
                    renamed
                });
                self.sync_images();
                return Task::batch(renamed.into_iter().flatten().map(parse_markdown));
            }
            ClientUpdate::VoiceJoined {
                channel_id,
                assigned_track_id,
                participants,
                active_streams,
                active_speakers,
                bitrate_kbps,
            } => {
                // The background server's only while rejoining its call after reconnecting.
                if let Some(conn) = self.voice_server_mut() {
                    // Rejoining after a reconnect keeps what the user was looking at.
                    if conn.active_voice_channel.as_deref() != Some(channel_id.as_str()) {
                        conn.active_stage = ActiveStage::VoiceStage;
                    }
                    conn.reconnect_attempt = None;
                    conn.active_voice_channel = Some(channel_id);
                    conn.voice_bitrate_kbps = bitrate_kbps;
                    conn.assigned_track_id = Some(assigned_track_id);
                    conn.voice_participants = participants;
                    conn.active_speakers = active_speakers;
                    conn.reset_video();
                    conn.video_streams = active_streams;
                }
                self.reset_voice_ui_state();
            }
            ClientUpdate::VoiceBitrateChanged(kbps) => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.voice_bitrate_kbps = kbps;
                }
            }
            ClientUpdate::VoiceParticipantsUpdated(participants) => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.voice_participants = participants;
                    conn.sync_voice_user_drag();
                }
            }
            ClientUpdate::VoiceChannelParticipantsUpdated(VoiceChannelParticipants {
                channel_id,
                participants,
            }) => {
                if let Some(conn) = self.connected.as_mut() {
                    if participants.is_empty() {
                        conn.voice_channel_participants.remove(&channel_id);
                    } else {
                        conn.voice_channel_participants
                            .insert(channel_id, participants);
                    }
                    conn.sync_voice_user_drag();
                }
            }
            ClientUpdate::ActiveSpeakersUpdated(speakers) => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.active_speakers = speakers;
                }
            }
            ClientUpdate::KickedFromVoice {
                channel_id,
                by_user_id,
            } => {
                if let Some(conn) = self.voice_server() {
                    let channel = conn
                        .channels
                        .iter()
                        .find(|c| c.id == channel_id)
                        .map_or("voice", |c| c.name.as_str());
                    let by = conn
                        .users
                        .iter()
                        .find(|u| u.id == by_user_id)
                        .map_or("an admin", |u| u.display_name.as_str());
                    let text = format!("{by} removed you from {channel}.");
                    self.show_toast(text);
                }
            }
            ClientUpdate::MovedInVoice {
                channel_id,
                by_user_id,
            } => {
                if let Some(conn) = self.voice_server() {
                    let channel = conn
                        .channels
                        .iter()
                        .find(|c| c.id == channel_id)
                        .map_or("another voice channel", |c| c.name.as_str());
                    let by = conn
                        .users
                        .iter()
                        .find(|u| u.id == by_user_id)
                        .map_or("an admin", |u| u.display_name.as_str());
                    let text = format!("{by} moved you to {channel}.");
                    self.show_toast(text);
                }
            }
            ClientUpdate::MovedToAfk { channel_name, idle } => {
                let minutes = idle.as_secs() / 60;
                let idle = if minutes == 1 {
                    "a minute".to_string()
                } else {
                    format!("{minutes} minutes")
                };
                self.show_toast(format!(
                    "Moved to {channel_name} after {idle} without speaking."
                ));
            }
            ClientUpdate::VoiceLeft => {
                let mut mark_read = None;
                self.capture_thumbnails.clear();
                // A background server is kept only for its call.
                if self.background.take().is_none()
                    && let Some(conn) = self.connected.as_mut()
                {
                    conn.active_voice_channel = None;
                    conn.assigned_track_id = None;
                    conn.voice_participants.clear();
                    conn.active_speakers.clear();
                    conn.reset_video();
                    conn.active_stage = ActiveStage::TextChat;
                    if let Some(ch_id) = conn.selected_text_channel.clone() {
                        mark_read = conn.chat.mark_channel_visible(&ch_id);
                    }
                }
                self.reset_voice_ui_state();
                if let Some((channel_id, last_read_message_id)) = mark_read {
                    self.send_cmd(ClientCommand::MarkRead {
                        channel_id,
                        last_read_message_id,
                    });
                }
            }
            ClientUpdate::VoiceTelemetry(snap) => {
                let now = Instant::now();
                let path = &snap.path;
                self.rates
                    .sample(Counter::PathSentPackets, path.sent_packets, now);
                self.rates
                    .sample(Counter::PathLostPackets, path.lost_packets, now);
                if path.downlink_sample_seq != self.last_downlink_sample_seq
                    && path.downlink_sent_packets > 0
                {
                    self.last_downlink_sample_seq = path.downlink_sample_seq;
                    self.rates.sample(
                        Counter::PathDownlinkSentPackets,
                        path.downlink_sent_packets,
                        now,
                    );
                    self.rates.sample(
                        Counter::PathDownlinkLostPackets,
                        path.downlink_lost_packets,
                        now,
                    );
                }
                self.rates.sample(Counter::PathTxBytes, path.tx_bytes, now);
                self.rates.sample(Counter::PathRxBytes, path.rx_bytes, now);
                self.rates
                    .sample(Counter::VoiceTxBytes, snap.bytes_sent, now);
                for &old_id in self.telemetry.remote_tracks.keys() {
                    if !snap.remote_tracks.contains_key(&old_id) {
                        self.rates.forget(Counter::VoiceTrackBytes(old_id));
                    }
                }
                for (&track_id, track) in &snap.remote_tracks {
                    self.rates.sample(
                        Counter::VoiceTrackBytes(track_id),
                        track.jitter.bytes_received,
                        now,
                    );
                }
                self.telemetry = snap;
            }
            ClientUpdate::VideoStreamsUpdated(streams) => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.video_streams = streams;
                }
            }
            ClientUpdate::StreamViewersUpdated { track_id, user_ids } => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.stream_viewers.insert(track_id, user_ids);
                }
            }
            ClientUpdate::VideoTelemetry(snap) => {
                let now = Instant::now();
                if let Some(publishing) = &snap.publishing {
                    self.rates
                        .sample(Counter::PublishFrames, publishing.frames_sent, now);
                    self.rates
                        .sample(Counter::PublishBytes, publishing.bytes_sent, now);
                    self.rates
                        .sample(Counter::PublishCaptured, publishing.frames_captured, now);
                    if publishing.audio_codec.is_some() {
                        self.rates.sample(
                            Counter::PublishAudioBytes,
                            publishing.audio_bytes_sent,
                            now,
                        );
                    } else {
                        self.rates.forget(Counter::PublishAudioBytes);
                    }
                } else {
                    self.rates.forget(Counter::PublishAudioBytes);
                }
                if let Some(webcam) = &snap.webcam_publishing {
                    self.rates
                        .sample(Counter::WebcamFrames, webcam.frames_sent, now);
                    self.rates
                        .sample(Counter::WebcamBytes, webcam.bytes_sent, now);
                    self.rates
                        .sample(Counter::WebcamCaptured, webcam.frames_captured, now);
                }
                for (track_id, watching) in &snap.watching {
                    let [frames, shown, bytes, dropped] = Counter::watching(*track_id);
                    self.rates.sample(frames, watching.frames_decoded, now);
                    self.rates.sample(shown, watching.frames_shown, now);
                    self.rates.sample(bytes, watching.bytes_received, now);
                    self.rates.sample(dropped, watching.frames_dropped, now);
                }
                self.video_telemetry = snap;
            }
            ClientUpdate::VideoSourcesUpdated {
                capture_targets,
                webcam_devices,
                app_audio_sources,
                ..
            } => {
                self.capture_targets = capture_targets;
                self.webcam_devices = webcam_devices;
                self.app_audio_sources = app_audio_sources;
                if let Some(conn) = self.connected.as_mut()
                    && let Some(dialog) = conn.share_dialog.as_mut()
                {
                    dialog.sync_sources(&self.capture_targets, &self.app_audio_sources);
                }
            }
            ClientUpdate::CaptureThumbnails(thumbs) => {
                if self
                    .connected
                    .as_ref()
                    .is_some_and(|conn| conn.share_dialog.is_some())
                {
                    self.capture_thumbnails = thumbs
                        .into_iter()
                        .map(|(id, t)| {
                            (
                                id,
                                iced::widget::image::Handle::from_rgba(
                                    t.width,
                                    t.height,
                                    t.rgba.to_vec(),
                                ),
                            )
                        })
                        .collect();
                }
            }
            ClientUpdate::ScreenShareStarted {
                info,
                backend_label,
                preview,
            } => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.screen_share = LocalVideoState::Live {
                        info,
                        backend_label,
                        preview,
                        hidden: false,
                    };
                }
            }
            ClientUpdate::ScreenShareSourceRemembered(remembered) => {
                self.screen_source_remembered = remembered;
            }
            ClientUpdate::ScreenShareCancelled | ClientUpdate::ScreenShareStopped => {
                if let Some(conn) = self.voice_server_mut() {
                    let ended = std::mem::replace(&mut conn.screen_share, LocalVideoState::Idle);
                    conn.forget_viewers(&ended);
                }
                self.rates.forget(Counter::PublishFrames);
                self.rates.forget(Counter::PublishBytes);
                self.rates.forget(Counter::PublishAudioBytes);
                self.rates.forget(Counter::PublishCaptured);
            }
            ClientUpdate::WebcamStarted {
                info,
                backend_label,
                preview,
            } => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.webcam = LocalVideoState::Live {
                        info,
                        backend_label,
                        preview,
                        hidden: false,
                    };
                }
            }
            ClientUpdate::WebcamCancelled | ClientUpdate::WebcamStopped => {
                if let Some(conn) = self.voice_server_mut() {
                    let ended = std::mem::replace(&mut conn.webcam, LocalVideoState::Idle);
                    conn.forget_viewers(&ended);
                }
                self.rates.forget(Counter::WebcamFrames);
                self.rates.forget(Counter::WebcamBytes);
                self.rates.forget(Counter::WebcamCaptured);
            }
            ClientUpdate::StreamSourceClosed(kind) => self.show_toast(match kind {
                VideoStreamKind::VideoStreamScreen => {
                    "Screen share stopped: what you were sharing was closed."
                }
                VideoStreamKind::VideoStreamWebcam => {
                    "Webcam stopped: the camera was disconnected."
                }
            }),
            ClientUpdate::VideoStreamWatching {
                track_id,
                frame_slot,
            } => {
                if let Some(conn) = self.voice_server_mut() {
                    match conn
                        .watched_streams
                        .iter_mut()
                        .find(|(id, _)| *id == track_id)
                    {
                        Some(entry) => entry.1 = frame_slot,
                        None => conn.watched_streams.push((track_id, frame_slot)),
                    }
                }
            }
            ClientUpdate::VideoStreamUnwatched { track_id } => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.watched_streams.retain(|(id, _)| *id != track_id);
                }
                for counter in Counter::watching(track_id) {
                    self.rates.forget(counter);
                }
            }
            ClientUpdate::InviteCreated { uri } => {
                if self
                    .connected
                    .as_ref()
                    .and_then(|conn| conn.server_settings.as_ref())
                    .is_some_and(|settings| settings.page == ServerSettingsPage::InvitesAndBans)
                {
                    // Made in Invites & Bans, whose list shows it first once listed again.
                    self.send_cmd(ClientCommand::ListInvites);
                    self.show_toast("Invite created");
                } else if let Some(conn) = self.connected.as_mut() {
                    conn.latest_invite = Some(uri.to_string());
                }
            }
            ClientUpdate::InvitesListed(invites) => {
                if let Some(settings) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.server_settings.as_mut())
                {
                    settings.invites = Some(invites);
                }
            }
            ClientUpdate::BansListed(bans) => {
                if let Some(settings) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.server_settings.as_mut())
                {
                    settings.bans = Some(bans);
                }
            }
            ClientUpdate::MessagesLoaded {
                channel_id,
                page,
                result: Ok(history),
            } => {
                let visible = self.visible_text_channel_id();
                let outcome = self.connected.as_mut().map(|conn| {
                    conn.chat
                        .apply_messages_loaded(channel_id, &page, history, visible.as_deref())
                });
                if let Some(outcome) = outcome {
                    return self.apply_chat_outcome(outcome);
                }
            }
            ClientUpdate::MessagesLoaded {
                channel_id,
                page,
                result: Err(error),
            } => {
                if self
                    .connected
                    .as_mut()
                    .is_some_and(|conn| conn.chat.load_failed(&channel_id, &page))
                {
                    self.load_messages(channel_id, MessagePage::Newest);
                }
                self.error_banner = Some(format!("Load messages failed: {error}"));
            }
            ClientUpdate::MessageSearchFinished {
                query,
                before_message_id,
                result,
            } => {
                if let Some(search) = self.connected.as_mut().and_then(|c| c.search.as_mut()) {
                    search.apply_results(&query, before_message_id, result);
                }
            }
            ClientUpdate::ChatEvent(ev) => {
                let visible = self.visible_text_channel_id();
                let outcome = self.connected.as_mut().map(|conn| {
                    if let Some(search) = conn.search.as_mut() {
                        search.apply_chat_event(&ev);
                    }
                    let self_id = conn.self_user.id.clone();
                    conn.chat.apply_chat_event(ev, &self_id, visible.as_deref())
                });
                if let Some(outcome) = outcome {
                    return self.apply_chat_outcome(outcome);
                }
            }
            ClientUpdate::FilesPasted { channel_id, paths } => {
                let Some(conn) = self.connected.as_mut() else {
                    return Task::none();
                };
                if let Some(paste) = conn.composer_paste.take()
                    && paste.channel_id == channel_id
                    && conn.chat.draft(&channel_id) == paste.after
                {
                    conn.chat.set_draft(&channel_id, paste.before);
                }
                self.send_cmd(ClientCommand::AttachFiles { channel_id, paths });
            }
            ClientUpdate::UploadStarted {
                upload_id,
                channel_id,
                filename,
                size_bytes,
            } => {
                let visible =
                    self.visible_text_channel_id().as_deref() == Some(channel_id.as_str());
                let Some(conn) = self.connected.as_mut() else {
                    return Task::none();
                };
                if !conn
                    .uploads
                    .start(channel_id, upload_id, filename, size_bytes)
                {
                    self.send_cmd(ClientCommand::CancelUpload { upload_id });
                    self.error_banner = Some(format!(
                        "A message can attach at most {} files",
                        attachments::MAX_ATTACHMENTS_PER_MESSAGE
                    ));
                } else if visible {
                    // Attaching with the + button, a drop or a paste outside the composer leaves
                    // it without focus; focus it so Enter sends the files.
                    return operation::is_focused(COMPOSER_INPUT_ID).then(|focused| {
                        if focused {
                            Task::none()
                        } else {
                            operation::focus(COMPOSER_INPUT_ID)
                        }
                    });
                }
            }
            ClientUpdate::UploadProgress {
                upload_id,
                sent_bytes,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.uploads.progress(upload_id, sent_bytes);
                }
            }
            ClientUpdate::UploadFinished { upload_id, hash } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.uploads.finish(upload_id, Ok(hash));
                }
                self.send_after_uploads();
            }
            ClientUpdate::UploadFailed { upload_id, error } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.uploads.finish(upload_id, Err(error));
                }
                self.send_after_uploads();
            }
            ClientUpdate::ImageLoaded { hash, result } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.images.loaded(hash, result, Instant::now());
                    if conn
                        .server_avatar_hash
                        .as_deref()
                        .and_then(|h| BlobHash::parse(h).ok())
                        == Some(hash)
                        && let Some(crate::attachments::ImageSlot::Ready(img)) =
                            conn.images.get(&hash)
                    {
                        self.server_avatars
                            .insert((conn.host.clone(), conn.port), img.first().clone());
                    }
                }
            }
            ClientUpdate::SaveProgress {
                attachment_id,
                received_bytes,
            } => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(SaveState::Saving { received_bytes: r }) =
                        conn.saves.get_mut(&attachment_id)
                {
                    *r = received_bytes;
                }
            }
            ClientUpdate::SaveFinished {
                attachment_id,
                path,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.saves.insert(attachment_id, SaveState::Saved(path));
                }
            }
            ClientUpdate::SaveFailed {
                attachment_id,
                error,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.saves.insert(attachment_id, SaveState::Failed(error));
                }
            }
            ClientUpdate::DisplayNameChanged(name) => {
                self.display_name_input.clone_from(&name);
                self.display_name = name;
            }
            ClientUpdate::AvatarChanged(image) => {
                self.own_avatar = image.and_then(|image| {
                    let frame = image.frames.into_iter().next()?;
                    Some(iced::widget::image::Handle::from_rgba(
                        image.width,
                        image.height,
                        frame.rgba,
                    ))
                });
            }
            ClientUpdate::ServerAvatarUpdated {
                host,
                port,
                avatar_hash,
                saved_servers,
            } => {
                self.saved_servers = saved_servers;
                if avatar_hash.is_none() {
                    self.server_avatars.remove(&(host.clone(), port));
                }
                if let Some(conn) = self.background.as_mut()
                    && conn.host == host
                    && conn.port == port
                {
                    conn.server_avatar_hash = avatar_hash.clone();
                }
                if let Some(conn) = self.connected.as_mut()
                    && conn.host == host
                    && conn.port == port
                {
                    conn.server_avatar_hash = avatar_hash;
                    self.sync_images();
                    if let Some(conn) = self.connected.as_ref()
                        && let Some(hash) = conn
                            .server_avatar_hash
                            .as_deref()
                            .and_then(|h| BlobHash::parse(h).ok())
                        && let Some(crate::attachments::ImageSlot::Ready(img)) =
                            conn.images.get(&hash)
                    {
                        self.server_avatars
                            .insert((host, port), img.first().clone());
                    }
                }
            }
            ClientUpdate::ServerAvatarCached { host, port, image } => {
                if let Some(frame) = image.frames.into_iter().next() {
                    self.server_avatars.insert(
                        (host, port),
                        iced::widget::image::Handle::from_rgba(
                            image.width,
                            image.height,
                            frame.rgba,
                        ),
                    );
                }
            }
            ClientUpdate::SoundboardUpdated(sounds) => {
                if let Some(conn) = self.connected.as_mut() {
                    // A clip deleted while being renamed takes its name field with it (and its
                    // emoji picker, in `close_hidden_emoji_picker`).
                    if let Some(settings) = conn.server_settings.as_mut() {
                        settings
                            .clip_rename
                            .take_if(|rename| !sounds.iter().any(|s| s.id == rename.sound_id));
                    }
                    conn.soundboard_sounds = sounds;
                }
            }
            ClientUpdate::SoundboardUploadFinished { result } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.soundboard_uploading = false;
                    if let Ok(sound) = result {
                        conn.soundboard_name_input.clear();
                        conn.soundboard_emoji_input.clear();
                        conn.soundboard_pending_file = None;
                        self.show_toast(format!("Added \"{}\" to soundboard.", sound.name));
                    }
                }
            }
            ClientUpdate::SoundboardPlayed {
                sound_id,
                triggered_by_user_id,
            } => {
                if let Some(conn) = self.voice_server_mut() {
                    conn.last_soundboard_played =
                        Some((sound_id, triggered_by_user_id, Instant::now()));
                }
            }
            ClientUpdate::Error(err) => {
                if let Some(conn) = self.voice_server_mut() {
                    // A failed share or camera start is reported only as an error.
                    if matches!(conn.screen_share, LocalVideoState::Starting) {
                        conn.screen_share = LocalVideoState::Idle;
                    }
                    if matches!(conn.webcam, LocalVideoState::Starting) {
                        conn.webcam = LocalVideoState::Idle;
                    }
                }
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    /// Clears per-call track volumes, mutes, hover/drag state, telemetry, rates, and video stage.
    fn reset_voice_ui_state(&mut self) {
        self.track_volumes.clear();
        self.track_mutes.clear();
        self.hovered_participant = None;
        self.dragging_volume_track = None;
        self.telemetry = VoiceTelemetrySnapshot::default();
        self.video_telemetry = VideoTelemetrySnapshot::default();
        self.rates.clear();
        self.last_downlink_sample_seq = 0;
        self.video_stage.reset();
    }

    /// Notes why connecting to the server at `host:port` failed, for its rail icon and status
    /// card. The viewed server that gave up reconnecting makes way for its card; a failure no
    /// card shows gets a banner.
    fn handle_connect_failed(&mut self, host: String, port: u16, reason: String) {
        let key = (host, port);
        self.connecting.remove(&key);
        let is_key = |c: &ConnectedServerState| c.host == key.0 && c.port == key.1;
        let lost = [&self.connected, &self.background]
            .into_iter()
            .flatten()
            .any(is_key);
        if !self.show_join_panel && self.connected.as_ref().is_some_and(is_key) {
            self.show_join_panel = true;
            self.offline_server = Some(key.clone());
        }
        let name = self
            .saved_servers
            .iter()
            .find(|s| s.host == key.0 && s.port == key.1)
            .map(|s| s.name.clone());
        if !(self.show_join_panel && self.offline_server.as_ref() == Some(&key)) {
            let name = name
                .clone()
                .unwrap_or_else(|| format!("{}:{}", key.0, key.1));
            self.error_banner = Some(if lost {
                format!("Lost the connection to {name}: {reason}")
            } else {
                format!("Couldn't connect to {name}: {reason}")
            });
        }
        // An invite to a server not saved yet leaves nothing to show it on.
        if name.is_some() {
            self.connect_failures.insert(key, reason);
        }
    }
}

/// Whether `new` says something the user hasn't put off yet: another version, or that an update
/// finished or failed installing.
fn update_news(old: &UpdateStatus, new: &UpdateStatus) -> bool {
    let version = |status: &UpdateStatus| match status {
        UpdateStatus::Available(u)
        | UpdateStatus::Installing(u)
        | UpdateStatus::Ready(u)
        | UpdateStatus::Downloading { update: u, .. }
        | UpdateStatus::Failed {
            update: Some(u), ..
        } => Some(u.version.clone()),
        _ => None,
    };
    let finished = |status: &UpdateStatus| {
        matches!(
            status,
            UpdateStatus::Ready(_)
                | UpdateStatus::Failed {
                    update: Some(_),
                    ..
                }
        )
    };
    version(new).is_some() && (version(old) != version(new) || (finished(new) && old != new))
}
