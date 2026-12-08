//! Entmoot pure-Rust desktop client built on Iced 0.14 (`wgpu` backend).
//!
//! All networking, Ed25519 identity management, profile persistence, global Push-to-Talk,
//! and 48 kHz Opus voice I/O live in `entmoot-client-core`; this binary is a thin reactive view.
//!
//! Set `ENTMOOT_PROFILE_DIR=/tmp/alice` to launch isolated instances side by side for testing.

mod chat;
mod stats;
mod theme;
mod video_tile;

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Instant;

use chat::{
    ChatStore, EditTarget, MESSAGE_PAGE_LIMIT, QUICK_REACTIONS, ReplyTarget, format_timestamp_ms,
    single_line_snippet,
};
use entmoot_audio::{
    AudioDeviceInfo, AudioDeviceKind, MicTestSnapshot, NoiseSuppressionMode, VoiceDspConfig,
};
use entmoot_client_core::{
    ClientCommand, ClientProfileStore, ClientUpdate, PttKey, PttStatus, SavedInputMode,
    SavedServer, ScreenShareConfig, VideoFrameSlot, VideoTelemetrySnapshot, VoiceTelemetrySnapshot,
    WebcamDeviceInfo, WebcamShareConfig, run_client_actor,
};
use entmoot_proto::invite::{CertFingerprint, InviteUri};
use entmoot_proto::wire::{
    ChannelInfo, ChannelKind, Role, UserInfo, VideoCodec, VideoStreamInfo, VideoStreamKind,
    VoiceChannelParticipants, VoiceParticipant,
};
use iced::futures::{SinkExt, Stream};
use iced::keyboard::{self, Key, Location};
use iced::widget::{
    Column, Id, Row, Space, button, column, container, markdown, operation, pick_list,
    progress_bar, row, scrollable, shader, slider, text, text_input,
};
use iced::{Alignment, Element, Length, Subscription, Task, Theme, clipboard};
use stats::{Counter, RateMeter, format_bitrate};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;
use video_tile::VideoTile;

const CHAT_TIMELINE_ID: Id = Id::new("chat-timeline");

/// Height of a watched stream's video tile; the frame is letterboxed inside it.
const VIDEO_TILE_HEIGHT: f32 = 480.0;
/// Height of the self-preview tile of our own screen share.
const PREVIEW_TILE_HEIGHT: f32 = 216.0;

fn main() -> iced::Result {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    iced::application(EntmootApp::boot, EntmootApp::update, EntmootApp::view)
        .title(EntmootApp::title)
        .theme(Theme::Dark)
        .subscription(EntmootApp::subscription)
        .window_size((1180.0, 760.0))
        .centered()
        .run()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeviceOption {
    id: Option<String>,
    label: String,
}

impl DeviceOption {
    fn system_default() -> Self {
        Self {
            id: None,
            label: "System Default".to_string(),
        }
    }
}

impl fmt::Display for DeviceOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

#[derive(Debug, Clone)]
enum Message {
    ActorReady(mpsc::UnboundedSender<ClientCommand>),
    CoreUpdate(Box<ClientUpdate>),
    KeyboardEvent(keyboard::Event),
    ShowJoinView,
    ToggleAudioSettings,
    DisplayNameChanged(String),
    InviteUriChanged(String),
    ConnectSubmitted,
    ConnectSavedServer(usize),
    DisconnectPressed,
    SelectTextChannel(String),
    ShowVoiceStage,
    ToggleMembersDrawer,
    ChatDraftChanged(String),
    SendChat,
    LoadOlderMessages,
    StartReply {
        channel_id: String,
        message_id: String,
        author_name: String,
        snippet: String,
    },
    CancelReply,
    StartEdit {
        message_id: String,
        content: String,
    },
    EditDraftChanged(String),
    SubmitEdit,
    CancelEdit,
    DeleteChat(String),
    ToggleReactionPicker(String),
    ToggleReaction {
        message_id: String,
        emoji: String,
    },
    MarkdownLinkClicked(markdown::Uri),
    JoinVoiceChannel(String),
    LeaveVoicePressed,
    ToggleSelfMute,
    ToggleSelfDeafen,
    SetBitrateKbps(u32),
    SetInputMode(SavedInputMode),
    SetVadThresholdDbfs(f32),
    SetPttKey(PttKey),
    SetNoiseSuppression(NoiseSuppressionMode),
    ToggleAec,
    ToggleAgc,
    ToggleHpf,
    SelectCaptureDevice(DeviceOption),
    SelectPlaybackDevice(DeviceOption),
    SelectWebcamDevice(DeviceOption),
    RefreshDevicesPressed,
    ToggleMicTest,
    TrackVolumeChanged {
        track_id: u32,
        volume: f32,
    },
    ToggleTrackMute(u32),
    StartScreenShare,
    StopScreenShare,
    StartWebcam,
    StopWebcam,
    WatchStream(u32),
    StopWatchingStream(u32),
    CreateInvitePressed,
    CopyInvitePressed(String),
    RefreshPressed,
    DismissError,
}

/// Local outgoing screen-share or webcam state, as reported by the core.
#[derive(Debug, Clone, Default)]
enum LocalVideoState {
    #[default]
    Idle,
    /// The OS source/permission picker is open or the encoder is starting.
    Starting,
    Live {
        info: VideoStreamInfo,
        backend_label: String,
        /// Downscaled frames of our own capture.
        preview: VideoFrameSlot,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveStage {
    TextChat,
    VoiceStage,
}

struct ConnectedServerState {
    server_name: String,
    host: String,
    port: u16,
    fingerprint: CertFingerprint,
    self_user: UserInfo,
    channels: Vec<ChannelInfo>,
    users: Vec<UserInfo>,
    selected_text_channel: Option<String>,
    active_stage: ActiveStage,
    show_members: bool,
    chat: ChatStore,
    active_voice_channel: Option<String>,
    assigned_track_id: Option<u32>,
    voice_participants: Vec<VoiceParticipant>,
    /// Who is in each occupied voice channel, joined or not, keyed by channel ID.
    voice_channel_participants: HashMap<String, Vec<VoiceParticipant>>,
    /// User IDs the SFU reports as speaking in the joined voice channel.
    active_speakers: Vec<String>,
    /// Streams live in the joined voice channel, including our own.
    video_streams: Vec<VideoStreamInfo>,
    /// Streams being watched, in the order they were opened, with their decoded-frame slots.
    watched_streams: Vec<(u32, VideoFrameSlot)>,
    screen_share: LocalVideoState,
    webcam: LocalVideoState,
    latest_invite: Option<String>,
}

impl ConnectedServerState {
    /// Resets all per-voice-channel video state (on join and leave).
    fn reset_video(&mut self) {
        self.video_streams.clear();
        self.watched_streams.clear();
        self.screen_share = LocalVideoState::Idle;
        self.webcam = LocalVideoState::Idle;
    }
}

struct EntmootApp {
    cmd_tx: Option<mpsc::UnboundedSender<ClientCommand>>,
    display_name_input: String,
    invite_uri_input: String,
    public_key_short: String,
    saved_servers: Vec<SavedServer>,
    connecting_target: Option<String>,
    connected: Option<ConnectedServerState>,
    show_join_panel: bool,
    show_audio_settings: bool,
    self_muted: bool,
    self_deafened: bool,
    bitrate_kbps: u32,
    input_mode: SavedInputMode,
    vad_threshold_dbfs: f32,
    ptt_key: PttKey,
    ptt_status: PttStatus,
    ptt_pressed: bool,
    dsp_config: VoiceDspConfig,
    audio_devices: Vec<AudioDeviceInfo>,
    webcam_devices: Vec<WebcamDeviceInfo>,
    capture_device_id: Option<String>,
    playback_device_id: Option<String>,
    webcam_device_id: Option<String>,
    mic_test_running: bool,
    mic_test_snapshot: MicTestSnapshot,
    track_volumes: HashMap<u32, f32>,
    track_mutes: HashMap<u32, bool>,
    telemetry: VoiceTelemetrySnapshot,
    video_telemetry: VideoTelemetrySnapshot,
    /// Per-second rates of the voice and video telemetry counters.
    rates: RateMeter,
    error_banner: Option<String>,
    status_toast: Option<String>,
}

impl EntmootApp {
    fn boot() -> (Self, Task<Message>) {
        (
            Self {
                cmd_tx: None,
                display_name_input: String::new(),
                invite_uri_input: String::new(),
                public_key_short: String::from("loading…"),
                saved_servers: Vec::new(),
                connecting_target: None,
                connected: None,
                show_join_panel: true,
                show_audio_settings: false,
                self_muted: false,
                self_deafened: false,
                bitrate_kbps: 192,
                input_mode: SavedInputMode::default(),
                vad_threshold_dbfs: -40.0,
                ptt_key: PttKey::default(),
                ptt_status: PttStatus::Inactive,
                ptt_pressed: false,
                dsp_config: VoiceDspConfig::default(),
                audio_devices: Vec::new(),
                webcam_devices: Vec::new(),
                capture_device_id: None,
                playback_device_id: None,
                webcam_device_id: None,
                mic_test_running: false,
                mic_test_snapshot: MicTestSnapshot::default(),
                track_volumes: HashMap::new(),
                track_mutes: HashMap::new(),
                telemetry: VoiceTelemetrySnapshot::default(),
                video_telemetry: VideoTelemetrySnapshot::default(),
                rates: RateMeter::default(),
                error_banner: None,
                status_toast: None,
            },
            Task::none(),
        )
    }

    fn title(&self) -> String {
        match &self.connected {
            Some(s) => format!("Entmoot — {}", s.server_name),
            None => "Entmoot".to_string(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        let actor = Subscription::run(client_actor_stream);
        if self.input_mode == SavedInputMode::PushToTalk {
            Subscription::batch([actor, keyboard::listen().map(Message::KeyboardEvent)])
        } else {
            actor
        }
    }

    fn send_cmd(&self, cmd: ClientCommand) {
        if let Some(tx) = &self.cmd_tx
            && tx.send(cmd).is_err()
        {
            tracing::warn!("client actor channel closed; command undelivered");
        }
    }

    fn visible_text_channel_id(&self) -> Option<String> {
        if self.show_join_panel || self.show_audio_settings {
            return None;
        }
        let conn = self.connected.as_ref()?;
        if conn.active_stage != ActiveStage::TextChat {
            return None;
        }
        conn.selected_text_channel.clone()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ActorReady(tx) => {
                self.cmd_tx = Some(tx);
            }
            Message::CoreUpdate(update) => return self.apply_core_update(*update),
            Message::KeyboardEvent(ev) => self.handle_keyboard_ptt(ev),
            Message::ShowJoinView => {
                self.show_join_panel = true;
                self.show_audio_settings = false;
            }
            Message::ToggleAudioSettings => {
                self.show_audio_settings = !self.show_audio_settings;
                if self.show_audio_settings {
                    self.send_cmd(ClientCommand::RefreshDevices);
                    self.send_cmd(ClientCommand::RefreshVideoSources);
                } else if let Some(ch_id) = self.visible_text_channel_id() {
                    let mark = self
                        .connected
                        .as_mut()
                        .and_then(|c| c.chat.mark_channel_visible(&ch_id));
                    if let Some((channel_id, last_read_message_id)) = mark {
                        self.send_cmd(ClientCommand::MarkRead {
                            channel_id,
                            last_read_message_id,
                        });
                    }
                }
            }
            Message::DisplayNameChanged(v) => {
                self.display_name_input = v;
            }
            Message::InviteUriChanged(v) => {
                self.invite_uri_input = v;
            }
            Message::ConnectSubmitted => {
                self.error_banner = None;
                self.status_toast = None;
                let trimmed = self.invite_uri_input.trim();
                match trimmed.parse::<InviteUri>() {
                    Ok(uri) => {
                        self.send_cmd(ClientCommand::Connect {
                            uri,
                            display_name: self.display_name_input.clone(),
                        });
                    }
                    Err(e) => {
                        self.error_banner = Some(format!("Invalid entmoot:// URI: {e}"));
                    }
                }
            }
            Message::ConnectSavedServer(idx) => {
                self.error_banner = None;
                self.status_toast = None;
                self.show_audio_settings = false;
                if let Some(srv) = self.saved_servers.get(idx) {
                    self.send_cmd(ClientCommand::Connect {
                        uri: srv.to_reconnect_uri(),
                        display_name: self.display_name_input.clone(),
                    });
                }
            }
            Message::DisconnectPressed => {
                self.send_cmd(ClientCommand::Disconnect);
            }
            Message::SelectTextChannel(id) => {
                self.show_join_panel = false;
                self.show_audio_settings = false;
                let mut should_load = false;
                let mut mark_read = None;
                let mut should_snap = false;
                if let Some(conn) = self.connected.as_mut() {
                    conn.selected_text_channel = Some(id.clone());
                    conn.active_stage = ActiveStage::TextChat;
                    if conn
                        .chat
                        .replying_to
                        .as_ref()
                        .is_some_and(|r| r.channel_id != id)
                    {
                        conn.chat.replying_to = None;
                    }
                    conn.chat.reaction_picker_for = None;
                    if conn.chat.begin_initial_load(&id) {
                        should_load = true;
                    } else {
                        mark_read = conn.chat.mark_channel_visible(&id);
                        should_snap = true;
                    }
                }
                if should_load {
                    self.send_cmd(ClientCommand::LoadMessages {
                        channel_id: id,
                        before_message_id: None,
                        limit: MESSAGE_PAGE_LIMIT,
                    });
                }
                if let Some((channel_id, last_read_message_id)) = mark_read {
                    self.send_cmd(ClientCommand::MarkRead {
                        channel_id,
                        last_read_message_id,
                    });
                }
                if should_snap {
                    return operation::snap_to_end(CHAT_TIMELINE_ID);
                }
            }
            Message::ShowVoiceStage => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.active_voice_channel.is_some()
                {
                    conn.active_stage = ActiveStage::VoiceStage;
                    self.show_join_panel = false;
                    self.show_audio_settings = false;
                }
            }
            Message::ToggleMembersDrawer => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.show_members = !conn.show_members;
                }
            }
            Message::ChatDraftChanged(value) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(ch_id) = conn.selected_text_channel.clone()
                {
                    conn.chat.set_draft(&ch_id, value);
                }
            }
            Message::SendChat => {
                let pending = self.connected.as_mut().and_then(|conn| {
                    let ch_id = conn.selected_text_channel.clone()?;
                    let content = conn.chat.take_non_empty_draft(&ch_id)?;
                    let reply_to_id = conn
                        .chat
                        .replying_to
                        .take()
                        .filter(|r| r.channel_id == ch_id)
                        .map(|r| r.message_id);
                    Some((ch_id, content, reply_to_id))
                });
                if let Some((channel_id, content, reply_to_id)) = pending {
                    self.send_cmd(ClientCommand::SendMessage {
                        channel_id,
                        content,
                        reply_to_id,
                    });
                }
            }
            Message::LoadOlderMessages => {
                let req = self.connected.as_mut().and_then(|conn| {
                    let ch_id = conn.selected_text_channel.clone()?;
                    let cursor = conn.chat.begin_load_older(&ch_id)?;
                    Some((ch_id, cursor))
                });
                if let Some((channel_id, cursor)) = req {
                    self.send_cmd(ClientCommand::LoadMessages {
                        channel_id,
                        before_message_id: Some(cursor),
                        limit: MESSAGE_PAGE_LIMIT,
                    });
                }
            }
            Message::StartReply {
                channel_id,
                message_id,
                author_name,
                snippet,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.replying_to = Some(ReplyTarget {
                        channel_id,
                        message_id,
                        author_name,
                        snippet,
                    });
                }
            }
            Message::CancelReply => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.replying_to = None;
                }
            }
            Message::StartEdit {
                message_id,
                content,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.editing = Some(EditTarget {
                        message_id,
                        draft: content,
                    });
                }
            }
            Message::EditDraftChanged(value) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(edit) = conn.chat.editing.as_mut()
                {
                    edit.draft = value;
                }
            }
            Message::SubmitEdit => {
                let pending = self.connected.as_mut().and_then(|conn| {
                    let edit = conn.chat.editing.as_ref()?;
                    let trimmed = edit.draft.trim().to_string();
                    if trimmed.is_empty() {
                        return None;
                    }
                    let message_id = edit.message_id.clone();
                    conn.chat.editing = None;
                    Some((message_id, trimmed))
                });
                if let Some((message_id, content)) = pending {
                    self.send_cmd(ClientCommand::EditMessage {
                        message_id,
                        content,
                    });
                }
            }
            Message::CancelEdit => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.editing = None;
                }
            }
            Message::DeleteChat(message_id) => {
                self.send_cmd(ClientCommand::DeleteMessage { message_id });
            }
            Message::ToggleReactionPicker(message_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    if conn.chat.reaction_picker_for.as_deref() == Some(message_id.as_str()) {
                        conn.chat.reaction_picker_for = None;
                    } else {
                        conn.chat.reaction_picker_for = Some(message_id);
                    }
                }
            }
            Message::ToggleReaction { message_id, emoji } => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.chat.reaction_picker_for.as_deref() == Some(message_id.as_str())
                {
                    conn.chat.reaction_picker_for = None;
                }
                self.send_cmd(ClientCommand::ToggleReaction { message_id, emoji });
            }
            Message::MarkdownLinkClicked(uri) => {
                self.status_toast = Some(format!("Copied link: {uri}"));
                return clipboard::write(uri);
            }
            Message::JoinVoiceChannel(channel_id) => {
                self.error_banner = None;
                self.show_join_panel = false;
                self.show_audio_settings = false;
                let already_in_channel = self
                    .connected
                    .as_ref()
                    .and_then(|c| c.active_voice_channel.as_deref())
                    == Some(channel_id.as_str());
                if already_in_channel {
                    if let Some(conn) = self.connected.as_mut() {
                        conn.active_stage = ActiveStage::VoiceStage;
                    }
                } else {
                    self.send_cmd(ClientCommand::JoinVoice { channel_id });
                }
            }
            Message::LeaveVoicePressed => {
                self.send_cmd(ClientCommand::LeaveVoice);
            }
            Message::StartScreenShare => {
                let start = self.connected.as_mut().is_some_and(|conn| {
                    let idle = conn.active_voice_channel.is_some()
                        && matches!(conn.screen_share, LocalVideoState::Idle);
                    if idle {
                        conn.screen_share = LocalVideoState::Starting;
                    }
                    idle
                });
                if start {
                    self.send_cmd(ClientCommand::StartScreenShare(ScreenShareConfig::default()));
                }
            }
            Message::StopScreenShare => {
                self.send_cmd(ClientCommand::StopScreenShare);
            }
            Message::StartWebcam => {
                let start = self.connected.as_mut().is_some_and(|conn| {
                    let idle = conn.active_voice_channel.is_some()
                        && matches!(conn.webcam, LocalVideoState::Idle);
                    if idle {
                        conn.webcam = LocalVideoState::Starting;
                    }
                    idle
                });
                if start {
                    self.send_cmd(ClientCommand::StartWebcam(WebcamShareConfig {
                        device_id: self.webcam_device_id.clone(),
                        ..WebcamShareConfig::default()
                    }));
                }
            }
            Message::StopWebcam => {
                self.send_cmd(ClientCommand::StopWebcam);
            }
            Message::WatchStream(track_id) => {
                self.send_cmd(ClientCommand::WatchVideoStream {
                    track_id,
                    include_audio: true,
                });
            }
            Message::StopWatchingStream(track_id) => {
                self.send_cmd(ClientCommand::StopWatchingVideoStream { track_id });
            }
            Message::ToggleSelfMute => {
                self.self_muted = !self.self_muted;
                if !self.self_muted && self.self_deafened {
                    self.self_deafened = false;
                    self.send_cmd(ClientCommand::SetSelfDeafened(false));
                }
                self.send_cmd(ClientCommand::SetSelfMuted(self.self_muted));
            }
            Message::ToggleSelfDeafen => {
                self.self_deafened = !self.self_deafened;
                if self.self_deafened {
                    self.self_muted = true;
                }
                self.send_cmd(ClientCommand::SetSelfDeafened(self.self_deafened));
            }
            Message::SetBitrateKbps(kbps) => {
                self.bitrate_kbps = kbps;
                self.send_cmd(ClientCommand::SetBitrateKbps(kbps));
            }
            Message::SetInputMode(mode) => {
                self.input_mode = mode;
                self.ptt_pressed = false;
                self.send_cmd(ClientCommand::SetSavedInputMode(mode));
            }
            Message::SetVadThresholdDbfs(threshold) => {
                self.vad_threshold_dbfs = threshold;
                self.send_cmd(ClientCommand::SetVadThresholdDbfs(threshold));
            }
            Message::SetPttKey(key) => {
                self.ptt_key = key;
                self.send_cmd(ClientCommand::SetPttKey(key));
            }
            Message::SetNoiseSuppression(mode) => {
                self.dsp_config.noise_suppression = mode;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::ToggleAec => {
                self.dsp_config.echo_cancellation = !self.dsp_config.echo_cancellation;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::ToggleAgc => {
                self.dsp_config.auto_gain_control = !self.dsp_config.auto_gain_control;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::ToggleHpf => {
                self.dsp_config.high_pass_filter = !self.dsp_config.high_pass_filter;
                self.send_cmd(ClientCommand::SetDspConfig(self.dsp_config));
            }
            Message::SelectCaptureDevice(opt) => {
                self.capture_device_id = opt.id.clone();
                self.send_cmd(ClientCommand::SetCaptureDevice(opt.id));
            }
            Message::SelectPlaybackDevice(opt) => {
                self.playback_device_id = opt.id.clone();
                self.send_cmd(ClientCommand::SetPlaybackDevice(opt.id));
            }
            Message::SelectWebcamDevice(opt) => {
                self.webcam_device_id = opt.id.clone();
                self.send_cmd(ClientCommand::SetWebcamDevice(opt.id));
            }
            Message::RefreshDevicesPressed => {
                self.send_cmd(ClientCommand::RefreshDevices);
                self.send_cmd(ClientCommand::RefreshVideoSources);
            }
            Message::ToggleMicTest => {
                if self.mic_test_running {
                    self.send_cmd(ClientCommand::StopMicTest);
                } else {
                    self.error_banner = None;
                    self.send_cmd(ClientCommand::StartMicTest);
                }
            }
            Message::TrackVolumeChanged { track_id, volume } => {
                self.track_volumes.insert(track_id, volume);
                self.send_cmd(ClientCommand::SetTrackVolume { track_id, volume });
            }
            Message::ToggleTrackMute(track_id) => {
                let muted = !self.track_mutes.get(&track_id).copied().unwrap_or(false);
                self.track_mutes.insert(track_id, muted);
                self.send_cmd(ClientCommand::SetTrackMuted { track_id, muted });
            }
            Message::CreateInvitePressed => {
                self.send_cmd(ClientCommand::CreateInvite {
                    role: Role::Member,
                    max_uses: 5,
                    expires_in_secs: 24 * 3600,
                });
            }
            Message::CopyInvitePressed(uri) => {
                self.status_toast = Some("Invite URI copied to clipboard".into());
                return clipboard::write(uri);
            }
            Message::RefreshPressed => {
                self.send_cmd(ClientCommand::RefreshState);
            }
            Message::DismissError => {
                self.error_banner = None;
            }
        }
        Task::none()
    }

    fn handle_keyboard_ptt(&mut self, event: keyboard::Event) {
        let matches_key = |key: &Key, location: Location| match self.ptt_key {
            PttKey::RightControl => {
                matches!(key, Key::Named(keyboard::key::Named::Control))
                    && location == Location::Right
            }
            PttKey::RightAlt => {
                matches!(key, Key::Named(keyboard::key::Named::Alt)) && location == Location::Right
            }
            PttKey::CapsLock => matches!(key, Key::Named(keyboard::key::Named::CapsLock)),
            PttKey::Grave => {
                matches!(key, Key::Character(c) if c.as_str() == "`" || c.as_str() == "~")
            }
            // Mouse buttons are handled by OS global hooks; in-app fallback uses Right Control.
            PttKey::Mouse4 | PttKey::Mouse5 => {
                matches!(key, Key::Named(keyboard::key::Named::Control))
                    && location == Location::Right
            }
        };

        match event {
            keyboard::Event::KeyPressed {
                key,
                location,
                repeat: false,
                ..
            } if matches_key(&key, location) => {
                self.ptt_pressed = true;
                self.send_cmd(ClientCommand::SetPttPressed(true));
            }
            keyboard::Event::KeyReleased { key, location, .. } if matches_key(&key, location) => {
                self.ptt_pressed = false;
                self.send_cmd(ClientCommand::SetPttPressed(false));
            }
            _ => {}
        }
    }

    fn apply_core_update(&mut self, update: ClientUpdate) -> Task<Message> {
        match update {
            ClientUpdate::ProfileLoaded {
                config,
                public_key_short,
            } => {
                self.display_name_input = config.display_name;
                self.bitrate_kbps = config.audio_bitrate_kbps;
                self.input_mode = config.input_mode;
                self.vad_threshold_dbfs = config.vad_threshold_dbfs;
                self.ptt_key = config.ptt_key;
                self.dsp_config = config.dsp;
                self.capture_device_id = config.capture_device_id;
                self.playback_device_id = config.playback_device_id;
                self.webcam_device_id = config.webcam_device_id;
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
            ClientUpdate::Connecting { target } => {
                self.connecting_target = Some(target);
                self.error_banner = None;
            }
            ClientUpdate::Connected {
                server_name,
                host,
                port,
                server_fingerprint,
                self_user,
                channels,
                users,
                read_states,
                voice_channels,
                saved_servers,
            } => {
                self.connecting_target = None;
                self.show_join_panel = false;
                self.show_audio_settings = false;
                self.saved_servers = saved_servers;
                self.error_banner = None;
                self.telemetry = VoiceTelemetrySnapshot::default();
                self.rates.clear();
                let first_text = channels
                    .iter()
                    .find(|c| c.kind == ChannelKind::ChannelText as i32)
                    .map(|c| c.id.clone());
                let mut chat = ChatStore::from_read_states(read_states);
                let initial_load = first_text
                    .as_ref()
                    .filter(|id| chat.begin_initial_load(id))
                    .cloned();

                self.connected = Some(ConnectedServerState {
                    server_name,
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
                    video_streams: Vec::new(),
                    watched_streams: Vec::new(),
                    screen_share: LocalVideoState::Idle,
                    webcam: LocalVideoState::Idle,
                    latest_invite: None,
                });

                if let Some(channel_id) = initial_load {
                    self.send_cmd(ClientCommand::LoadMessages {
                        channel_id,
                        before_message_id: None,
                        limit: MESSAGE_PAGE_LIMIT,
                    });
                }
            }
            ClientUpdate::Disconnected { reason } => {
                self.connecting_target = None;
                self.connected = None;
                self.show_join_panel = true;
                self.track_volumes.clear();
                self.track_mutes.clear();
                self.telemetry = VoiceTelemetrySnapshot::default();
                self.video_telemetry = VideoTelemetrySnapshot::default();
                self.rates.clear();
                if let Some(msg) = reason {
                    self.error_banner = Some(msg);
                }
            }
            ClientUpdate::ChannelsUpdated(channels) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.channels = channels;
                }
            }
            ClientUpdate::UsersUpdated(users) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.users = users;
                }
            }
            ClientUpdate::UserUpdated(user) => {
                if let Some(conn) = self.connected.as_mut() {
                    if user.id == conn.self_user.id {
                        // Another device of ours may have renamed us; we stay online here.
                        conn.self_user = UserInfo {
                            online: true,
                            ..user.clone()
                        };
                    }
                    match conn.users.iter_mut().find(|u| u.id == user.id) {
                        Some(existing) => *existing = user,
                        None => conn.users.push(user),
                    }
                }
            }
            ClientUpdate::VoiceJoined {
                channel_id,
                assigned_track_id,
                participants,
                active_streams,
                active_speakers,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.active_voice_channel = Some(channel_id);
                    conn.assigned_track_id = Some(assigned_track_id);
                    conn.voice_participants = participants;
                    conn.active_speakers = active_speakers;
                    conn.active_stage = ActiveStage::VoiceStage;
                    conn.reset_video();
                    conn.video_streams = active_streams;
                }
                self.track_volumes.clear();
                self.track_mutes.clear();
                self.telemetry = VoiceTelemetrySnapshot::default();
                self.video_telemetry = VideoTelemetrySnapshot::default();
                self.rates.clear();
            }
            ClientUpdate::VoiceParticipantsUpdated(participants) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.voice_participants = participants;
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
                }
            }
            ClientUpdate::ActiveSpeakersUpdated(speakers) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.active_speakers = speakers;
                }
            }
            ClientUpdate::VoiceLeft => {
                let mut mark_read = None;
                if let Some(conn) = self.connected.as_mut() {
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
                self.track_volumes.clear();
                self.track_mutes.clear();
                self.telemetry = VoiceTelemetrySnapshot::default();
                self.video_telemetry = VideoTelemetrySnapshot::default();
                self.rates.clear();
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
                self.rates.sample(Counter::PathTxBytes, path.tx_bytes, now);
                self.rates.sample(Counter::PathRxBytes, path.rx_bytes, now);
                self.telemetry = snap;
            }
            ClientUpdate::VideoStreamsUpdated(streams) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.video_streams = streams;
                }
            }
            ClientUpdate::VideoTelemetry(snap) => {
                let now = Instant::now();
                if let Some(publishing) = &snap.publishing {
                    self.rates
                        .sample(Counter::PublishFrames, publishing.frames_sent, now);
                    self.rates
                        .sample(Counter::PublishBytes, publishing.bytes_sent, now);
                }
                if let Some(webcam) = &snap.webcam_publishing {
                    self.rates
                        .sample(Counter::WebcamFrames, webcam.frames_sent, now);
                    self.rates
                        .sample(Counter::WebcamBytes, webcam.bytes_sent, now);
                }
                for (track_id, watching) in &snap.watching {
                    self.rates.sample(
                        Counter::WatchFrames(*track_id),
                        watching.frames_decoded,
                        now,
                    );
                }
                self.video_telemetry = snap;
            }
            ClientUpdate::VideoSourcesUpdated { webcam_devices, .. } => {
                self.webcam_devices = webcam_devices;
            }
            ClientUpdate::ScreenShareStarted {
                info,
                backend_label,
                preview,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.screen_share = LocalVideoState::Live {
                        info,
                        backend_label,
                        preview,
                    };
                }
            }
            ClientUpdate::ScreenShareCancelled | ClientUpdate::ScreenShareStopped => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.screen_share = LocalVideoState::Idle;
                }
                self.rates.forget(Counter::PublishFrames);
                self.rates.forget(Counter::PublishBytes);
            }
            ClientUpdate::WebcamStarted {
                info,
                backend_label,
                preview,
            } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.webcam = LocalVideoState::Live {
                        info,
                        backend_label,
                        preview,
                    };
                }
            }
            ClientUpdate::WebcamCancelled | ClientUpdate::WebcamStopped => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.webcam = LocalVideoState::Idle;
                }
                self.rates.forget(Counter::WebcamFrames);
                self.rates.forget(Counter::WebcamBytes);
            }
            ClientUpdate::VideoStreamWatching {
                track_id,
                frame_slot,
            } => {
                if let Some(conn) = self.connected.as_mut() {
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
                if let Some(conn) = self.connected.as_mut() {
                    conn.watched_streams.retain(|(id, _)| *id != track_id);
                }
                self.rates.forget(Counter::WatchFrames(track_id));
            }
            ClientUpdate::InviteCreated { uri } => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.latest_invite = Some(uri.to_string());
                }
            }
            ClientUpdate::MessagesLoaded {
                channel_id,
                before_message_id,
                messages,
                has_more,
            } => {
                let visible = self.visible_text_channel_id();
                let outcome = self.connected.as_mut().map(|conn| {
                    conn.chat.apply_messages_loaded(
                        channel_id,
                        before_message_id,
                        messages,
                        has_more,
                        visible.as_deref(),
                    )
                });
                if let Some(outcome) = outcome {
                    if let Some((ch_id, last_read_message_id)) = outcome.mark_read {
                        self.send_cmd(ClientCommand::MarkRead {
                            channel_id: ch_id,
                            last_read_message_id,
                        });
                    }
                    if outcome.snap_to_bottom {
                        return operation::snap_to_end(CHAT_TIMELINE_ID);
                    }
                }
            }
            ClientUpdate::ChatEvent(ev) => {
                let visible = self.visible_text_channel_id();
                let outcome = self.connected.as_mut().map(|conn| {
                    let self_id = conn.self_user.id.clone();
                    conn.chat.apply_chat_event(ev, &self_id, visible.as_deref())
                });
                if let Some(outcome) = outcome {
                    if let Some((ch_id, last_read_message_id)) = outcome.mark_read {
                        self.send_cmd(ClientCommand::MarkRead {
                            channel_id: ch_id,
                            last_read_message_id,
                        });
                    }
                    if outcome.snap_to_bottom {
                        return operation::snap_to_end(CHAT_TIMELINE_ID);
                    }
                }
            }
            ClientUpdate::Error(err) => {
                self.connecting_target = None;
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.clear_loading_flags();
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

    fn view(&self) -> Element<'_, Message> {
        let rail = self.view_server_rail();
        let sidebar = self.view_sidebar();
        let stage = self.view_main_stage();

        row![rail, sidebar, stage]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_server_rail(&self) -> Element<'_, Message> {
        let mut items = Column::new()
            .spacing(10)
            .align_x(Alignment::Center)
            .padding([14, 8]);

        for (idx, srv) in self.saved_servers.iter().enumerate() {
            let is_active = self.connected.as_ref().is_some_and(|c| {
                c.host == srv.host
                    && c.port == srv.port
                    && !self.show_join_panel
                    && !self.show_audio_settings
            });
            let monogram: String = srv
                .name
                .split_whitespace()
                .filter_map(|w| w.chars().next())
                .take(2)
                .collect::<String>()
                .to_uppercase();
            let label = if monogram.is_empty() {
                "EN".to_string()
            } else {
                monogram
            };

            items = items.push(
                button(
                    container(text(label).size(15))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .center_x(Length::Fill)
                        .center_y(Length::Fill),
                )
                .width(44)
                .height(44)
                .style(theme::server_pill_button(is_active))
                .on_press(Message::ConnectSavedServer(idx)),
            );
        }

        items = items.push(
            button(
                container(text("+").size(22))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .width(44)
            .height(44)
            .style(theme::server_pill_button(
                self.show_join_panel && !self.show_audio_settings,
            ))
            .on_press(Message::ShowJoinView),
        );

        container(scrollable(items))
            .width(64)
            .height(Length::Fill)
            .style(theme::rail_style)
            .into()
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let mut body = Column::new().spacing(12).padding(14).height(Length::Fill);

        if let Some(conn) = &self.connected {
            let role = Role::try_from(conn.self_user.role).unwrap_or(Role::Member);
            let can_admin = matches!(role, Role::Admin | Role::Owner);

            let mut header_col = column![
                text(&conn.server_name).size(19).color(theme::TEXT_PRIMARY),
                text(format!("{}:{}", conn.host, conn.port))
                    .size(11)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(2);

            let mut action_row = Row::new().spacing(6);
            if can_admin {
                action_row = action_row.push(
                    button(text("Invite").size(12))
                        .padding([4, 8])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::CreateInvitePressed),
                );
            }
            action_row = action_row
                .push(
                    button(text("Refresh").size(12))
                        .padding([4, 8])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::RefreshPressed),
                )
                .push(
                    button(text("Leave").size(12))
                        .padding([4, 8])
                        .style(theme::toggle_button(true, false))
                        .on_press(Message::DisconnectPressed),
                );
            header_col = header_col.push(Space::new().height(4)).push(action_row);
            body = body.push(header_col);

            // Voice channels
            let mut voice_list = Column::new().spacing(4);
            voice_list = voice_list.push(text("VOICE CHANNELS").size(11).color(theme::TEXT_MUTED));
            for ch in conn
                .channels
                .iter()
                .filter(|c| c.kind == ChannelKind::ChannelVoice as i32)
            {
                let in_this_voice = conn.active_voice_channel.as_deref() == Some(ch.id.as_str());
                voice_list = voice_list.push(
                    button(
                        row![
                            text(if in_this_voice { "●" } else { "○" }).size(12).color(
                                if in_this_voice {
                                    theme::SPEAKING_GREEN
                                } else {
                                    theme::TEXT_MUTED
                                }
                            ),
                            text(&ch.name).size(14),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([6, 10])
                    .style(theme::channel_button(in_this_voice))
                    .on_press(Message::JoinVoiceChannel(ch.id.clone())),
                );

                // Our own room's list comes from its room events, which also carry our own
                // mute/deafen changes right away; other rooms come from server-wide updates.
                let participants: &[VoiceParticipant] = if in_this_voice {
                    &conn.voice_participants
                } else {
                    conn.voice_channel_participants
                        .get(&ch.id)
                        .map_or(&[], Vec::as_slice)
                };
                for p in participants {
                    let is_self = p.user_id == conn.self_user.id;
                    // Speaking state is only known for the room we are in.
                    let speaking = in_this_voice && self.is_participant_speaking(p, is_self);
                    let mut status_tags = String::new();
                    if p.self_deafened {
                        status_tags.push_str(" [deaf]");
                    } else if p.self_muted {
                        status_tags.push_str(" [muted]");
                    }
                    let dot = container(Space::new().width(8).height(8))
                        .style(theme::speaking_dot_style(speaking));
                    voice_list = voice_list.push(
                        container(
                            row![
                                dot,
                                text(format!("{}{}", p.display_name, status_tags))
                                    .size(13)
                                    .color(if speaking {
                                        theme::SPEAKING_GREEN
                                    } else {
                                        theme::TEXT_MUTED
                                    }),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        )
                        .padding([2, 22]),
                    );
                }
            }
            body = body.push(voice_list);

            // Text channels
            let mut text_list = Column::new().spacing(4);
            text_list = text_list.push(text("TEXT CHANNELS").size(11).color(theme::TEXT_MUTED));
            for ch in conn
                .channels
                .iter()
                .filter(|c| c.kind == ChannelKind::ChannelText as i32)
            {
                let selected = conn.selected_text_channel.as_deref() == Some(ch.id.as_str())
                    && conn.active_stage == ActiveStage::TextChat
                    && !self.show_audio_settings
                    && !self.show_join_panel;
                let unread = conn.chat.unread_count(&ch.id);
                let mut ch_row = row![
                    text(format!("# {}", ch.name))
                        .size(14)
                        .color(if selected || unread > 0 {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::TEXT_MUTED
                        }),
                    Space::new().width(Length::Fill),
                ]
                .align_y(Alignment::Center);
                if unread > 0 {
                    ch_row = ch_row.push(
                        container(text(unread.to_string()).size(11).color(theme::TEXT_PRIMARY))
                            .padding([1, 6])
                            .style(theme::unread_badge_style),
                    );
                }
                text_list = text_list.push(
                    button(ch_row)
                        .width(Length::Fill)
                        .padding([6, 10])
                        .style(theme::channel_button(selected))
                        .on_press(Message::SelectTextChannel(ch.id.clone())),
                );
            }
            body = body.push(scrollable(text_list).height(Length::Fill));
        } else {
            body = body
                .push(text("Entmoot").size(20).color(theme::TEXT_PRIMARY))
                .push(
                    text("Self-hosted high-bitrate voice & streaming")
                        .size(12)
                        .color(theme::TEXT_MUTED),
                )
                .push(Space::new().height(Length::Fill));
        }

        let voice_bar = self.view_bottom_voice_bar();

        container(column![body, voice_bar].height(Length::Fill))
            .width(260)
            .height(Length::Fill)
            .style(theme::sidebar_style)
            .into()
    }

    fn view_bottom_voice_bar(&self) -> Element<'_, Message> {
        let mut col = Column::new().spacing(8).padding(12);

        if let Some(conn) = &self.connected
            && let Some(voice_id) = &conn.active_voice_channel
        {
            let ch_name = conn
                .channels
                .iter()
                .find(|c| &c.id == voice_id)
                .map(|c| c.name.as_str())
                .unwrap_or("Voice");

            let level = (self.telemetry.local_mic_rms * 4.0).clamp(0.0, 1.0);
            let mut voice_hdr = row![
                text("Voice Connected")
                    .size(12)
                    .color(theme::SPEAKING_GREEN),
                Space::new().width(Length::Fill),
            ]
            .spacing(4)
            .align_y(Alignment::Center);
            if conn.active_stage != ActiveStage::VoiceStage {
                voice_hdr = voice_hdr.push(
                    button(text("Stage").size(11))
                        .padding([3, 7])
                        .style(theme::toggle_button(false, true))
                        .on_press(Message::ShowVoiceStage),
                );
            }
            voice_hdr = voice_hdr.push(
                button(text("Leave").size(11))
                    .padding([3, 7])
                    .style(theme::toggle_button(true, false))
                    .on_press(Message::LeaveVoicePressed),
            );
            col = col.push(voice_hdr);
            col = col.push(
                text(format!("{ch_name}  •  {} kbps stereo", self.bitrate_kbps))
                    .size(11)
                    .color(theme::TEXT_MUTED),
            );
            col = col.push(progress_bar(0.0..=1.0, level).girth(5));
        }

        let name = self
            .connected
            .as_ref()
            .map(|c| c.self_user.display_name.as_str())
            .unwrap_or(self.display_name_input.as_str());
        let name_label = if name.is_empty() { "Ent" } else { name };

        col = col.push(
            row![
                column![
                    text(name_label).size(13).color(theme::TEXT_PRIMARY),
                    text(format!("key {}", self.public_key_short))
                        .size(10)
                        .color(theme::TEXT_MUTED),
                ]
                .spacing(1),
                Space::new().width(Length::Fill),
                button(text(if self.self_muted { "Muted" } else { "Mic" }).size(11))
                    .padding([5, 7])
                    .style(theme::toggle_button(self.self_muted, false))
                    .on_press(Message::ToggleSelfMute),
                button(text(if self.self_deafened { "Deaf" } else { "Spk" }).size(11))
                    .padding([5, 7])
                    .style(theme::toggle_button(self.self_deafened, false))
                    .on_press(Message::ToggleSelfDeafen),
                button(text("Audio").size(11))
                    .padding([5, 7])
                    .style(theme::toggle_button(false, self.show_audio_settings))
                    .on_press(Message::ToggleAudioSettings),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        );

        container(col)
            .width(Length::Fill)
            .style(theme::voice_bar_style)
            .into()
    }

    fn view_main_stage(&self) -> Element<'_, Message> {
        let mut banners = Column::new().spacing(8).width(Length::Fill);
        let mut has_banners = false;

        if let Some(err) = &self.error_banner {
            has_banners = true;
            banners = banners.push(
                container(
                    row![
                        text(err).size(13).color(theme::TEXT_PRIMARY),
                        Space::new().width(Length::Fill),
                        button(text("Dismiss").size(12))
                            .padding([4, 8])
                            .style(theme::toggle_button(false, false))
                            .on_press(Message::DismissError),
                    ]
                    .align_y(Alignment::Center),
                )
                .padding([10, 14])
                .width(Length::Fill)
                .style(theme::error_banner_style),
            );
        }

        if let Some(toast) = &self.status_toast {
            has_banners = true;
            banners = banners.push(text(toast).size(12).color(theme::SPEAKING_GREEN));
        }

        if let Some(conn) = &self.connected
            && let Some(inv_uri) = &conn.latest_invite
            && !self.show_audio_settings
        {
            has_banners = true;
            banners = banners.push(
                container(
                    row![
                        column![
                            text("Shareable Invite URI (5 uses / 24h)")
                                .size(12)
                                .color(theme::TEXT_MUTED),
                            text(inv_uri).size(13).color(theme::TEXT_PRIMARY),
                        ]
                        .spacing(4)
                        .width(Length::Fill),
                        button(text("Copy").size(13))
                            .padding([6, 12])
                            .style(theme::toggle_button(false, true))
                            .on_press(Message::CopyInvitePressed(inv_uri.clone())),
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                )
                .padding(12)
                .width(Length::Fill)
                .style(theme::card_style),
            );
        }

        let is_text_chat = !self.show_audio_settings
            && !self.show_join_panel
            && self
                .connected
                .as_ref()
                .is_some_and(|c| c.active_stage == ActiveStage::TextChat);

        if is_text_chat && let Some(conn) = &self.connected {
            let mut root = Column::new().width(Length::Fill).height(Length::Fill);
            if has_banners {
                root = root.push(container(banners).padding([12, 16]).width(Length::Fill));
            }
            root = root.push(self.view_text_chat_stage(conn));
            return container(root)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::stage_style)
                .into();
        }

        let mut content = Column::new().spacing(16).padding(24).width(Length::Fill);
        if has_banners {
            content = content.push(banners);
        }

        if self.show_audio_settings {
            content = content.push(self.view_audio_settings());
        } else if self.show_join_panel || self.connected.is_none() {
            content = content.push(self.view_join_panel());
        } else if let Some(conn) = &self.connected {
            content = content.push(self.view_voice_stage(conn));
        }

        container(scrollable(content))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::stage_style)
            .into()
    }

    fn device_options(&self, kind: AudioDeviceKind) -> Vec<DeviceOption> {
        let mut opts = vec![DeviceOption::system_default()];
        for dev in &self.audio_devices {
            if dev.kind == kind {
                opts.push(DeviceOption {
                    id: Some(dev.id.clone()),
                    label: dev.name.clone(),
                });
            }
        }
        opts
    }

    fn selected_device_option(
        &self,
        kind: AudioDeviceKind,
        current_id: Option<&str>,
    ) -> DeviceOption {
        let Some(id) = current_id else {
            return DeviceOption::system_default();
        };
        self.audio_devices
            .iter()
            .find(|d| d.kind == kind && d.id == id)
            .map(|d| DeviceOption {
                id: Some(d.id.clone()),
                label: d.name.clone(),
            })
            .unwrap_or_else(|| DeviceOption {
                id: Some(id.to_string()),
                label: format!("{id} (disconnected)"),
            })
    }

    fn webcam_options(&self) -> Vec<DeviceOption> {
        let mut opts = vec![DeviceOption::system_default()];
        for dev in &self.webcam_devices {
            opts.push(DeviceOption {
                id: Some(dev.id.clone()),
                label: dev.name.clone(),
            });
        }
        opts
    }

    fn selected_webcam_option(&self) -> DeviceOption {
        let Some(id) = self.webcam_device_id.as_deref() else {
            return DeviceOption::system_default();
        };
        self.webcam_devices
            .iter()
            .find(|d| d.id == id)
            .map(|d| DeviceOption {
                id: Some(d.id.clone()),
                label: d.name.clone(),
            })
            .unwrap_or_else(|| DeviceOption {
                id: Some(id.to_string()),
                label: format!("{id} (disconnected)"),
            })
    }

    fn view_audio_settings(&self) -> Element<'_, Message> {
        let input_opts = self.device_options(AudioDeviceKind::Input);
        let output_opts = self.device_options(AudioDeviceKind::Output);
        let webcam_opts = self.webcam_options();
        let selected_in =
            self.selected_device_option(AudioDeviceKind::Input, self.capture_device_id.as_deref());
        let selected_out = self
            .selected_device_option(AudioDeviceKind::Output, self.playback_device_id.as_deref());
        let selected_cam = self.selected_webcam_option();

        let devices_card = container(
            column![
                row![
                    text("Audio & Video Devices")
                        .size(16)
                        .color(theme::TEXT_PRIMARY),
                    Space::new().width(Length::Fill),
                    button(text("Refresh Devices").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::RefreshDevicesPressed),
                ]
                .align_y(Alignment::Center),
                text("Input Device (Microphone)")
                    .size(12)
                    .color(theme::TEXT_MUTED),
                pick_list(input_opts, Some(selected_in), Message::SelectCaptureDevice)
                    .width(Length::Fill),
                text("Output Device (Speakers / Headset)")
                    .size(12)
                    .color(theme::TEXT_MUTED),
                pick_list(
                    output_opts,
                    Some(selected_out),
                    Message::SelectPlaybackDevice
                )
                .width(Length::Fill),
                text("Camera (Webcam)").size(12).color(theme::TEXT_MUTED),
                pick_list(webcam_opts, Some(selected_cam), Message::SelectWebcamDevice)
                    .width(Length::Fill),
            ]
            .spacing(8),
        )
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style);

        // Input mode + VAD threshold / PTT controls
        let mode_row = row![
            button(text("Voice Activity (VAD)").size(12))
                .padding([6, 12])
                .style(theme::toggle_button(
                    false,
                    self.input_mode == SavedInputMode::VoiceActivity,
                ))
                .on_press(Message::SetInputMode(SavedInputMode::VoiceActivity)),
            button(text("Push-to-Talk").size(12))
                .padding([6, 12])
                .style(theme::toggle_button(
                    false,
                    self.input_mode == SavedInputMode::PushToTalk,
                ))
                .on_press(Message::SetInputMode(SavedInputMode::PushToTalk)),
            button(text("Open Mic").size(12))
                .padding([6, 12])
                .style(theme::toggle_button(
                    false,
                    self.input_mode == SavedInputMode::OpenMic,
                ))
                .on_press(Message::SetInputMode(SavedInputMode::OpenMic)),
        ]
        .spacing(8);

        let mut gating_col = column![
            text("Input Mode & Push-to-Talk")
                .size(16)
                .color(theme::TEXT_PRIMARY),
            mode_row,
        ]
        .spacing(10);

        match self.input_mode {
            SavedInputMode::VoiceActivity => {
                gating_col = gating_col.push(
                    row![
                        text(format!(
                            "VAD Open Threshold: {:.0} dBFS",
                            self.vad_threshold_dbfs
                        ))
                        .size(12)
                        .color(theme::TEXT_MUTED)
                        .width(210),
                        slider(
                            -65.0_f32..=-10.0_f32,
                            self.vad_threshold_dbfs,
                            Message::SetVadThresholdDbfs,
                        )
                        .step(1.0_f32),
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                );
            }
            SavedInputMode::PushToTalk => {
                let ptt_status_text = match &self.ptt_status {
                    PttStatus::Inactive => "Binding global Push-to-Talk…".to_string(),
                    PttStatus::Active { binding } => format!("Active ({binding})"),
                    PttStatus::FallbackInApp { reason } => reason.clone(),
                };
                gating_col = gating_col
                    .push(
                        row![
                            text("Preferred PTT Key:").size(12).color(theme::TEXT_MUTED),
                            pick_list(PttKey::ALL, Some(self.ptt_key), Message::SetPttKey),
                            Space::new().width(10),
                            text(if self.ptt_pressed { "PTT HELD" } else { "Idle" })
                                .size(12)
                                .color(if self.ptt_pressed {
                                    theme::SPEAKING_GREEN
                                } else {
                                    theme::TEXT_MUTED
                                }),
                        ]
                        .spacing(10)
                        .align_y(Alignment::Center),
                    )
                    .push(text(ptt_status_text).size(12).color(theme::TEXT_MUTED));
            }
            SavedInputMode::OpenMic => {
                gating_col = gating_col.push(
                    text("Transmits continuously while unmuted (Opus DTX still compresses pure silence).")
                        .size(12)
                        .color(theme::TEXT_MUTED),
                );
            }
        }

        let gating_card = container(gating_col)
            .padding(18)
            .width(Length::Fill)
            .style(theme::card_style);

        // DSP & Bitrate card
        let mut bitrate_row = Row::new().spacing(6).align_y(Alignment::Center).push(
            text("Opus Bitrate (48 kHz Stereo):")
                .size(12)
                .color(theme::TEXT_MUTED),
        );
        for kbps in [96u32, 128, 192, 256, 320] {
            bitrate_row = bitrate_row.push(
                button(text(format!("{kbps}k")).size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(false, self.bitrate_kbps == kbps))
                    .on_press(Message::SetBitrateKbps(kbps)),
            );
        }

        let dsp_card = container(
            column![
                text("Voice Processing (DSP)")
                    .size(16)
                    .color(theme::TEXT_PRIMARY),
                row![
                    text("Noise Suppression:").size(12).color(theme::TEXT_MUTED),
                    button(text("Neural (RNNoise)").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(
                            false,
                            self.dsp_config.noise_suppression == NoiseSuppressionMode::Neural,
                        ))
                        .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Neural)),
                    button(text("Classic").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(
                            false,
                            self.dsp_config.noise_suppression == NoiseSuppressionMode::Classic,
                        ))
                        .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Classic)),
                    button(text("Off (Studio)").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(
                            false,
                            self.dsp_config.noise_suppression == NoiseSuppressionMode::Off,
                        ))
                        .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Off)),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                row![
                    button(text("AEC3 Echo Cancellation").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(
                            false,
                            self.dsp_config.echo_cancellation,
                        ))
                        .on_press(Message::ToggleAec),
                    button(text("AGC2 Auto Gain").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(
                            false,
                            self.dsp_config.auto_gain_control,
                        ))
                        .on_press(Message::ToggleAgc),
                    button(text("High-Pass Filter (80 Hz)").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(
                            false,
                            self.dsp_config.high_pass_filter,
                        ))
                        .on_press(Message::ToggleHpf),
                ]
                .spacing(8),
                bitrate_row,
            ]
            .spacing(10),
        )
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style);

        // Local Mic Test loopback card
        let meter_db = if self.mic_test_running {
            self.mic_test_snapshot.dbfs
        } else {
            -120.0
        };
        let meter_norm = ((meter_db + 65.0) / 65.0).clamp(0.0, 1.0);

        let mic_test_card = container(
            column![
                row![
                    column![
                        text("Local Mic Test (Live Opus + DSP Loopback)")
                            .size(16)
                            .color(theme::TEXT_PRIMARY),
                        text("Hear your exact processed voice through the selected mic, DSP chain, gate, and 48 kHz Opus codec.")
                            .size(12)
                            .color(theme::TEXT_MUTED),
                    ]
                    .spacing(2)
                    .width(Length::Fill),
                    button(
                        text(if self.mic_test_running {
                            "Stop Mic Test"
                        } else {
                            "Start Mic Test"
                        })
                        .size(13),
                    )
                    .padding([8, 14])
                    .style(theme::toggle_button(
                        self.mic_test_running,
                        !self.mic_test_running,
                    ))
                    .on_press(Message::ToggleMicTest),
                ]
                .spacing(12)
                .align_y(Alignment::Center),
                progress_bar(0.0..=1.0, meter_norm).girth(10),
                row![
                    text(if self.mic_test_running {
                        format!("Post-DSP level: {meter_db:.1} dBFS")
                    } else {
                        "Press Start Mic Test to preview your microphone".to_string()
                    })
                    .size(12)
                    .color(theme::TEXT_MUTED),
                    Space::new().width(Length::Fill),
                    text(if !self.mic_test_running {
                        ""
                    } else if self.mic_test_snapshot.gate_open {
                        "Gate Open (Transmitting)"
                    } else {
                        "Gate Closed"
                    })
                    .size(12)
                    .color(if self.mic_test_snapshot.gate_open {
                        theme::SPEAKING_GREEN
                    } else {
                        theme::TEXT_MUTED
                    }),
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(10),
        )
        .padding(18)
        .width(Length::Fill)
        .style(theme::card_style);

        column![
            row![
                text("Audio & Voice Settings")
                    .size(22)
                    .color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                button(text("Done").size(13))
                    .padding([6, 14])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::ToggleAudioSettings),
            ]
            .align_y(Alignment::Center),
            devices_card,
            gating_card,
            dsp_card,
            mic_test_card,
        ]
        .spacing(14)
        .max_width(760)
        .into()
    }

    fn view_join_panel(&self) -> Element<'_, Message> {
        let connect_label = match &self.connecting_target {
            Some(target) => format!("Connecting to {target}…"),
            None => "Connect".to_string(),
        };

        let mut connect_btn = button(text(connect_label).size(14))
            .padding([10, 18])
            .style(theme::toggle_button(false, true));
        if self.connecting_target.is_none() {
            connect_btn = connect_btn.on_press(Message::ConnectSubmitted);
        }

        let mut card = column![
            text("Join a Self-Hosted Entmoot Server")
                .size(22)
                .color(theme::TEXT_PRIMARY),
            text(
                "Paste an entmoot:// invite URI (with TOFU TLS fingerprint) or pick a saved server."
            )
            .size(13)
            .color(theme::TEXT_MUTED),
            Space::new().height(8),
            text("Display Name").size(12).color(theme::TEXT_MUTED),
            text_input("Your display name", &self.display_name_input)
                .on_input(Message::DisplayNameChanged)
                .padding(10),
            text("Server / Invite URI")
                .size(12)
                .color(theme::TEXT_MUTED),
            text_input(
                "entmoot://home.example.com:4433#fp=...&invite=...",
                &self.invite_uri_input,
            )
            .on_input(Message::InviteUriChanged)
            .on_submit(Message::ConnectSubmitted)
            .padding(10),
            Space::new().height(4),
            connect_btn,
        ]
        .spacing(8);

        if !self.saved_servers.is_empty() {
            card = card
                .push(Space::new().height(12))
                .push(text("SAVED SERVERS").size(11).color(theme::TEXT_MUTED));
            for (idx, srv) in self.saved_servers.iter().enumerate() {
                card = card.push(
                    button(
                        row![
                            text(&srv.name).size(14).color(theme::TEXT_PRIMARY),
                            Space::new().width(Length::Fill),
                            text(format!("{}:{}", srv.host, srv.port))
                                .size(12)
                                .color(theme::TEXT_MUTED),
                        ]
                        .align_y(Alignment::Center),
                    )
                    .width(Length::Fill)
                    .padding([8, 12])
                    .style(theme::channel_button(false))
                    .on_press(Message::ConnectSavedServer(idx)),
                );
            }
        }

        container(card)
            .padding(24)
            .max_width(580)
            .style(theme::card_style)
            .into()
    }

    fn view_voice_stage<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
        let ch_name = conn
            .active_voice_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str())
            .unwrap_or("Voice Channel");

        // Bitrate & gating controls strip
        let mut bitrate_row = Row::new()
            .spacing(6)
            .align_y(Alignment::Center)
            .push(text("Opus Bitrate:").size(12).color(theme::TEXT_MUTED));
        for kbps in [96u32, 128, 192, 256, 320] {
            bitrate_row = bitrate_row.push(
                button(text(format!("{kbps}k")).size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(false, self.bitrate_kbps == kbps))
                    .on_press(Message::SetBitrateKbps(kbps)),
            );
        }
        bitrate_row = bitrate_row
            .push(Space::new().width(12))
            .push(text("Mic Gate:").size(12).color(theme::TEXT_MUTED))
            .push(
                button(text("VAD").size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(
                        false,
                        self.input_mode == SavedInputMode::VoiceActivity,
                    ))
                    .on_press(Message::SetInputMode(SavedInputMode::VoiceActivity)),
            )
            .push(
                button(text("PTT").size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(
                        false,
                        self.input_mode == SavedInputMode::PushToTalk,
                    ))
                    .on_press(Message::SetInputMode(SavedInputMode::PushToTalk)),
            )
            .push(
                button(text("Open").size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(
                        false,
                        self.input_mode == SavedInputMode::OpenMic,
                    ))
                    .on_press(Message::SetInputMode(SavedInputMode::OpenMic)),
            );

        let dsp_row = row![
            text("Denoise:").size(12).color(theme::TEXT_MUTED),
            button(text("Neural").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.noise_suppression == NoiseSuppressionMode::Neural,
                ))
                .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Neural)),
            button(text("Classic").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.noise_suppression == NoiseSuppressionMode::Classic,
                ))
                .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Classic)),
            button(text("Off").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.noise_suppression == NoiseSuppressionMode::Off,
                ))
                .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Off)),
            Space::new().width(12),
            button(text("AEC3").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.echo_cancellation,
                ))
                .on_press(Message::ToggleAec),
            button(text("AGC2").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.auto_gain_control,
                ))
                .on_press(Message::ToggleAgc),
            Space::new().width(Length::Fill),
            button(text("Audio Settings").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::ToggleAudioSettings),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let aec_stat = self
            .telemetry
            .echo_return_loss_enhancement_db
            .map(|db| format!("  •  AEC ERLE: {db:.1} dB"))
            .unwrap_or_default();

        let stats_line = text(format!(
            "TX pkts: {}  •  RX pkts: {}  •  Capture xruns: {}  •  Playback xruns: {}{aec_stat}{}",
            self.telemetry.packets_sent,
            self.telemetry.packets_received,
            self.telemetry.capture_xruns,
            self.telemetry.playback_xruns,
            self.path_stats(),
        ))
        .size(12)
        .color(theme::TEXT_MUTED);

        let mut cards = Column::new().spacing(12);
        for p in &conn.voice_participants {
            let is_self = p.user_id == conn.self_user.id;
            let speaking = self.is_participant_speaking(p, is_self);

            let mut card_col = Column::new().spacing(8);
            let title_text = if is_self {
                format!("{} (You)", p.display_name)
            } else {
                p.display_name.clone()
            };

            let status_label = if p.self_deafened {
                text("Deafened").size(12).color(theme::DANGER_RED)
            } else if p.self_muted {
                text("Muted").size(12).color(theme::WARN_AMBER)
            } else if speaking {
                text("Speaking").size(12).color(theme::SPEAKING_GREEN)
            } else {
                text("Connected").size(12).color(theme::TEXT_MUTED)
            };

            card_col = card_col.push(
                row![
                    container(Space::new().width(10).height(10))
                        .style(theme::speaking_dot_style(speaking)),
                    text(title_text).size(16).color(theme::TEXT_PRIMARY),
                    Space::new().width(Length::Fill),
                    status_label,
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );

            if !is_self {
                let track_id = p.voice_track_id;
                let vol = self.track_volumes.get(&track_id).copied().unwrap_or(1.0);
                let muted = self.track_mutes.get(&track_id).copied().unwrap_or(false);
                let vol_pct = (vol * 100.0).round() as u32;

                card_col = card_col.push(
                    row![
                        text(format!("Volume {vol_pct}%"))
                            .size(12)
                            .color(theme::TEXT_MUTED)
                            .width(90),
                        slider(0.0..=2.0, vol, move |v| Message::TrackVolumeChanged {
                            track_id,
                            volume: v,
                        })
                        .step(0.05_f32),
                        button(text(if muted { "Unmute" } else { "Mute" }).size(12))
                            .padding([4, 10])
                            .style(theme::toggle_button(muted, false))
                            .on_press(Message::ToggleTrackMute(track_id)),
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                );

                if let Some(track_tel) = self.telemetry.remote_tracks.get(&track_id) {
                    card_col = card_col.push(
                        text(format!(
                            "Jitter depth: {}/{} frames  •  FEC recovered: {}  •  PLC: {}  •  Late: {}",
                            track_tel.jitter.current_depth_frames,
                            track_tel.jitter.target_depth_frames,
                            track_tel.jitter.packets_fec_recovered,
                            track_tel.jitter.packets_concealed,
                            track_tel.jitter.packets_late,
                        ))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                    );
                }
            }

            cards = cards.push(
                container(card_col)
                    .padding(16)
                    .width(Length::Fill)
                    .style(theme::participant_card_style(speaking)),
            );
        }

        column![
            text(format!("Voice — {ch_name}"))
                .size(22)
                .color(theme::TEXT_PRIMARY),
            bitrate_row,
            dsp_row,
            stats_line,
            self.view_streams(conn),
            cards,
        ]
        .spacing(12)
        .width(Length::Fill)
        .into()
    }

    /// RTT, uplink loss and throughput of the QUIC connection, for the voice stats line.
    fn path_stats(&self) -> String {
        let path = &self.telemetry.path;
        if path.rtt.is_zero() {
            return String::new();
        }
        let mut out = format!("  •  RTT: {} ms", path.rtt.as_millis());
        if let (Some(sent), Some(lost)) = (
            self.rates.rate(Counter::PathSentPackets),
            self.rates.rate(Counter::PathLostPackets),
        ) && sent > 0.0
        {
            out.push_str(&format!("  •  Uplink loss: {:.1}%", lost / sent * 100.0));
        }
        if let (Some(tx), Some(rx)) = (
            self.rates.rate(Counter::PathTxBytes),
            self.rates.rate(Counter::PathRxBytes),
        ) {
            out.push_str(&format!(
                "  •  Up: {}  •  Down: {}",
                format_bitrate(tx * 8.0),
                format_bitrate(rx * 8.0)
            ));
        }
        out
    }

    /// Screen share & webcam controls, the voice channel's live streams and a tile per watched
    /// stream.
    fn view_streams<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
        let webcam_button = match &conn.webcam {
            LocalVideoState::Idle => button(text("Start Camera").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::StartWebcam),
            LocalVideoState::Starting => button(text("Starting Camera…").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false)),
            LocalVideoState::Live { .. } => button(text("Stop Camera").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(true, false))
                .on_press(Message::StopWebcam),
        };
        let share_button = match &conn.screen_share {
            LocalVideoState::Idle => button(text("Share Screen").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::StartScreenShare),
            LocalVideoState::Starting => button(text("Starting…").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false)),
            LocalVideoState::Live { .. } => button(text("Stop Sharing").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(true, false))
                .on_press(Message::StopScreenShare),
        };

        let mut col = Column::new().spacing(8).push(
            row![
                text("Streams").size(16).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                webcam_button,
                share_button,
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        for (state, telemetry, frames_counter, bytes_counter, verb) in [
            (
                &conn.screen_share,
                self.video_telemetry.publishing.as_ref(),
                Counter::PublishFrames,
                Counter::PublishBytes,
                "Sharing",
            ),
            (
                &conn.webcam,
                self.video_telemetry.webcam_publishing.as_ref(),
                Counter::WebcamFrames,
                Counter::WebcamBytes,
                "Camera live",
            ),
        ] {
            if let LocalVideoState::Live {
                info,
                backend_label,
                preview,
            } = state
            {
                let stats = telemetry
                    .map(|p| {
                        let fps = self
                            .rates
                            .rate(frames_counter)
                            .map_or_else(|| "–".to_string(), |fps| format!("{fps:.0}"));
                        let sent = self
                            .rates
                            .rate(bytes_counter)
                            .map_or_else(|| "–".to_string(), |b| format_bitrate(b * 8.0));
                        format!(
                            "  •  {fps}/{} fps  •  {sent} of {} kbps  •  {} capture drops",
                            p.target_fps, p.bitrate_kbps, p.capture_dropped_frames
                        )
                    })
                    .unwrap_or_default();
                col = col.push(
                    text(format!(
                        "{verb} {}  •  {backend_label}{stats}",
                        stream_format(info)
                    ))
                    .size(12)
                    .color(theme::SPEAKING_GREEN),
                );
                let aspect = if info.width > 0 && info.height > 0 {
                    info.width as f32 / info.height as f32
                } else {
                    16.0 / 9.0
                };
                col = col.push(
                    container(
                        shader(VideoTile::new(info.video_track_id, preview.clone()))
                            .width(PREVIEW_TILE_HEIGHT * aspect)
                            .height(PREVIEW_TILE_HEIGHT),
                    )
                    .style(theme::video_tile_style),
                );
            }
        }

        if conn.video_streams.is_empty() {
            col = col.push(
                text("No one is streaming.")
                    .size(12)
                    .color(theme::TEXT_MUTED),
            );
        }
        for info in &conn.video_streams {
            let track_id = info.video_track_id;
            let is_self = info.owner_user_id == conn.self_user.id;
            let owner = if is_self {
                format!("{} (You)", info.owner_display_name)
            } else {
                info.owner_display_name.clone()
            };
            let mut line = row![
                text(owner).size(13).color(theme::TEXT_PRIMARY),
                text(stream_format(info)).size(12).color(theme::TEXT_MUTED),
                Space::new().width(Length::Fill),
            ]
            .spacing(10)
            .align_y(Alignment::Center);
            if !is_self {
                let watching = conn.watched_streams.iter().any(|(id, _)| *id == track_id);
                line = line.push(if watching {
                    button(text("Stop Watching").size(12))
                        .padding([4, 10])
                        .style(theme::toggle_button(false, true))
                        .on_press(Message::StopWatchingStream(track_id))
                } else {
                    button(text("Watch").size(12))
                        .padding([4, 10])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::WatchStream(track_id))
                });
            }
            col = col.push(
                container(line)
                    .padding([8, 12])
                    .width(Length::Fill)
                    .style(theme::card_style),
            );
        }

        for (track_id, slot) in &conn.watched_streams {
            let track_id = *track_id;
            let owner = conn
                .video_streams
                .iter()
                .find(|s| s.video_track_id == track_id)
                .map_or("Stream", |s| s.owner_display_name.as_str());
            let stats = match self.video_telemetry.watching.get(&track_id) {
                Some(t) if t.frames_decoded > 0 => {
                    let fps = self
                        .rates
                        .rate(Counter::WatchFrames(track_id))
                        .map_or_else(|| "–".to_string(), |fps| format!("{fps:.0}"));
                    format!(
                        "{}×{}  •  {}  •  {fps} fps  •  {} dropped",
                        t.width, t.height, t.backend_label, t.frames_dropped
                    )
                }
                _ => "Waiting for a keyframe…".to_string(),
            };
            let header = row![
                text(owner).size(13).color(theme::TEXT_PRIMARY),
                text(stats).size(11).color(theme::TEXT_MUTED),
                Space::new().width(Length::Fill),
                button(text("Stop Watching").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::StopWatchingStream(track_id)),
            ]
            .spacing(10)
            .align_y(Alignment::Center);
            let tile = container(
                shader(VideoTile::new(track_id, slot.clone()))
                    .width(Length::Fill)
                    .height(VIDEO_TILE_HEIGHT),
            )
            .width(Length::Fill)
            .style(theme::video_tile_style);
            col = col.push(column![header, tile].spacing(6));
        }

        col.into()
    }

    fn view_text_chat_stage<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
        let selected_ch = conn
            .selected_text_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id));
        let ch_id = selected_ch.map(|c| c.id.as_str()).unwrap_or("");
        let ch_name = selected_ch.map(|c| c.name.as_str()).unwrap_or("general");

        let self_role = Role::try_from(conn.self_user.role).unwrap_or(Role::Member);
        let can_moderate = matches!(self_role, Role::Admin | Role::Owner);
        let online_count = conn.users.iter().filter(|u| u.online).count();

        let mut header_row = row![
            text(format!("# {ch_name}"))
                .size(18)
                .color(theme::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if conn.active_voice_channel.is_some() {
            header_row = header_row.push(
                button(text("Voice Stage").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, true))
                    .on_press(Message::ShowVoiceStage),
            );
        }

        header_row = header_row.push(
            button(text(format!("Members ({online_count}/{})", conn.users.len())).size(12))
                .padding([5, 10])
                .style(theme::toggle_button(false, conn.show_members))
                .on_press(Message::ToggleMembersDrawer),
        );

        let header = container(header_row)
            .padding([12, 18])
            .width(Length::Fill)
            .style(theme::chat_header_style);

        // Message history timeline
        let ch_state = conn.chat.channel(ch_id);
        let mut timeline = Column::new().spacing(10).padding(18).width(Length::Fill);

        if let Some(state) = ch_state {
            if state.has_more {
                let load_label = if state.loading {
                    "Loading older messages…"
                } else {
                    "Load older messages"
                };
                let mut load_btn = button(text(load_label).size(12))
                    .padding([6, 12])
                    .style(theme::toggle_button(false, false));
                if !state.loading {
                    load_btn = load_btn.on_press(Message::LoadOlderMessages);
                }
                timeline = timeline.push(
                    container(load_btn)
                        .width(Length::Fill)
                        .center_x(Length::Fill),
                );
            }

            if state.messages.is_empty() {
                let empty_copy = if state.loading {
                    "Loading messages…".to_string()
                } else {
                    format!(
                        "Welcome to #{ch_name}! Send a message below — Markdown (**bold**, *italic*, `code`, lists, and quotes) is rendered live."
                    )
                };
                timeline = timeline.push(
                    container(text(empty_copy).size(13).color(theme::TEXT_MUTED))
                        .padding(16)
                        .width(Length::Fill)
                        .style(theme::card_style),
                );
            } else {
                let md_settings = markdown::Settings::with_text_size(14, Theme::Dark);
                for rendered in &state.messages {
                    timeline = timeline.push(self.view_chat_message(
                        conn,
                        ch_id,
                        rendered,
                        can_moderate,
                        md_settings,
                    ));
                }
            }
        } else {
            timeline = timeline.push(
                container(
                    text("Select a text channel in the sidebar to view chat history.")
                        .size(13)
                        .color(theme::TEXT_MUTED),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style),
            );
        }

        let timeline_scroll = scrollable(timeline)
            .id(CHAT_TIMELINE_ID)
            .width(Length::Fill)
            .height(Length::Fill);

        // Pinned message composer at the bottom
        let mut composer_col = Column::new()
            .spacing(8)
            .padding([12, 18])
            .width(Length::Fill);

        if let Some(reply) = conn
            .chat
            .replying_to
            .as_ref()
            .filter(|r| r.channel_id == ch_id)
        {
            composer_col = composer_col.push(
                container(
                    row![
                        text(format!(
                            "Replying to {}: {}",
                            reply.author_name, reply.snippet
                        ))
                        .size(12)
                        .color(theme::TEXT_PRIMARY)
                        .width(Length::Fill),
                        button(text("Cancel").size(11))
                            .padding([2, 8])
                            .style(theme::subtle_action_button)
                            .on_press(Message::CancelReply),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([6, 10])
                .width(Length::Fill)
                .style(theme::reply_banner_style),
            );
        }

        let draft = conn.chat.draft(ch_id);
        let can_send = !ch_id.is_empty() && !draft.trim().is_empty();
        let mut send_btn = button(text("Send").size(13))
            .padding([9, 16])
            .style(theme::toggle_button(false, can_send));
        if can_send {
            send_btn = send_btn.on_press(Message::SendChat);
        }

        composer_col = composer_col
            .push(
                row![
                    text_input(&format!("Message #{ch_name} (Markdown supported)…"), draft)
                        .on_input(Message::ChatDraftChanged)
                        .on_submit(Message::SendChat)
                        .padding(10)
                        .width(Length::Fill),
                    send_btn,
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .push(
                text(
                    "Enter to send  •  **bold**  *italic*  `code`  > quote  •  Click links to copy",
                )
                .size(11)
                .color(theme::TEXT_MUTED),
            );

        let chat_column = column![
            timeline_scroll,
            container(composer_col)
                .width(Length::Fill)
                .style(theme::voice_bar_style),
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        let mut body_row = Row::new()
            .width(Length::Fill)
            .height(Length::Fill)
            .push(chat_column);

        if conn.show_members {
            body_row = body_row.push(self.view_members_drawer(conn));
        }

        column![header, body_row]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_chat_message<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        channel_id: &'a str,
        rendered: &'a chat::RenderedMessage,
        can_moderate: bool,
        md_settings: markdown::Settings,
    ) -> Element<'a, Message> {
        let msg = &rendered.msg;
        let is_author = msg.author_id == conn.self_user.id;
        let is_editing = conn
            .chat
            .editing
            .as_ref()
            .is_some_and(|e| e.message_id == msg.id);
        let picker_open = conn.chat.reaction_picker_for.as_deref() == Some(msg.id.as_str());

        let mut card = Column::new().spacing(6).width(Length::Fill);

        // Optional reply reference line
        if let Some(parent_id) = &msg.reply_to_id {
            let reply_label = match conn.chat.find_message(channel_id, parent_id) {
                Some(parent) => format!(
                    "↳ {}: {}",
                    parent.author_name,
                    single_line_snippet(&parent.content, 80)
                ),
                None => "↳ Replying to an earlier or deleted message".to_string(),
            };
            card = card.push(text(reply_label).size(11).color(theme::TEXT_MUTED));
        }

        // Author + timestamp + action strip
        let ts = format_timestamp_ms(msg.created_at_ms);
        let mut meta_row = row![
            text(&msg.author_name).size(14).color(if is_author {
                theme::ACCENT
            } else {
                theme::TEXT_PRIMARY
            }),
            text(ts).size(11).color(theme::TEXT_MUTED),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if msg.edited_at_ms.is_some() {
            meta_row = meta_row.push(text("(edited)").size(11).color(theme::TEXT_MUTED));
        }

        meta_row = meta_row
            .push(Space::new().width(Length::Fill))
            .push(
                button(text("Reply").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::StartReply {
                        channel_id: channel_id.to_string(),
                        message_id: msg.id.clone(),
                        author_name: msg.author_name.clone(),
                        snippet: single_line_snippet(&msg.content, 80),
                    }),
            )
            .push(
                button(text("+ React").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::ToggleReactionPicker(msg.id.clone())),
            );

        if is_author && !is_editing {
            meta_row = meta_row.push(
                button(text("Edit").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::StartEdit {
                        message_id: msg.id.clone(),
                        content: msg.content.clone(),
                    }),
            );
        }

        if is_author || can_moderate {
            meta_row = meta_row.push(
                button(text("Delete").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::DeleteChat(msg.id.clone())),
            );
        }

        card = card.push(meta_row);

        // Message body: inline edit box OR cached Iced Markdown widget
        if is_editing && let Some(edit) = &conn.chat.editing {
            card = card.push(
                row![
                    text_input("Edit message…", &edit.draft)
                        .on_input(Message::EditDraftChanged)
                        .on_submit(Message::SubmitEdit)
                        .padding(8)
                        .width(Length::Fill),
                    button(text("Save").size(12))
                        .padding([6, 10])
                        .style(theme::toggle_button(false, true))
                        .on_press(Message::SubmitEdit),
                    button(text("Cancel").size(12))
                        .padding([6, 10])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::CancelEdit),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
        } else {
            let md_body =
                markdown::view(&rendered.markdown, md_settings).map(Message::MarkdownLinkClicked);
            card = card.push(md_body);
        }

        // Reaction pills
        if !msg.reactions.is_empty() {
            let mut pills = Row::new().spacing(6).align_y(Alignment::Center);
            for reaction in &msg.reactions {
                let reacted = reaction.user_ids.iter().any(|u| u == &conn.self_user.id);
                let label = format!("{} {}", reaction.emoji, reaction.user_ids.len());
                pills = pills.push(
                    button(text(label).size(12))
                        .padding([3, 8])
                        .style(theme::reaction_pill_button(reacted))
                        .on_press(Message::ToggleReaction {
                            message_id: msg.id.clone(),
                            emoji: reaction.emoji.clone(),
                        }),
                );
            }
            card = card.push(pills);
        }

        // Expandable quick-reaction emoji palette
        if picker_open {
            let mut picker = Row::new().spacing(4).align_y(Alignment::Center);
            for &emoji in QUICK_REACTIONS {
                picker = picker.push(
                    button(text(emoji).size(13))
                        .padding([3, 7])
                        .style(theme::reaction_pill_button(false))
                        .on_press(Message::ToggleReaction {
                            message_id: msg.id.clone(),
                            emoji: emoji.to_string(),
                        }),
                );
            }
            card = card.push(picker);
        }

        container(card)
            .padding([10, 14])
            .width(Length::Fill)
            .style(theme::message_card_style)
            .into()
    }

    fn view_members_drawer<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
        let mut roster = Column::new()
            .spacing(8)
            .padding(14)
            .width(Length::Fill)
            .push(text("MEMBERS").size(11).color(theme::TEXT_MUTED));

        let mut sorted_users: Vec<&UserInfo> = conn.users.iter().collect();
        sorted_users.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.display_name.cmp(&b.display_name))
        });

        for u in sorted_users {
            let role = Role::try_from(u.role).unwrap_or(Role::Member);
            let role_tag = match role {
                Role::Owner => "Owner",
                Role::Admin => "Admin",
                Role::Member => "Member",
            };
            roster = roster.push(
                row![
                    container(Space::new().width(8).height(8))
                        .style(theme::speaking_dot_style(u.online)),
                    text(&u.display_name).size(13).color(if u.online {
                        theme::TEXT_PRIMARY
                    } else {
                        theme::TEXT_MUTED
                    }),
                    Space::new().width(Length::Fill),
                    text(role_tag).size(11).color(theme::TEXT_MUTED),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }

        let fp_hex = conn.fingerprint.to_colon_hex();
        let fp_short = &fp_hex[..fp_hex.len().min(17)];
        let footer = container(
            text(format!("TLS {fp_short}…"))
                .size(10)
                .color(theme::TEXT_MUTED),
        )
        .padding([10, 14])
        .width(Length::Fill);

        container(
            column![scrollable(roster).height(Length::Fill), footer]
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(220)
        .height(Length::Fill)
        .style(theme::sidebar_style)
        .into()
    }

    fn is_participant_speaking(&self, participant: &VoiceParticipant, is_self: bool) -> bool {
        if is_self {
            return !self.self_muted && self.telemetry.local_speaking;
        }
        // The SFU's view also works while deafened, when no remote audio reaches the mixer.
        let sfu_speaking = self
            .connected
            .as_ref()
            .is_some_and(|conn| conn.active_speakers.contains(&participant.user_id));
        sfu_speaking
            || self
                .telemetry
                .remote_tracks
                .get(&participant.voice_track_id)
                .is_some_and(|t| t.activity.speaking)
    }
}

/// Short label such as `Screen 1920×1080 60 fps AV1` or `Camera 1280×720 30 fps H.264`.
fn stream_format(info: &VideoStreamInfo) -> String {
    let kind = match info.kind() {
        VideoStreamKind::VideoStreamScreen => "Screen",
        VideoStreamKind::VideoStreamWebcam => "Camera",
    };
    let codec = match info.codec() {
        VideoCodec::Av1 => "AV1",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::H264 => "H.264",
    };
    let chroma = if info.chroma_444 { " 4:4:4" } else { "" };
    format!(
        "{kind} {}×{} {} fps {codec}{chroma}",
        info.width, info.height, info.fps_num
    )
}

fn client_actor_stream() -> impl Stream<Item = Message> {
    iced::stream::channel(128, async |mut output| {
        let store = match std::env::var_os("ENTMOOT_PROFILE_DIR") {
            Some(dir) => {
                let p = PathBuf::from(dir);
                ClientProfileStore::open_at(p.join("config"), p.join("data"))
            }
            None => ClientProfileStore::open_default(),
        };

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<ClientCommand>();
        let (update_tx, mut update_rx) = mpsc::channel::<ClientUpdate>(128);

        tokio::spawn(run_client_actor(store, cmd_rx, update_tx));

        let _ = output.send(Message::ActorReady(cmd_tx)).await;

        while let Some(update) = update_rx.recv().await {
            if output
                .send(Message::CoreUpdate(Box::new(update)))
                .await
                .is_err()
            {
                break;
            }
        }
    })
}
