//! Entmoot pure-Rust desktop client built on Iced 0.14 (`wgpu` backend).
//!
//! All networking, Ed25519 identity management, profile persistence, global Push-to-Talk,
//! and 48 kHz Opus voice I/O live in `entmoot-client-core`; this binary is a thin reactive view.
//!
//! Set `ENTMOOT_PROFILE=alice` to run instances with separate identities side by side for
//! testing; each named profile is kept next to the default one, so it survives reboots.
//! `ENTMOOT_PROFILE_DIR=<dir>` puts a profile at an explicit path instead.

// Release builds on Windows open no console window; logs go to the profile's log file instead.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod attachments;
mod channel_dialog;
mod channel_drag;
mod chat;
mod icon;
mod logging;
mod mentions;
mod share_dialog;
mod stats;
mod theme;
mod video_stage;
mod video_tile;
mod view;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use attachments::{ImageCache, PendingUploads, SaveState, inline_image};
use channel_dialog::{ChannelDialog, ChannelDialogMsg, DialogOutcome};
use channel_drag::{ChannelDrag, DropEdge};
use chat::{
    ChatApplyOutcome, ChatStore, EditTarget, MESSAGE_PAGE_LIMIT, MarkdownJob, ParsedMarkdown,
    ReplyTarget,
};
use entmoot_audio::{
    AudioAppSource, AudioDeviceInfo, MicTestSnapshot, NoiseSuppressionMode, SoundEffect,
    VoiceDspConfig,
};
use entmoot_client_core::{
    CaptureTargetInfo, ChannelChanges, ClientCommand, ClientProfileStore, ClientUpdate, PttKey,
    PttStatus, SavedInputMode, SavedServer, StreamQuality, UpdateStatus, UploadId, VideoFrameSlot,
    VideoTelemetrySnapshot, VoiceTelemetrySnapshot, WebcamDeviceInfo, WebcamShareConfig,
    run_client_actor,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::{CertFingerprint, InviteUri};
use entmoot_proto::wire::{
    AttachmentInfo, ChannelInfo, ChannelKind, Role, UserInfo, VideoStreamInfo, VideoStreamKind,
    VoiceChannelParticipants, VoiceParticipant,
};
use iced::futures::{SinkExt, Stream};
use iced::keyboard::{self, Key, Location};
use iced::widget::{Id, markdown, operation};
use iced::{Size, Subscription, Task, Theme, clipboard, event, window};
use mentions::MentionPick;
use share_dialog::{ShareDialog, ShareDialogMsg};
use stats::{Counter, RateMeter};
use tokio::sync::mpsc;
use video_stage::{VideoLayout, VideoStageState};

const CHAT_TIMELINE_ID: Id = Id::new("chat-timeline");
/// The message composer, focused again after completing an `@name` in it.
const COMPOSER_INPUT_ID: Id = Id::new("chat-composer");
/// Name field of the channel dialog, focused when the dialog opens.
const CHANNEL_NAME_INPUT_ID: Id = Id::new("channel-name-input");

/// Initial logical size of the main Entmoot window.
const MAIN_WINDOW_SIZE: Size = Size::new(1180.0, 760.0);
/// How long a status toast shows before it fades out.
const TOAST_SHOWN: Duration = Duration::from_secs(4);
/// How long a status toast takes to fade out.
const TOAST_FADE: Duration = Duration::from_millis(500);
/// Initial logical size of the video popout window.
const POPOUT_WINDOW_SIZE: Size = Size::new(960.0, 600.0);
/// Minimum logical size of the video popout window (allows compact PiP resizing).
const POPOUT_MIN_SIZE: Size = Size::new(360.0, 240.0);
/// Maximum time to wait for the core actor to close its QUIC sessions before forcing exit.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(target_os = "linux")]
fn window_platform_settings() -> window::settings::PlatformSpecific {
    window::settings::PlatformSpecific {
        application_id: "entmoot".to_string(),
        ..window::settings::PlatformSpecific::default()
    }
}

#[cfg(not(target_os = "linux"))]
fn window_platform_settings() -> window::settings::PlatformSpecific {
    window::settings::PlatformSpecific::default()
}

/// Set when the user restarts to finish an update: once the UI has closed, `main` starts the
/// updated app.
static RESTART_AFTER_EXIT: AtomicBool = AtomicBool::new(false);

fn main() -> iced::Result {
    logging::init(&profile_store().log_dir());

    let result = iced::daemon(EntmootApp::boot, EntmootApp::update, EntmootApp::view)
        .title(EntmootApp::title)
        .theme(Theme::Dark)
        .subscription(EntmootApp::subscription)
        .run();

    if RESTART_AFTER_EXIT.load(Ordering::Relaxed) {
        match entmoot_client_core::update::relaunch() {
            Ok(()) => tracing::info!("started the updated app"),
            Err(e) => tracing::warn!(error = %e, "failed to start the updated app"),
        }
    }
    result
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
    /// Core actor exited after closing its QUIC sessions.
    ActorStopped,
    /// Safety timeout fired while waiting for the core actor to finish shutting down.
    ShutdownTimedOut,
    CoreUpdate(Box<ClientUpdate>),
    KeyboardEvent(keyboard::Event),
    WindowClosed(window::Id),
    ShowJoinView,
    /// Opens the settings at a page, or closes them if that page is open.
    ToggleSettings(SettingsPage),
    /// Shows a page of the open settings, picked in the sidebar.
    ShowSettingsPage(SettingsPage),
    /// Closes the settings (Done, or Esc).
    CloseSettings,
    DisplayNameChanged(String),
    InviteUriChanged(String),
    ConnectSubmitted,
    ConnectSavedServer(usize),
    DisconnectPressed,
    /// Tries to reconnect to the viewed server now, rather than after the current delay.
    RetryReconnect,
    /// Opens (`true`) or closes the viewed server's menu (invite, disconnect, leave).
    ShowServerMenu(bool),
    /// Opens (`true`) or closes the dialog confirming that we leave the viewed server.
    ShowLeaveServer(bool),
    /// Opens a voice participant's menu, right-clicked in the sidebar or on the stage.
    OpenParticipantMenu(ParticipantMenu),
    /// Closes the voice participant menu.
    CloseParticipantMenu,
    /// Opens the profile card of the member with this user ID, or closes it (`None`).
    ShowProfile(Option<String>),
    /// Removes the member with this user ID from their voice channel (Admins and Owners).
    KickFromVoice(String),
    /// Leaves the viewed server, as confirmed in its dialog.
    ConfirmLeaveServer,
    /// Opens the dialog confirming that we remove the saved server at this index, without
    /// connecting to it.
    ShowRemoveSavedServer(usize),
    /// Closes that dialog without removing the server.
    CancelRemoveSavedServer,
    /// Removes the saved server, as confirmed in its dialog.
    ConfirmRemoveSavedServer,
    SelectTextChannel(String),
    ShowVoiceStage,
    ToggleMembersDrawer,
    ChatDraftChanged(String),
    /// Ctrl+V (Cmd+V) in the composer: the draft with the clipboard's text pasted. The
    /// clipboard's files or image are attached too.
    ChatDraftPasted(String),
    SendChat,
    /// Completes the `@name` being typed in the composer to the member with this user ID.
    PickMention(String),
    /// A key that moves through or accepts the mention suggestions, when they show.
    MentionKey(MentionKey),
    /// Esc while connected: closes the image viewer, or else hides the mention suggestions.
    EscapePressed,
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
    /// Opens the file picker to choose our avatar.
    PickAvatar,
    /// An image was chosen as our avatar (`None` if the dialog was cancelled).
    AvatarPicked(Option<PathBuf>),
    /// Removes our avatar.
    RemoveAvatar,
    /// Opens the file picker to attach files to the next message.
    PickFiles,
    /// Files chosen in the file picker or dropped on the window, to attach.
    AttachFiles(Vec<PathBuf>),
    /// Ctrl+V (Cmd+V) outside any text field: attaches the clipboard's files or image.
    PasteShortcut,
    /// Removes an upload from the composer, cancelling it if it is still sending.
    RemoveUpload(UploadId),
    /// Files are dragged over a window.
    FilesHovered(window::Id),
    /// Dragged files left the window without being dropped.
    FilesHoveredLeft,
    /// A file was dropped on a window.
    FileDropped(window::Id, PathBuf),
    /// Opens an image attachment in the viewer.
    OpenImageViewer(Box<AttachmentInfo>),
    CloseImageViewer,
    /// Time to draw the next frames of the animated images on screen.
    AnimationTick(Instant),
    /// Time to fade the status toast, or to hide it once it has faded.
    ToastTick(Instant),
    /// A window gained (`true`) or lost focus.
    WindowFocusChanged(window::Id, bool),
    /// Asks where to save an attachment.
    SaveAttachment(Box<AttachmentInfo>),
    /// Where to save an attachment was chosen (`None` if the dialog was cancelled).
    SaveTargetChosen(Box<AttachmentInfo>, Option<PathBuf>),
    /// A message's Markdown was parsed off the UI thread.
    MarkdownParsed(Box<ParsedMarkdown>),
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
    /// Turns local notification sounds on or off.
    ToggleSoundsEnabled,
    /// Moves the notification sound volume slider; saved on release.
    SoundVolumeDragged(f32),
    /// Releases the notification sound volume slider, saving it and playing a preview cue.
    SoundVolumeReleased,
    /// Plays a sample notification sound from Settings.
    PreviewSound(SoundEffect),
    /// Saves new resolution, framerate and bitrate settings for screen shares or the camera.
    SetStreamQuality(VideoStreamKind, StreamQuality),
    /// Moves a stream bitrate slider; saved when it is released.
    StreamBitrateDragged(VideoStreamKind, u32),
    /// Releases a stream bitrate slider, saving the bitrate it was moved to.
    StreamBitrateReleased(VideoStreamKind),
    /// Shows or hides each stream's format, encoder, frame rates, bitrate and timings.
    ToggleStreamInfo,
    /// Shows or hides voice diagnostics (packet counts, xruns, RTT, jitter) in the voice stage.
    ToggleAudioInfo,
    /// Looks for a new release now.
    CheckForUpdates,
    /// Turns the automatic update checks on or off.
    ToggleCheckForUpdates,
    /// Downloads and installs the update the last check found.
    InstallUpdate,
    /// Closes the app and starts the updated one.
    RestartToUpdate,
    /// Hides the update banner until there is news about another update.
    DismissUpdateBanner,
    /// Copies the link to an update's release page.
    CopyReleaseLink(String),
    RefreshDevicesPressed,
    ToggleMicTest,
    TrackVolumeChanged {
        track_id: u32,
        volume: f32,
    },
    /// Releases a participant volume slider drag so its hover-only controls can hide again.
    TrackVolumeReleased(u32),
    /// Cursor entered a remote participant's card (`voice_track_id`).
    ParticipantCardEntered(u32),
    /// Cursor left a remote participant's card (`voice_track_id`).
    ParticipantCardExited(u32),
    ToggleTrackMute(u32),
    /// Opens the Share Screen picker dialog. `new_source` forces picking a fresh source on Linux
    /// even when the last shared source is remembered.
    OpenShareDialog {
        new_source: bool,
    },
    /// Input to the open Share Screen picker dialog.
    ShareDialog(ShareDialogMsg),
    StopScreenShare,
    StartWebcam,
    StopWebcam,
    WatchStream(u32),
    StopWatchingStream(u32),
    /// Hides or shows our own live stream's self-preview on the video stage without stopping it.
    SetOwnStreamHidden {
        track_id: u32,
        hidden: bool,
    },
    /// Switches the multi-tile video stage between Grid and Spotlight layouts.
    SetVideoLayout(VideoLayout),
    /// Pins a specific video tile into Spotlight mode (and switches to Spotlight).
    SpotlightStream(u32),
    /// Shows or hides the horizontal filmstrip below the spotlighted tile.
    ToggleFilmstrip,
    /// Opens the video popout window (or focuses it if already open).
    OpenPopoutWindow,
    /// Opens the popout window focused on a specific video tile.
    PopOutStream(u32),
    /// Closes the video popout window and returns video tiles to the main window.
    ClosePopoutWindow,
    /// Brings an already-open popout window to the front.
    FocusPopoutWindow,
    /// Toggles always-on-top for the popout window.
    TogglePopoutOnTop,
    /// Shows a video tile fullscreen in the active video window, or leaves fullscreen if it already is.
    ToggleStreamFullscreen(u32),
    ExitStreamFullscreen,
    /// Opens the dialog creating a channel of this kind.
    OpenCreateChannel(ChannelKind),
    /// Opens the settings dialog of the channel with this ID.
    OpenChannelSettings(String),
    /// Input to the open channel dialog.
    ChannelDialog(ChannelDialogMsg),
    /// A channel row was dragged far enough to start moving the channel.
    ChannelDragStarted(String),
    /// While a channel is dragged: the cursor is over this half of this channel's row.
    ChannelDragOver(String, DropEdge),
    /// The dragged channel was let go.
    ChannelDropped,
    /// A voice participant row was dragged far enough to start moving them to another channel.
    VoiceUserDragStarted {
        user_id: String,
        from_channel_id: String,
    },
    /// While a voice participant is dragged: the cursor is over this voice channel.
    VoiceUserDragOver(String),
    /// While a voice participant is dragged: the cursor left this voice channel.
    VoiceUserDragLeave(String),
    /// The dragged voice participant was let go.
    VoiceUserDropped,
    CreateInvitePressed,
    /// Copies the invite URI and closes its card.
    CopyInvitePressed(String),
    /// Closes the invite card without copying.
    DismissInvite,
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
        /// Whether the user hid this stream's self-preview from the video stage.
        hidden: bool,
    },
}

/// A page of the settings, picked from the list the sidebar shows while they are open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    /// Our avatar.
    Profile,
    /// Audio devices, the mic test, input mode and voice processing.
    Audio,
    /// The camera, and the quality of camera and screen streams.
    Video,
    /// Notification sounds.
    Notifications,
    /// The running version and update checks.
    Updates,
}

impl SettingsPage {
    /// Every page, in the order the sidebar lists them.
    const ALL: [Self; 5] = [
        Self::Profile,
        Self::Audio,
        Self::Video,
        Self::Notifications,
        Self::Updates,
    ];
}

/// Where a voice participant's menu was opened: everyone in voice shows in the sidebar, and
/// the people in our own channel on the stage too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuPlace {
    Sidebar,
    Stage,
}

/// A voice participant being dragged in the sidebar from one voice channel to another.
#[derive(Debug, Clone, PartialEq, Eq)]
struct VoiceUserDrag {
    user_id: String,
    from_channel_id: String,
    over_channel_id: Option<String>,
}

/// A voice participant's menu (profile, mute, kick), opened by right-clicking them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParticipantMenu {
    user_id: String,
    place: MenuPlace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveStage {
    TextChat,
    VoiceStage,
}

/// Keys for the members suggested while an `@name` is typed in the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MentionKey {
    /// Up: selects the suggestion above, wrapping around.
    Previous,
    /// Down: selects the suggestion below, wrapping around.
    Next,
    /// Tab (or Enter, through `SendChat`): completes the `@name` to the selected member.
    Accept,
}

/// The mention suggestions' state for the `@name` being typed in the composer; reset whenever
/// the draft changes.
#[derive(Debug, Clone, Copy, Default)]
struct MentionPicker {
    /// Index of the highlighted suggestion.
    selected: usize,
    /// Whether Esc hid the suggestions.
    dismissed: bool,
}

/// A short confirmation under the header, such as "Invite URI copied to clipboard", that
/// fades out after [`TOAST_SHOWN`].
struct StatusToast {
    text: String,
    shown_at: Instant,
}

impl StatusToast {
    /// How opaque the toast is at `now`: 1 until it starts fading, then down to 0.
    fn opacity(&self, now: Instant) -> f32 {
        let fading = now.saturating_duration_since(self.shown_at + TOAST_SHOWN);
        1.0 - (fading.as_secs_f32() / TOAST_FADE.as_secs_f32()).min(1.0)
    }
}

/// A paste into the composer: the channel's draft before it and after it.
struct ComposerPaste {
    channel_id: String,
    before: String,
    after: String,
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
    /// Opus bitrate our voice is sent at in the joined voice channel: the preferred bitrate,
    /// lowered to the channel's cap.
    voice_bitrate_kbps: u32,
    /// Streams live in the joined voice channel, including our own.
    video_streams: Vec<VideoStreamInfo>,
    /// Streams being watched, in the order they were opened, with their decoded-frame slots.
    watched_streams: Vec<(u32, VideoFrameSlot)>,
    /// Who watches each of our own streams (sorted user IDs), by video track ID; a stream is
    /// missing until the server first says, which servers too old to say never do.
    stream_viewers: HashMap<u32, Vec<String>>,
    screen_share: LocalVideoState,
    webcam: LocalVideoState,
    latest_invite: Option<String>,
    /// Channel create / settings dialog, while open.
    channel_dialog: Option<ChannelDialog>,
    /// The channel being dragged in the sidebar to reorder it, while a drag is on.
    channel_drag: Option<ChannelDrag>,
    /// The voice participant being dragged in the sidebar to another voice channel, while on.
    voice_user_drag: Option<VoiceUserDrag>,
    /// Share Screen source & audio picker dialog, while open.
    share_dialog: Option<ShareDialog>,
    /// Whether the dialog confirming that we leave this server is open.
    confirm_leave: bool,
    /// Whether the server menu under the sidebar's server name is open.
    server_menu_open: bool,
    /// The voice participant menu, while open.
    participant_menu: Option<ParticipantMenu>,
    /// The member whose profile card is open, by user ID.
    profile: Option<String>,
    /// Files uploading for each channel's next message.
    uploads: PendingUploads,
    /// Decoded thumbnails of the selected channel, the full image in the viewer, and members'
    /// avatars.
    images: ImageCache,
    /// The clock animated images play by, advanced by animation ticks.
    animation_now: Instant,
    /// Attachments being saved or saved, by attachment ID.
    saves: HashMap<String, SaveState>,
    /// The image attachment open in the viewer.
    image_viewer: Option<AttachmentInfo>,
    /// Whether files are being dragged over the main window.
    files_hovering: bool,
    /// The latest paste into the composer, undone if the clipboard held files: file managers
    /// also put their paths or names there as text.
    composer_paste: Option<ComposerPaste>,
    /// The mention suggestions for the `@name` being typed in the composer.
    mention_picker: MentionPicker,
    /// The channel whose message goes out once its files finish uploading: Send was pressed
    /// while they uploaded.
    send_after_uploads: Option<String>,
    /// While the core reconnects after the connection dropped: the attempt under way (`0`
    /// before the first).
    reconnect_attempt: Option<u32>,
}

impl ConnectedServerState {
    /// The `@name` typed at the end of the selected channel's draft and the members it could
    /// mean, unless there are none or Esc hid them.
    fn mention_suggestions(&self) -> Option<(mentions::Query<'_>, Vec<&UserInfo>)> {
        if self.mention_picker.dismissed {
            return None;
        }
        let channel_id = self.selected_text_channel.as_deref()?;
        let query = mentions::active_query(self.chat.draft(channel_id))?;
        let found = mentions::suggestions(query.text, &self.users, &self.self_user.id);
        (!found.is_empty()).then_some((query, found))
    }

    /// Completes the `@name` being typed to the highlighted suggestion. Returns false if no
    /// suggestions show.
    fn accept_mention(&mut self) -> bool {
        let Some((_, found)) = self.mention_suggestions() else {
            return false;
        };
        let user_id = found[self.mention_picker.selected.min(found.len() - 1)]
            .id
            .clone();
        self.pick_mention(&user_id)
    }

    /// Completes the `@name` being typed to the member `user_id`, remembering whom it means.
    /// Returns false if no `@name` is being typed or `user_id` is no member.
    fn pick_mention(&mut self, user_id: &str) -> bool {
        let Some(channel_id) = self.selected_text_channel.clone() else {
            return false;
        };
        let Some(name) = self
            .users
            .iter()
            .find(|u| u.id == user_id)
            .map(|u| u.display_name.clone())
        else {
            return false;
        };
        let draft = self.chat.draft(&channel_id);
        let Some(query) = mentions::active_query(draft) else {
            return false;
        };
        let completed = mentions::complete(draft, query, &name);
        self.chat.set_draft(&channel_id, completed);
        self.chat.pick_mention(
            &channel_id,
            MentionPick {
                name,
                user_id: user_id.to_string(),
            },
        );
        self.mention_picker = MentionPicker::default();
        true
    }

    /// Whether we may create, change and delete channels.
    fn can_manage_channels(&self) -> bool {
        matches!(
            Role::try_from(self.self_user.role),
            Ok(Role::Admin | Role::Owner)
        )
    }

    /// Whether we may remove `user_id` from voice: Admins remove Members and Admins, Owners
    /// anyone, and nobody themselves. The server checks the same.
    fn can_kick_from_voice(&self, user_id: &str) -> bool {
        self.can_manage_channels()
            && user_id != self.self_user.id
            && self
                .users
                .iter()
                .find(|u| u.id == user_id)
                .is_some_and(|u| u.role <= self.self_user.role)
    }

    /// Whether we may drag `user_id` between voice channels: anyone can drag themselves, and
    /// Admins/Owners can move anyone they may kick from voice.
    fn can_move_voice_user(&self, user_id: &str) -> bool {
        user_id == self.self_user.id || self.can_kick_from_voice(user_id)
    }

    /// Cancels `voice_user_drag` if the dragged user is no longer in `from_channel_id`.
    fn sync_voice_user_drag(&mut self) {
        let Some(drag) = &self.voice_user_drag else {
            return;
        };
        let in_source =
            if self.active_voice_channel.as_deref() == Some(drag.from_channel_id.as_str()) {
                self.voice_participants
                    .iter()
                    .any(|p| p.user_id == drag.user_id)
            } else {
                self.voice_channel_participants
                    .get(&drag.from_channel_id)
                    .is_some_and(|people| people.iter().any(|p| p.user_id == drag.user_id))
            };
        if !in_source {
            self.voice_user_drag = None;
        }
    }

    /// The voice channel `user_id` is in, if any.
    fn voice_channel_of(&self, user_id: &str) -> Option<&ChannelInfo> {
        let ours = self
            .active_voice_channel
            .as_deref()
            .filter(|_| self.voice_participants.iter().any(|p| p.user_id == user_id));
        let channel_id = ours.or_else(|| {
            self.voice_channel_participants
                .iter()
                .find(|(_, people)| people.iter().any(|p| p.user_id == user_id))
                .map(|(id, _)| id.as_str())
        })?;
        self.channels.iter().find(|c| c.id == channel_id)
    }

    /// The voice track of `user_id` while they are in our voice channel with us, which mutes
    /// them for us and sets how loud we hear them.
    fn voice_track_of(&self, user_id: &str) -> Option<u32> {
        if user_id == self.self_user.id {
            return None;
        }
        self.voice_participants
            .iter()
            .find(|p| p.user_id == user_id)
            .map(|p| p.voice_track_id)
    }

    /// Whether we are the server's only owner, who may not leave it.
    fn is_last_owner(&self) -> bool {
        let owner = Role::Owner as i32;
        self.self_user.role == owner
            && !self
                .users
                .iter()
                .any(|u| u.role == owner && u.id != self.self_user.id)
    }

    /// Drops what is kept for channels no longer in `channels`, closes the dialog of a deleted
    /// channel and moves the text channel selection off a deleted one. Returns the newly
    /// selected text channel if its messages need loading.
    fn forget_deleted_channels(&mut self) -> (Option<String>, Vec<UploadId>) {
        let ids: HashSet<&str> = self.channels.iter().map(|c| c.id.as_str()).collect();
        self.chat.retain_channels(|id| ids.contains(id));
        let cancelled = self.uploads.retain_channels(|id| ids.contains(id));
        self.send_after_uploads
            .take_if(|id| !ids.contains(id.as_str()));
        self.voice_channel_participants
            .retain(|id, _| ids.contains(id.as_str()));
        if self
            .channel_drag
            .as_ref()
            .is_some_and(|drag| !ids.contains(drag.channel_id.as_str()))
        {
            self.channel_drag = None;
        }
        if let Some(drag) = &mut self.voice_user_drag {
            if !ids.contains(drag.from_channel_id.as_str()) {
                self.voice_user_drag = None;
            } else if drag
                .over_channel_id
                .as_deref()
                .is_some_and(|id| !ids.contains(id))
            {
                drag.over_channel_id = None;
            }
        }
        if self
            .channel_dialog
            .as_ref()
            .and_then(ChannelDialog::editing_channel_id)
            .is_some_and(|id| !ids.contains(id))
        {
            self.channel_dialog = None;
        }
        if self
            .selected_text_channel
            .as_deref()
            .is_some_and(|id| ids.contains(id))
        {
            return (None, cancelled);
        }
        self.selected_text_channel = self
            .channels
            .iter()
            .find(|c| c.kind == ChannelKind::ChannelText as i32)
            .map(|c| c.id.clone());
        let load = self
            .selected_text_channel
            .clone()
            .filter(|id| self.chat.begin_initial_load(id));
        (load, cancelled)
    }

    /// The images the view shows: the selected channel's thumbnails (newest message first), and
    /// the others: the viewer's thumbnail (shown while the full image loads) and full image, and
    /// the members' avatars.
    fn needed_images(&self) -> (Vec<BlobHash>, Vec<BlobHash>) {
        let mut inline = Vec::new();
        if let Some(state) = self
            .selected_text_channel
            .as_deref()
            .and_then(|id| self.chat.channel(id))
        {
            for rendered in state.messages.iter().rev() {
                for attachment in &rendered.msg.attachments {
                    if let Some((thumb, _, _)) = inline_image(attachment) {
                        inline.push(thumb);
                    }
                }
            }
        }
        let mut others = Vec::new();
        if let Some(attachment) = &self.image_viewer {
            if let Some((thumb, _, _)) = inline_image(attachment) {
                others.push(thumb);
            }
            if let Ok(full) = BlobHash::parse(&attachment.blob_hash) {
                others.push(full);
            }
        }
        others.extend(
            self.users
                .iter()
                .filter_map(|u| BlobHash::parse(u.avatar_hash.as_deref()?).ok()),
        );
        (inline, others)
    }

    /// Forgets who watched `ended`, our stream that stopped.
    fn forget_viewers(&mut self, ended: &LocalVideoState) {
        if let LocalVideoState::Live { info, .. } = ended {
            self.stream_viewers.remove(&info.video_track_id);
        }
    }

    /// Whether our own live stream `track_id` has its self-preview hidden, or `None` if `track_id`
    /// is not one of our live local streams.
    fn local_video_hidden(&self, track_id: u32) -> Option<bool> {
        for state in [&self.screen_share, &self.webcam] {
            if let LocalVideoState::Live { info, hidden, .. } = state
                && info.video_track_id == track_id
            {
                return Some(*hidden);
            }
        }
        None
    }

    /// Hides or shows our own live stream `track_id`'s self-preview. Returns whether the state
    /// changed.
    fn set_local_video_hidden(&mut self, track_id: u32, new_hidden: bool) -> bool {
        for state in [&mut self.screen_share, &mut self.webcam] {
            if let LocalVideoState::Live { info, hidden, .. } = state
                && info.video_track_id == track_id
            {
                if *hidden == new_hidden {
                    return false;
                }
                *hidden = new_hidden;
                return true;
            }
        }
        false
    }

    /// Whether any of our live local streams currently has its self-preview hidden.
    fn has_hidden_own_stream(&self) -> bool {
        [&self.screen_share, &self.webcam]
            .into_iter()
            .any(|state| matches!(state, LocalVideoState::Live { hidden: true, .. }))
    }

    /// Display names of the people watching our stream `track_id`, or `None` until the server
    /// says.
    fn stream_viewer_names(&self, track_id: u32) -> Option<Vec<String>> {
        self.stream_viewers
            .get(&track_id)
            .map(|ids| self.display_names(ids))
    }

    /// Display names of the people watching any of our streams, each once, or `None` while the
    /// server has said nothing about any stream we share.
    fn own_viewer_names(&self) -> Option<Vec<String>> {
        let mut ids: Option<HashSet<&String>> = None;
        for state in [&self.screen_share, &self.webcam] {
            if let LocalVideoState::Live { info, .. } = state
                && let Some(watching) = self.stream_viewers.get(&info.video_track_id)
            {
                ids.get_or_insert_default().extend(watching);
            }
        }
        ids.map(|ids| self.display_names(ids))
    }

    /// The display names of `user_ids`, sorted.
    fn display_names<'a>(&self, user_ids: impl IntoIterator<Item = &'a String>) -> Vec<String> {
        let mut names: Vec<String> = user_ids
            .into_iter()
            .map(|id| {
                self.voice_participants
                    .iter()
                    .find(|p| &p.user_id == id)
                    .map(|p| p.display_name.clone())
                    .or_else(|| {
                        self.users
                            .iter()
                            .find(|u| &u.id == id)
                            .map(|u| u.display_name.clone())
                    })
                    .unwrap_or_else(|| id.clone())
            })
            .collect();
        names.sort_by_key(|name| name.to_lowercase());
        names
    }

    /// Resets all per-voice-channel video state (on join and leave).
    fn reset_video(&mut self) {
        self.video_streams.clear();
        self.watched_streams.clear();
        self.stream_viewers.clear();
        self.screen_share = LocalVideoState::Idle;
        self.webcam = LocalVideoState::Idle;
        self.share_dialog = None;
    }

    /// Drops what ended with the connection: the call's participants and streams (the channel
    /// stays, to be rejoined), uploads, saves and open dialogs. Messages stay readable.
    fn connection_lost(&mut self) {
        self.reconnect_attempt = Some(0);
        self.assigned_track_id = None;
        self.voice_participants.clear();
        self.active_speakers.clear();
        self.reset_video();
        self.uploads = PendingUploads::default();
        self.saves.clear();
        self.channel_dialog = None;
        self.channel_drag = None;
        self.voice_user_drag = None;
        self.share_dialog = None;
        self.confirm_leave = false;
        self.server_menu_open = false;
        self.participant_menu = None;
    }

    /// Drops what only the viewed server keeps, as this one goes to the background: the core
    /// stops its uploads, image loads and saves, and its chat is reloaded when we come back.
    fn set_aside(&mut self) {
        self.chat.forget_messages();
        self.uploads = PendingUploads::default();
        self.images = ImageCache::default();
        self.saves.clear();
        self.image_viewer = None;
        self.channel_dialog = None;
        self.channel_drag = None;
        self.voice_user_drag = None;
        self.share_dialog = None;
        self.confirm_leave = false;
        self.server_menu_open = false;
        self.participant_menu = None;
        self.profile = None;
        self.files_hovering = false;
    }
}

/// Which video track is currently fullscreen, and which window is hosting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FullscreenState {
    track_id: u32,
    window: window::Id,
}

struct EntmootApp {
    main_window: window::Id,
    /// Separate popout window hosting the multi-tile video stage, if open.
    popout_window: Option<window::Id>,
    /// Whether the popout window is pinned always-on-top.
    popout_on_top: bool,
    /// Cached Entmoot app icon handle for in-app branding headers.
    brand_icon: Option<iced::widget::image::Handle>,
    cmd_tx: Option<mpsc::UnboundedSender<ClientCommand>>,
    display_name_input: String,
    /// Our avatar, as set on every server.
    own_avatar: Option<iced::widget::image::Handle>,
    invite_uri_input: String,
    public_key_short: String,
    saved_servers: Vec<SavedServer>,
    /// The saved server whose removal the open dialog asks to confirm.
    confirm_remove_saved: Option<SavedServer>,
    connecting_target: Option<String>,
    connected: Option<ConnectedServerState>,
    /// The server of a voice call that continues while `connected` is another server, as it
    /// was when we left it.
    background: Option<ConnectedServerState>,
    show_join_panel: bool,
    /// The settings page shown in place of the main stage, if any.
    settings_page: Option<SettingsPage>,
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
    capture_targets: Vec<CaptureTargetInfo>,
    /// Preview thumbnails for the open Share Screen picker, keyed by target ID.
    capture_thumbnails: HashMap<String, iced::widget::image::Handle>,
    app_audio_sources: Vec<AudioAppSource>,
    capture_device_id: Option<String>,
    playback_device_id: Option<String>,
    webcam_device_id: Option<String>,
    /// Whether local notification sounds play for voice and chat events.
    sounds_enabled: bool,
    /// Linear notification sound volume (`0.0..=1.0`).
    sound_volume: f32,
    /// Resolution, framerate and bitrate for screen shares.
    screen_quality: StreamQuality,
    /// Resolution, framerate and bitrate for the camera.
    webcam_quality: StreamQuality,
    /// Whether the sharing line, the stream list and video tiles show stream details.
    show_stream_info: bool,
    /// Whether the voice stage shows audio diagnostics (packet counts, xruns, RTT, jitter).
    show_audio_info: bool,
    /// What the core knows about app updates.
    update_status: UpdateStatus,
    /// The user put off the update banner ("Later"), until there is news about another update.
    update_banner_dismissed: bool,
    /// Look for a new release at startup and every 12 hours.
    check_for_updates: bool,
    /// Whether the next screen share can skip the OS source picker (see
    /// [`ClientUpdate::ScreenShareSourceRemembered`]).
    screen_source_remembered: bool,
    mic_test_running: bool,
    mic_test_snapshot: MicTestSnapshot,
    track_volumes: HashMap<u32, f32>,
    track_mutes: HashMap<u32, bool>,
    /// Voice track ID of the participant card currently hovered, to reveal its volume controls.
    hovered_participant: Option<u32>,
    /// Voice track ID whose volume slider is currently being dragged, keeping it mounted even
    /// if the pointer drifts outside the card.
    dragging_volume_track: Option<u32>,
    telemetry: VoiceTelemetrySnapshot,
    video_telemetry: VideoTelemetrySnapshot,
    /// Per-second rates of the voice and video telemetry counters.
    rates: RateMeter,
    error_banner: Option<String>,
    status_toast: Option<StatusToast>,
    /// Multi-tile video stage layout (grid, spotlight, filmstrip).
    video_stage: VideoStageState,
    /// Video tile shown fullscreen in place of its host window's UI.
    fullscreen: Option<FullscreenState>,
    /// Our windows that have focus (at most one, unless focus events arrive out of order).
    focused_windows: HashSet<window::Id>,
    /// Waiting for the core actor to close its QUIC sessions before calling `iced::exit()`.
    shutting_down: bool,
}

impl EntmootApp {
    fn boot() -> (Self, Task<Message>) {
        let (main_window, open_main) = window::open(window::Settings {
            size: MAIN_WINDOW_SIZE,
            position: window::Position::Centered,
            icon: icon::window_icon(),
            platform_specific: window_platform_settings(),
            ..window::Settings::default()
        });
        (
            Self {
                main_window,
                popout_window: None,
                popout_on_top: false,
                brand_icon: icon::brand_handle(),
                cmd_tx: None,
                display_name_input: String::new(),
                own_avatar: None,
                invite_uri_input: String::new(),
                public_key_short: String::from("loading…"),
                saved_servers: Vec::new(),
                confirm_remove_saved: None,
                connecting_target: None,
                connected: None,
                background: None,
                show_join_panel: true,
                settings_page: None,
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
                capture_targets: Vec::new(),
                capture_thumbnails: HashMap::new(),
                app_audio_sources: Vec::new(),
                capture_device_id: None,
                playback_device_id: None,
                webcam_device_id: None,
                sounds_enabled: true,
                sound_volume: 0.75,
                screen_quality: StreamQuality::SCREEN_DEFAULT,
                webcam_quality: StreamQuality::WEBCAM_DEFAULT,
                show_stream_info: false,
                show_audio_info: false,
                update_status: UpdateStatus::Unknown,
                update_banner_dismissed: false,
                check_for_updates: true,
                screen_source_remembered: false,
                mic_test_running: false,
                mic_test_snapshot: MicTestSnapshot::default(),
                track_volumes: HashMap::new(),
                track_mutes: HashMap::new(),
                hovered_participant: None,
                dragging_volume_track: None,
                telemetry: VoiceTelemetrySnapshot::default(),
                video_telemetry: VideoTelemetrySnapshot::default(),
                rates: RateMeter::default(),
                error_banner: None,
                status_toast: None,
                video_stage: VideoStageState::default(),
                fullscreen: None,
                focused_windows: HashSet::from([main_window]),
                shutting_down: false,
            },
            open_main.discard(),
        )
    }

    fn title(&self, window_id: window::Id) -> String {
        if self.popout_window == Some(window_id) {
            return self.popout_window_title();
        }
        match &self.connected {
            Some(s) => format!("Entmoot — {}", s.server_name),
            None => "Entmoot".to_string(),
        }
    }

    fn popout_window_title(&self) -> String {
        let Some(conn) = self.voice_server() else {
            return "Entmoot — Video".to_string();
        };
        let channel = conn
            .active_voice_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str());
        if let Some(fs) = self.fullscreen
            && self.popout_window == Some(fs.window)
            && let Some(owner) = self.track_owner_label(conn, fs.track_id)
        {
            return format!("Entmoot — {owner}");
        }
        let count = self.active_video_tracks().len();
        match (channel, count) {
            (Some(ch), 1) => {
                let owner = self
                    .active_video_tracks()
                    .first()
                    .and_then(|(id, _)| self.track_owner_label(conn, *id));
                match owner {
                    Some(name) => format!("Entmoot — {name} ({ch})"),
                    None => format!("Entmoot Video — {ch}"),
                }
            }
            (Some(ch), n) if n > 1 => format!("Entmoot Video — {ch} ({n} streams)"),
            (Some(ch), _) => format!("Entmoot Video — {ch}"),
            (None, _) => "Entmoot — Video".to_string(),
        }
    }

    fn subscription(&self) -> Subscription<Message> {
        if self.shutting_down {
            return Subscription::run(client_actor_stream);
        }
        let mut subs = vec![
            Subscription::run(client_actor_stream),
            window::close_events().map(Message::WindowClosed),
        ];
        // Push-to-Talk and Esc (to leave a fullscreen stream, close a dialog or the settings, or
        // cancel a channel drag) need key events.
        let dialog_open = self.connected.as_ref().is_some_and(|c| {
            c.channel_dialog.is_some()
                || c.channel_drag.is_some()
                || c.voice_user_drag.is_some()
                || c.share_dialog.is_some()
                || c.confirm_leave
                || c.server_menu_open
                || c.participant_menu.is_some()
                || c.profile.is_some()
        });
        if self.input_mode == SavedInputMode::PushToTalk
            || self.fullscreen.is_some()
            || dialog_open
            || self.settings_page.is_some()
        {
            subs.push(keyboard::listen().map(Message::KeyboardEvent));
        }
        if self.connected.is_some() {
            subs.push(event::listen_with(connected_window_event));
        }
        // Ticks hide the status toast after a while: slowly until it fades, then every frame.
        if let Some(toast) = &self.status_toast {
            let tick = if toast.opacity(Instant::now()) < 1.0 {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(250)
            };
            subs.push(iced::time::every(tick).map(Message::ToastTick));
        }
        // Animations pause while no window of ours has focus.
        if !self.focused_windows.is_empty()
            && let Some(tick) = self
                .connected
                .as_ref()
                .and_then(|conn| conn.images.tick_interval())
        {
            subs.push(iced::time::every(tick).map(Message::AnimationTick));
        }
        Subscription::batch(subs)
    }

    /// Shows `text` under the header until it fades out.
    fn show_toast(&mut self, text: impl Into<String>) {
        self.status_toast = Some(StatusToast {
            text: text.into(),
            shown_at: Instant::now(),
        });
    }

    fn send_cmd(&self, cmd: ClientCommand) {
        if let Some(tx) = &self.cmd_tx
            && tx.send(cmd).is_err()
        {
            tracing::warn!("client actor channel closed; command undelivered");
        }
    }

    /// The saved resolution, framerate and bitrate for screen shares or the camera.
    fn stream_quality(&self, kind: VideoStreamKind) -> StreamQuality {
        match kind {
            VideoStreamKind::VideoStreamScreen => self.screen_quality,
            VideoStreamKind::VideoStreamWebcam => self.webcam_quality,
        }
    }

    fn stream_quality_mut(&mut self, kind: VideoStreamKind) -> &mut StreamQuality {
        match kind {
            VideoStreamKind::VideoStreamScreen => &mut self.screen_quality,
            VideoStreamKind::VideoStreamWebcam => &mut self.webcam_quality,
        }
    }

    /// Whether `srv` is the viewed server or the background voice call's.
    fn is_connected_to(&self, srv: &SavedServer) -> bool {
        [&self.connected, &self.background]
            .into_iter()
            .flatten()
            .any(|c| c.host == srv.host && c.port == srv.port)
    }

    /// The server voice and video updates are about: the background server while there is
    /// one, or else the viewed one.
    fn voice_server(&self) -> Option<&ConnectedServerState> {
        self.background.as_ref().or(self.connected.as_ref())
    }

    /// The server voice and video updates are about: the background server while there is
    /// one, or else the viewed one.
    fn voice_server_mut(&mut self) -> Option<&mut ConnectedServerState> {
        self.background.as_mut().or(self.connected.as_mut())
    }

    /// Shows the settings at `page`, refreshing the devices it lists.
    fn show_settings_page(&mut self, page: SettingsPage) {
        if self.settings_page == Some(page) {
            return;
        }
        self.settings_page = Some(page);
        match page {
            SettingsPage::Audio => self.send_cmd(ClientCommand::RefreshDevices),
            SettingsPage::Video => self.send_cmd(ClientCommand::RefreshVideoSources),
            SettingsPage::Profile | SettingsPage::Notifications | SettingsPage::Updates => {}
        }
    }

    /// Closes the settings, back to the channel (or join panel) they covered.
    fn close_settings(&mut self) {
        self.settings_page = None;
        self.mark_visible_channel_read();
    }

    fn visible_text_channel_id(&self) -> Option<String> {
        if self.show_join_panel || self.settings_page.is_some() {
            return None;
        }
        let conn = self.connected.as_ref()?;
        if conn.active_stage != ActiveStage::TextChat {
            return None;
        }
        conn.selected_text_channel.clone()
    }

    fn update(&mut self, message: Message) -> Task<Message> {
        let mut tasks = vec![self.handle_message(message)];
        let active_tracks = self.active_video_tracks();
        self.video_stage.reconcile(&active_tracks);

        // The stream can end, or the connection drop, while it is fullscreen.
        if let Some(fs) = self.fullscreen
            && !active_tracks.iter().any(|(id, _)| *id == fs.track_id)
        {
            tasks.push(self.exit_stream_fullscreen());
        }
        // Close an empty popout automatically when all video tiles end or voice is left.
        if self.popout_window.is_some() && active_tracks.is_empty() {
            tasks.push(self.close_popout_window());
        }
        Task::batch(tasks)
    }

    /// Ordered `(track_id, kind)` list of every active video tile: watched remote streams first,
    /// then live local screen share and webcam previews.
    fn active_video_tracks(&self) -> Vec<(u32, VideoStreamKind)> {
        let Some(conn) = self.voice_server() else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(conn.watched_streams.len() + 2);
        for (track_id, _) in &conn.watched_streams {
            let kind = conn
                .video_streams
                .iter()
                .find(|s| s.video_track_id == *track_id)
                .map_or(VideoStreamKind::VideoStreamScreen, VideoStreamInfo::kind);
            out.push((*track_id, kind));
        }
        if let LocalVideoState::Live {
            info,
            hidden: false,
            ..
        } = &conn.screen_share
        {
            out.push((info.video_track_id, VideoStreamKind::VideoStreamScreen));
        }
        if let LocalVideoState::Live {
            info,
            hidden: false,
            ..
        } = &conn.webcam
        {
            out.push((info.video_track_id, VideoStreamKind::VideoStreamWebcam));
        }
        out
    }

    /// Returns the frame slot for any active video tile (`watched_streams` or local preview).
    fn find_video_slot(&self, track_id: u32) -> Option<VideoFrameSlot> {
        let conn = self.voice_server()?;
        if let Some((_, slot)) = conn.watched_streams.iter().find(|(id, _)| *id == track_id) {
            return Some(slot.clone());
        }
        for state in [&conn.screen_share, &conn.webcam] {
            if let LocalVideoState::Live {
                info,
                preview,
                hidden: false,
                ..
            } = state
                && info.video_track_id == track_id
            {
                return Some(preview.clone());
            }
        }
        None
    }

    /// Human-readable owner name for an active video track (watched or local).
    fn track_owner_label(&self, conn: &ConnectedServerState, track_id: u32) -> Option<String> {
        if let Some(info) = conn
            .video_streams
            .iter()
            .find(|s| s.video_track_id == track_id)
        {
            if info.owner_user_id == conn.self_user.id {
                return Some(format!("{} (You)", info.owner_display_name));
            }
            return Some(info.owner_display_name.clone());
        }
        for state in [&conn.screen_share, &conn.webcam] {
            if let LocalVideoState::Live { info, .. } = state
                && info.video_track_id == track_id
            {
                return Some(format!("{} (You)", conn.self_user.display_name));
            }
        }
        None
    }

    /// Leaves stream fullscreen and restores whichever window entered it.
    fn exit_stream_fullscreen(&mut self) -> Task<Message> {
        let Some(fs) = self.fullscreen.take() else {
            return Task::none();
        };
        tracing::debug!(track_id = fs.track_id, "stream left fullscreen");
        window::set_mode(fs.window, window::Mode::Windowed)
    }

    /// Opens the video popout window (or focuses it if already open).
    fn open_popout_window(&mut self) -> Task<Message> {
        if let Some(id) = self.popout_window {
            return window::gain_focus(id);
        }
        if self.active_video_tracks().is_empty() {
            return Task::none();
        }
        let exit_main_fs = if self
            .fullscreen
            .is_some_and(|fs| fs.window == self.main_window)
        {
            self.exit_stream_fullscreen()
        } else {
            Task::none()
        };
        let (id, open_task) = window::open(window::Settings {
            size: POPOUT_WINDOW_SIZE,
            min_size: Some(POPOUT_MIN_SIZE),
            resizable: true,
            icon: icon::window_icon(),
            platform_specific: window_platform_settings(),
            ..window::Settings::default()
        });
        self.popout_window = Some(id);
        self.popout_on_top = false;
        tracing::info!("video popout window opened");
        Task::batch([exit_main_fs, open_task.discard()])
    }

    /// Closes the video popout window and returns video tiles to the main window.
    fn close_popout_window(&mut self) -> Task<Message> {
        let Some(id) = self.popout_window.take() else {
            return Task::none();
        };
        self.popout_on_top = false;
        if self.fullscreen.is_some_and(|fs| fs.window == id) {
            self.fullscreen = None;
        }
        tracing::info!("video popout window closed");
        window::close(id)
    }

    /// Begins graceful shutdown: closes any popout window, drops the core actor's command
    /// channel so it immediately sends QUIC `CONNECTION_CLOSE` and leaves voice, and waits for
    /// [`Message::ActorStopped`] (bounded by [`SHUTDOWN_TIMEOUT`]) before exiting.
    fn begin_shutdown(&mut self) -> Task<Message> {
        let mut tasks = Vec::new();
        if let Some(popout) = self.popout_window.take() {
            tasks.push(window::close(popout));
        }
        if self.shutting_down {
            return Task::batch(tasks);
        }
        self.shutting_down = true;
        if self.cmd_tx.take().is_none() {
            return iced::exit();
        }
        tasks.push(
            Task::future(async { tokio::time::sleep(SHUTDOWN_TIMEOUT).await })
                .map(|()| Message::ShutdownTimedOut),
        );
        Task::batch(tasks)
    }

    fn handle_message(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::ActorReady(tx) => {
                if self.shutting_down {
                    drop(tx);
                } else {
                    self.cmd_tx = Some(tx);
                }
            }
            Message::ActorStopped => {
                if self.shutting_down {
                    tracing::info!("client actor stopped; exiting");
                    return iced::exit();
                }
            }
            Message::ShutdownTimedOut => {
                if self.shutting_down {
                    tracing::warn!("shutdown timed out waiting for client actor; forcing exit");
                    return iced::exit();
                }
            }
            Message::CoreUpdate(update) => {
                if self.shutting_down {
                    return Task::none();
                }
                return self.apply_core_update(*update);
            }
            Message::KeyboardEvent(ev) => {
                if self.fullscreen.is_some()
                    && matches!(
                        &ev,
                        keyboard::Event::KeyPressed {
                            key: Key::Named(keyboard::key::Named::Escape),
                            ..
                        }
                    )
                {
                    return self.exit_stream_fullscreen();
                }
                if matches!(
                    &ev,
                    keyboard::Event::KeyPressed {
                        key: Key::Named(keyboard::key::Named::Escape),
                        ..
                    }
                ) && (self.confirm_remove_saved.take().is_some()
                    || self.connected.as_mut().is_some_and(|conn| {
                        let closed_share = conn.share_dialog.take().is_some();
                        if closed_share {
                            self.capture_thumbnails.clear();
                        }
                        conn.participant_menu.take().is_some()
                            || conn.profile.take().is_some()
                            || conn.channel_dialog.take().is_some()
                            || conn.channel_drag.take().is_some()
                            || conn.voice_user_drag.take().is_some()
                            || closed_share
                            || std::mem::take(&mut conn.confirm_leave)
                            || std::mem::take(&mut conn.server_menu_open)
                    }))
                {
                    return Task::none();
                }
                if self.settings_page.is_some()
                    && matches!(
                        &ev,
                        keyboard::Event::KeyPressed {
                            key: Key::Named(keyboard::key::Named::Escape),
                            ..
                        }
                    )
                {
                    self.close_settings();
                    return Task::none();
                }
                if self.input_mode == SavedInputMode::PushToTalk {
                    self.handle_keyboard_ptt(ev);
                }
            }
            Message::WindowClosed(id) => {
                self.focused_windows.remove(&id);
                if id == self.main_window {
                    tracing::info!("main window closed; shutting down");
                    return self.begin_shutdown();
                }
                if self.popout_window == Some(id) {
                    self.popout_window = None;
                    self.popout_on_top = false;
                    if self.fullscreen.is_some_and(|fs| fs.window == id) {
                        self.fullscreen = None;
                    }
                    tracing::info!("video popout window closed by user");
                }
            }
            Message::ShowJoinView => {
                self.show_join_panel = true;
                self.settings_page = None;
            }
            Message::ToggleSettings(page) => {
                if self.settings_page == Some(page) {
                    self.close_settings();
                } else {
                    self.show_settings_page(page);
                }
            }
            Message::ShowSettingsPage(page) => self.show_settings_page(page),
            Message::CloseSettings => self.close_settings(),
            Message::DisplayNameChanged(v) => {
                self.display_name_input = v;
            }
            Message::PickAvatar => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose your avatar")
                        .add_filter("Images", &["png", "jpg", "jpeg", "gif", "webp"])
                        .pick_file(),
                    |file| Message::AvatarPicked(file.map(|f| f.path().to_path_buf())),
                );
            }
            Message::AvatarPicked(path) => {
                if let Some(path) = path {
                    self.send_cmd(ClientCommand::SetAvatar { path: Some(path) });
                }
            }
            Message::RemoveAvatar => self.send_cmd(ClientCommand::SetAvatar { path: None }),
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
                self.settings_page = None;
                let Some(srv) = self.saved_servers.get(idx) else {
                    return Task::none();
                };
                if self
                    .connected
                    .as_ref()
                    .is_some_and(|c| c.host == srv.host && c.port == srv.port)
                {
                    self.show_join_panel = false;
                    self.mark_visible_channel_read();
                } else {
                    self.send_cmd(ClientCommand::Connect {
                        uri: srv.to_reconnect_uri(),
                        display_name: self.display_name_input.clone(),
                    });
                }
            }
            Message::DisconnectPressed => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                }
                self.send_cmd(ClientCommand::Disconnect);
            }
            Message::RetryReconnect => {
                // Connecting to a server the core is reconnecting to retries at once.
                if let Some(conn) = self
                    .connected
                    .as_ref()
                    .filter(|c| c.reconnect_attempt.is_some())
                    && let Some(srv) = self
                        .saved_servers
                        .iter()
                        .find(|s| s.host == conn.host && s.port == conn.port)
                {
                    self.send_cmd(ClientCommand::Connect {
                        uri: srv.to_reconnect_uri(),
                        display_name: self.display_name_input.clone(),
                    });
                }
            }
            Message::ShowServerMenu(open) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = open;
                }
            }
            Message::ShowLeaveServer(open) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                    conn.confirm_leave = open;
                }
            }
            Message::OpenParticipantMenu(menu) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = Some(menu);
                }
            }
            Message::CloseParticipantMenu => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = None;
                }
            }
            Message::ShowProfile(user_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = None;
                    conn.profile = user_id;
                }
            }
            Message::KickFromVoice(user_id) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.participant_menu = None;
                    conn.profile = None;
                    if conn.can_kick_from_voice(&user_id) {
                        self.send_cmd(ClientCommand::KickFromVoice { user_id });
                    }
                }
            }
            Message::ConfirmLeaveServer => {
                if let Some(conn) = self.connected.as_mut()
                    && std::mem::take(&mut conn.confirm_leave)
                    && !conn.is_last_owner()
                {
                    self.send_cmd(ClientCommand::LeaveServer);
                }
            }
            Message::ShowRemoveSavedServer(idx) => {
                self.confirm_remove_saved = self
                    .saved_servers
                    .get(idx)
                    .filter(|srv| !self.is_connected_to(srv))
                    .cloned();
            }
            Message::CancelRemoveSavedServer => {
                self.confirm_remove_saved = None;
            }
            Message::ConfirmRemoveSavedServer => {
                if let Some(srv) = self.confirm_remove_saved.take() {
                    self.send_cmd(ClientCommand::RemoveSavedServer {
                        host: srv.host,
                        port: srv.port,
                    });
                }
            }
            Message::SelectTextChannel(id) => {
                self.show_join_panel = false;
                self.settings_page = None;
                let mut should_load = false;
                let mut mark_read = None;
                let mut should_snap = false;
                if let Some(conn) = self.connected.as_mut() {
                    conn.selected_text_channel = Some(id.clone());
                    conn.active_stage = ActiveStage::TextChat;
                    conn.mention_picker = MentionPicker::default();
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
                self.sync_images();
                if should_snap {
                    return operation::snap_to_end(CHAT_TIMELINE_ID);
                }
            }
            Message::ShowVoiceStage => {
                if let Some(conn) = self.background.as_mut() {
                    // Back to the call's server, on its stage.
                    conn.active_stage = ActiveStage::VoiceStage;
                    let (host, port) = (conn.host.clone(), conn.port);
                    if let Some(idx) = self
                        .saved_servers
                        .iter()
                        .position(|s| s.host == host && s.port == port)
                    {
                        return self.handle_message(Message::ConnectSavedServer(idx));
                    }
                } else if let Some(conn) = self.connected.as_mut()
                    && conn.active_voice_channel.is_some()
                {
                    conn.active_stage = ActiveStage::VoiceStage;
                    self.show_join_panel = false;
                    self.settings_page = None;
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
                    conn.mention_picker = MentionPicker::default();
                }
            }
            Message::ChatDraftPasted(value) => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(channel_id) = conn.selected_text_channel.clone()
                {
                    conn.mention_picker = MentionPicker::default();
                    conn.composer_paste = Some(ComposerPaste {
                        channel_id: channel_id.clone(),
                        before: conn.chat.draft(&channel_id).to_string(),
                        after: value.clone(),
                    });
                    conn.chat.set_draft(&channel_id, value);
                    self.send_cmd(ClientCommand::AttachClipboard { channel_id });
                }
            }
            Message::SendChat => {
                // Enter picks the highlighted mention suggestion while they show.
                if self
                    .connected
                    .as_mut()
                    .is_some_and(ConnectedServerState::accept_mention)
                {
                    return operation::focus(COMPOSER_INPUT_ID);
                }
                if let Some(channel_id) = self
                    .connected
                    .as_ref()
                    .and_then(|conn| conn.selected_text_channel.clone())
                {
                    self.send_chat(channel_id);
                }
            }
            Message::PickMention(user_id) => {
                if self
                    .connected
                    .as_mut()
                    .is_some_and(|conn| conn.pick_mention(&user_id))
                {
                    return operation::focus(COMPOSER_INPUT_ID);
                }
            }
            Message::MentionKey(key) => {
                let Some(conn) = self.connected.as_mut() else {
                    return Task::none();
                };
                let Some(count) = conn.mention_suggestions().map(|(_, found)| found.len()) else {
                    return Task::none();
                };
                let selected = conn.mention_picker.selected.min(count - 1);
                match key {
                    MentionKey::Previous => {
                        conn.mention_picker.selected = (selected + count - 1) % count;
                    }
                    MentionKey::Next => conn.mention_picker.selected = (selected + 1) % count,
                    MentionKey::Accept => {
                        if conn.accept_mention() {
                            return operation::focus(COMPOSER_INPUT_ID);
                        }
                    }
                }
            }
            Message::EscapePressed => {
                if let Some(conn) = self.connected.as_mut() {
                    if conn.image_viewer.take().is_some() {
                        self.sync_images();
                    } else {
                        conn.mention_picker.dismissed = true;
                    }
                }
            }
            Message::PickFiles => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Attach files")
                        .pick_files(),
                    |files| {
                        Message::AttachFiles(
                            files
                                .unwrap_or_default()
                                .iter()
                                .map(|f| f.path().to_path_buf())
                                .collect(),
                        )
                    },
                );
            }
            Message::AttachFiles(paths) => self.attach_files(paths),
            Message::PasteShortcut => {
                let Some(conn) = self.connected.as_mut() else {
                    return Task::none();
                };
                // This paste put no text in the composer, so nothing is undone if it holds files.
                conn.composer_paste = None;
                if conn.chat.editing.is_none()
                    && let Some(channel_id) = self.visible_text_channel_id()
                {
                    self.send_cmd(ClientCommand::AttachClipboard { channel_id });
                }
            }
            Message::RemoveUpload(upload_id) => {
                let removed = self
                    .connected
                    .as_mut()
                    .and_then(|c| c.uploads.remove(upload_id));
                if removed
                    .is_some_and(|u| matches!(u.state, attachments::UploadState::Uploading { .. }))
                {
                    self.send_cmd(ClientCommand::CancelUpload { upload_id });
                    self.send_after_uploads();
                }
            }
            Message::FilesHovered(window_id) => {
                if window_id == self.main_window
                    && let Some(conn) = self.connected.as_mut()
                {
                    conn.files_hovering = true;
                }
            }
            Message::FilesHoveredLeft => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.files_hovering = false;
                }
            }
            Message::FileDropped(window_id, path) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.files_hovering = false;
                }
                if window_id == self.main_window {
                    self.attach_files(vec![path]);
                }
            }
            Message::OpenImageViewer(attachment) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.image_viewer = Some(*attachment);
                }
                self.sync_images();
            }
            Message::CloseImageViewer => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.image_viewer.take().is_some()
                {
                    self.sync_images();
                }
            }
            Message::ToastTick(now) => {
                if self
                    .status_toast
                    .as_ref()
                    .is_some_and(|toast| toast.opacity(now) <= 0.0)
                {
                    self.status_toast = None;
                }
            }
            Message::AnimationTick(now) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.animation_now = now;
                }
            }
            Message::WindowFocusChanged(window_id, true) => {
                self.focused_windows.insert(window_id);
            }
            Message::WindowFocusChanged(window_id, false) => {
                self.focused_windows.remove(&window_id);
            }
            Message::SaveAttachment(attachment) => {
                return Task::perform(
                    rfd::AsyncFileDialog::new()
                        .set_title("Save file")
                        .set_file_name(&attachment.filename)
                        .save_file(),
                    move |file| {
                        Message::SaveTargetChosen(
                            attachment.clone(),
                            file.map(|f| f.path().to_path_buf()),
                        )
                    },
                );
            }
            Message::SaveTargetChosen(attachment, Some(dest)) => {
                let Ok(hash) = BlobHash::parse(&attachment.blob_hash) else {
                    tracing::debug!(hash = %attachment.blob_hash, "attachment has a malformed hash");
                    return Task::none();
                };
                if let Some(conn) = self.connected.as_mut() {
                    conn.saves.insert(
                        attachment.id.clone(),
                        SaveState::Saving { received_bytes: 0 },
                    );
                }
                self.send_cmd(ClientCommand::SaveAttachment {
                    attachment_id: attachment.id,
                    hash,
                    dest,
                });
            }
            Message::SaveTargetChosen(_, None) => {}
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
                    let (draft, mention_picks) = mentions::to_editable(&content, &conn.users);
                    conn.chat.editing = Some(EditTarget {
                        message_id,
                        draft,
                        mention_picks,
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
                    let trimmed = edit.draft.trim();
                    if trimmed.is_empty() {
                        return None;
                    }
                    let content = mentions::encode(trimmed, &conn.users, &edit.mention_picks);
                    let message_id = edit.message_id.clone();
                    conn.chat.editing = None;
                    Some((message_id, content))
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
            Message::MarkdownParsed(parsed) => {
                let visible = self.visible_text_channel_id();
                let channel_id = parsed.job.channel_id.clone();
                let newest = self
                    .connected
                    .as_mut()
                    .is_some_and(|conn| conn.chat.apply_parsed_markdown(*parsed));
                // The newest message's height changed after its arrival snapped to it.
                if newest && visible.as_deref() == Some(channel_id.as_str()) {
                    return operation::snap_to_end(CHAT_TIMELINE_ID);
                }
            }
            // Mentions are drawn as pills, not links, except in headings.
            Message::MarkdownLinkClicked(uri) if uri.starts_with(mentions::LINK_SCHEME) => {}
            Message::MarkdownLinkClicked(uri) => {
                self.show_toast(format!("Copied link: {uri}"));
                return clipboard::write(uri);
            }
            Message::JoinVoiceChannel(channel_id) => {
                self.error_banner = None;
                self.show_join_panel = false;
                self.settings_page = None;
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
            Message::OpenShareDialog { new_source } => {
                let opened = self.connected.as_mut().is_some_and(|conn| {
                    let can_open = conn.active_voice_channel.is_some()
                        && matches!(conn.screen_share, LocalVideoState::Idle);
                    if can_open {
                        conn.share_dialog = Some(ShareDialog::open(
                            &self.capture_targets,
                            &self.app_audio_sources,
                            new_source,
                        ));
                    }
                    can_open
                });
                if opened {
                    self.capture_thumbnails.clear();
                    self.send_cmd(ClientCommand::RefreshShareSources);
                }
            }
            Message::ShareDialog(msg) => match msg {
                ShareDialogMsg::Refresh => {
                    self.send_cmd(ClientCommand::RefreshShareSources);
                }
                ShareDialogMsg::Close => {
                    if let Some(conn) = self.connected.as_mut() {
                        conn.share_dialog = None;
                    }
                    self.capture_thumbnails.clear();
                }
                ShareDialogMsg::Tab(tab) => {
                    if let Some(conn) = self.connected.as_mut()
                        && let Some(dialog) = conn.share_dialog.as_mut()
                    {
                        dialog.set_tab(tab, &self.capture_targets, &self.app_audio_sources);
                    }
                }
                ShareDialogMsg::SelectTarget(id) => {
                    if let Some(conn) = self.connected.as_mut()
                        && let Some(dialog) = conn.share_dialog.as_mut()
                    {
                        dialog.select_target(id, &self.capture_targets, &self.app_audio_sources);
                    }
                }
                ShareDialogMsg::SelectAudio(opt) => {
                    if let Some(conn) = self.connected.as_mut()
                        && let Some(dialog) = conn.share_dialog.as_mut()
                    {
                        dialog.select_audio(opt.id);
                    }
                }
                ShareDialogMsg::ToggleCursor => {
                    if let Some(conn) = self.connected.as_mut()
                        && let Some(dialog) = conn.share_dialog.as_mut()
                    {
                        dialog.include_cursor = !dialog.include_cursor;
                    }
                }
                ShareDialogMsg::ToggleChooseNewSource => {
                    if let Some(conn) = self.connected.as_mut()
                        && let Some(dialog) = conn.share_dialog.as_mut()
                    {
                        dialog.choose_new_source = !dialog.choose_new_source;
                    }
                }
                ShareDialogMsg::Start => {
                    let config = self.connected.as_mut().and_then(|conn| {
                        let ready = conn.active_voice_channel.is_some()
                            && matches!(conn.screen_share, LocalVideoState::Idle)
                            && conn
                                .share_dialog
                                .as_ref()
                                .is_some_and(|d| d.can_start(&self.capture_targets));
                        if !ready {
                            return None;
                        }
                        let dialog = conn.share_dialog.take()?;
                        conn.screen_share = LocalVideoState::Starting;
                        Some(dialog.build_config(self.screen_quality))
                    });
                    if let Some(cfg) = config {
                        self.capture_thumbnails.clear();
                        self.send_cmd(ClientCommand::StartScreenShare(cfg));
                    }
                }
            },
            Message::StopScreenShare => {
                self.send_cmd(ClientCommand::StopScreenShare);
            }
            Message::StartWebcam => {
                let start = self.voice_server_mut().is_some_and(|conn| {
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
                        ..WebcamShareConfig::with_quality(self.webcam_quality)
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
            Message::SetOwnStreamHidden { track_id, hidden } => {
                if let Some(conn) = self.voice_server_mut()
                    && conn.set_local_video_hidden(track_id, hidden)
                {
                    tracing::debug!(track_id, hidden, "own stream preview visibility changed");
                }
            }
            Message::SetVideoLayout(layout) => {
                let tracks = self.active_video_tracks();
                self.video_stage.set_layout(layout, &tracks);
                tracing::debug!(?layout, "video stage layout changed");
            }
            Message::SpotlightStream(track_id) => {
                let tracks = self.active_video_tracks();
                if self.video_stage.spotlight(track_id, &tracks) {
                    tracing::debug!(track_id, "video tile spotlighted");
                }
            }
            Message::ToggleFilmstrip => {
                self.video_stage.toggle_filmstrip();
            }
            Message::OpenPopoutWindow => return self.open_popout_window(),
            Message::PopOutStream(track_id) => {
                let tracks = self.active_video_tracks();
                if tracks.len() > 1 {
                    self.video_stage.spotlight(track_id, &tracks);
                }
                return self.open_popout_window();
            }
            Message::ClosePopoutWindow => return self.close_popout_window(),
            Message::FocusPopoutWindow => {
                if let Some(id) = self.popout_window {
                    return window::gain_focus(id);
                }
            }
            Message::TogglePopoutOnTop => {
                if let Some(id) = self.popout_window {
                    self.popout_on_top = !self.popout_on_top;
                    let level = if self.popout_on_top {
                        window::Level::AlwaysOnTop
                    } else {
                        window::Level::Normal
                    };
                    return window::set_level(id, level);
                }
            }
            Message::ToggleStreamFullscreen(track_id) => {
                if self.fullscreen.is_some_and(|fs| fs.track_id == track_id) {
                    return self.exit_stream_fullscreen();
                }
                if self.find_video_slot(track_id).is_some() {
                    let target_window = self.popout_window.unwrap_or(self.main_window);
                    tracing::debug!(track_id, "stream entered fullscreen");
                    let prev = self.fullscreen.replace(FullscreenState {
                        track_id,
                        window: target_window,
                    });
                    match prev {
                        Some(old) if old.window == target_window => {}
                        Some(old) => {
                            return Task::batch([
                                window::set_mode(old.window, window::Mode::Windowed),
                                window::set_mode(target_window, window::Mode::Fullscreen),
                            ]);
                        }
                        None => {
                            return window::set_mode(target_window, window::Mode::Fullscreen);
                        }
                    }
                }
            }
            Message::ExitStreamFullscreen => return self.exit_stream_fullscreen(),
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
            Message::ToggleSoundsEnabled => {
                self.sounds_enabled = !self.sounds_enabled;
                self.send_cmd(ClientCommand::SetSoundsEnabled(self.sounds_enabled));
                if self.sounds_enabled {
                    self.send_cmd(ClientCommand::PreviewSound(SoundEffect::Unmute));
                }
            }
            Message::SoundVolumeDragged(volume) => {
                self.sound_volume = volume.clamp(0.0, 1.0);
            }
            Message::SoundVolumeReleased => {
                self.send_cmd(ClientCommand::SetSoundVolume(self.sound_volume));
                if self.sounds_enabled {
                    self.send_cmd(ClientCommand::PreviewSound(SoundEffect::MessageReceived));
                }
            }
            Message::PreviewSound(effect) => {
                self.send_cmd(ClientCommand::PreviewSound(effect));
            }
            Message::SetStreamQuality(kind, quality) => {
                *self.stream_quality_mut(kind) = quality;
                self.send_cmd(ClientCommand::SetStreamQuality { kind, quality });
            }
            Message::StreamBitrateDragged(kind, kbps) => {
                self.stream_quality_mut(kind).bitrate_kbps = kbps;
            }
            Message::StreamBitrateReleased(kind) => {
                let quality = self.stream_quality(kind);
                self.send_cmd(ClientCommand::SetStreamQuality { kind, quality });
            }
            Message::ToggleStreamInfo => {
                self.show_stream_info = !self.show_stream_info;
                self.send_cmd(ClientCommand::SetShowStreamInfo(self.show_stream_info));
            }
            Message::ToggleAudioInfo => {
                self.show_audio_info = !self.show_audio_info;
                self.send_cmd(ClientCommand::SetShowAudioInfo(self.show_audio_info));
            }
            Message::CheckForUpdates => self.send_cmd(ClientCommand::CheckForUpdates),
            Message::ToggleCheckForUpdates => {
                self.check_for_updates = !self.check_for_updates;
                self.send_cmd(ClientCommand::SetCheckForUpdates(self.check_for_updates));
            }
            Message::InstallUpdate => {
                self.update_banner_dismissed = false;
                self.send_cmd(ClientCommand::InstallUpdate);
            }
            Message::RestartToUpdate => {
                tracing::info!("closing to restart into the updated app");
                RESTART_AFTER_EXIT.store(true, Ordering::Relaxed);
                let close_main = window::close(self.main_window);
                return Task::batch([close_main, self.begin_shutdown()]);
            }
            Message::DismissUpdateBanner => self.update_banner_dismissed = true,
            Message::CopyReleaseLink(url) => {
                self.show_toast("Release link copied to clipboard");
                return clipboard::write(url);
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
                self.dragging_volume_track = Some(track_id);
                self.track_volumes.insert(track_id, volume);
                self.send_cmd(ClientCommand::SetTrackVolume { track_id, volume });
            }
            Message::TrackVolumeReleased(track_id) => {
                if self.dragging_volume_track == Some(track_id) {
                    self.dragging_volume_track = None;
                }
            }
            Message::ParticipantCardEntered(track_id) => {
                self.hovered_participant = Some(track_id);
            }
            Message::ParticipantCardExited(track_id) => {
                if self.hovered_participant == Some(track_id) {
                    self.hovered_participant = None;
                }
            }
            Message::ToggleTrackMute(track_id) => {
                let muted = !self.track_mutes.get(&track_id).copied().unwrap_or(false);
                self.track_mutes.insert(track_id, muted);
                self.send_cmd(ClientCommand::SetTrackMuted { track_id, muted });
            }
            Message::OpenCreateChannel(kind) => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_manage_channels()
                {
                    conn.channel_dialog = Some(ChannelDialog::create(kind));
                    return operation::focus(CHANNEL_NAME_INPUT_ID);
                }
            }
            Message::OpenChannelSettings(channel_id) => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_manage_channels()
                    && let Some(channel) = conn.channels.iter().find(|c| c.id == channel_id)
                {
                    conn.channel_dialog = Some(ChannelDialog::edit(channel));
                    return operation::focus(CHANNEL_NAME_INPUT_ID);
                }
            }
            Message::ChannelDialog(msg) => {
                let Some(conn) = self.connected.as_mut() else {
                    return Task::none();
                };
                let Some(dialog) = conn.channel_dialog.as_mut() else {
                    return Task::none();
                };
                let cmd = match dialog.update(msg) {
                    DialogOutcome::Keep => None,
                    DialogOutcome::Send(cmd) => Some(cmd),
                    DialogOutcome::Close(cmd) => {
                        conn.channel_dialog = None;
                        cmd
                    }
                };
                if let Some(cmd) = cmd {
                    self.send_cmd(cmd);
                }
            }
            Message::ChannelDragStarted(channel_id) => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_manage_channels()
                    && conn.voice_user_drag.is_none()
                {
                    conn.channel_drag = Some(ChannelDrag::new(channel_id));
                }
            }
            Message::ChannelDragOver(channel_id, edge) => {
                if let Some(drag) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.channel_drag.as_mut())
                {
                    drag.over = Some((channel_id, edge));
                }
            }
            Message::ChannelDropped => {
                if let Some(conn) = self.connected.as_mut()
                    && let Some(drag) = conn.channel_drag.take()
                    && let Some(kind) = conn
                        .channels
                        .iter()
                        .find(|c| c.id == drag.channel_id)
                        .map(|c| c.kind)
                    && let Some(position) = drag.new_position(
                        conn.channels
                            .iter()
                            .filter(|c| c.kind == kind)
                            .map(|c| c.id.as_str()),
                    )
                {
                    self.send_cmd(ClientCommand::UpdateChannel {
                        channel_id: drag.channel_id,
                        changes: ChannelChanges {
                            position: Some(position),
                            ..ChannelChanges::default()
                        },
                    });
                }
            }
            Message::VoiceUserDragStarted {
                user_id,
                from_channel_id,
            } => {
                if let Some(conn) = self.connected.as_mut()
                    && conn.can_move_voice_user(&user_id)
                {
                    conn.channel_drag = None;
                    conn.voice_user_drag = Some(VoiceUserDrag {
                        user_id,
                        from_channel_id,
                        over_channel_id: None,
                    });
                }
            }
            Message::VoiceUserDragOver(channel_id) => {
                if let Some(drag) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.voice_user_drag.as_mut())
                {
                    drag.over_channel_id =
                        (channel_id != drag.from_channel_id).then_some(channel_id);
                }
            }
            Message::VoiceUserDragLeave(channel_id) => {
                if let Some(drag) = self
                    .connected
                    .as_mut()
                    .and_then(|conn| conn.voice_user_drag.as_mut())
                    && drag.over_channel_id.as_deref() == Some(channel_id.as_str())
                {
                    drag.over_channel_id = None;
                }
            }
            Message::VoiceUserDropped => {
                let action = self.connected.as_mut().and_then(|conn| {
                    let drag = conn.voice_user_drag.take()?;
                    let target_channel_id = drag.over_channel_id?;
                    if target_channel_id == drag.from_channel_id {
                        return None;
                    }
                    let is_voice = conn.channels.iter().any(|c| {
                        c.id == target_channel_id && c.kind == ChannelKind::ChannelVoice as i32
                    });
                    if !is_voice {
                        return None;
                    }
                    if drag.user_id == conn.self_user.id {
                        Some(ClientCommand::JoinVoice {
                            channel_id: target_channel_id,
                        })
                    } else if conn.can_move_voice_user(&drag.user_id) {
                        Some(ClientCommand::MoveVoiceUser {
                            user_id: drag.user_id,
                            target_channel_id,
                        })
                    } else {
                        None
                    }
                });
                if let Some(cmd) = action {
                    self.send_cmd(cmd);
                }
            }
            Message::CreateInvitePressed => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.server_menu_open = false;
                }
                self.send_cmd(ClientCommand::CreateInvite {
                    role: Role::Member,
                    max_uses: 5,
                    expires_in_secs: 24 * 3600,
                });
            }
            Message::CopyInvitePressed(uri) => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.latest_invite = None;
                }
                self.show_toast("Invite URI copied to clipboard");
                return clipboard::write(uri);
            }
            Message::DismissInvite => {
                if let Some(conn) = self.connected.as_mut() {
                    conn.latest_invite = None;
                }
            }
            Message::DismissError => {
                self.error_banner = None;
            }
        }
        Task::none()
    }

    /// Carries out what a [`ChatStore`] change asks for: persisting the read marker, snapping
    /// the timeline to the bottom and parsing Markdown off the UI thread.
    fn apply_chat_outcome(&mut self, outcome: ChatApplyOutcome) -> Task<Message> {
        self.sync_images();
        // Someone mentioned us while no window of ours has focus: flash the taskbar entry.
        let attention = if outcome.mentioned && self.focused_windows.is_empty() {
            window::request_user_attention(
                self.main_window,
                Some(window::UserAttention::Informational),
            )
        } else {
            Task::none()
        };
        if let Some((channel_id, last_read_message_id)) = outcome.mark_read {
            self.send_cmd(ClientCommand::MarkRead {
                channel_id,
                last_read_message_id,
            });
        }
        let snap = if outcome.snap_to_bottom {
            operation::snap_to_end(CHAT_TIMELINE_ID)
        } else {
            Task::none()
        };
        Task::batch(
            outcome
                .markdown_jobs
                .into_iter()
                .map(parse_markdown)
                .chain([snap, attention]),
        )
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
                self.settings_page = None;
                self.saved_servers = saved_servers;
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
                let previous = self.connected.take();
                if let Some(mut conn) = kept {
                    conn.reconnect_attempt = None;
                    conn.server_name = server_name;
                    conn.fingerprint = server_fingerprint;
                    conn.self_user = self_user;
                    conn.channels = channels;
                    conn.users = users;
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
                        self.send_cmd(ClientCommand::LoadMessages {
                            channel_id,
                            before_message_id: None,
                            limit: MESSAGE_PAGE_LIMIT,
                        });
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
                    server_menu_open: false,
                    participant_menu: None,
                    profile: None,
                    uploads: PendingUploads::default(),
                    images: ImageCache::default(),
                    saves: HashMap::new(),
                    animation_now: Instant::now(),
                    image_viewer: None,
                    files_hovering: false,
                    composer_paste: None,
                    mention_picker: MentionPicker::default(),
                    send_after_uploads: None,
                    reconnect_attempt: None,
                });

                if let Some(channel_id) = initial_load {
                    self.send_cmd(ClientCommand::LoadMessages {
                        channel_id,
                        before_message_id: None,
                        limit: MESSAGE_PAGE_LIMIT,
                    });
                }
            }
            ClientUpdate::ConnectionLost { host, port } => {
                if self
                    .voice_server()
                    .is_some_and(|c| c.host == host && c.port == port)
                {
                    self.track_volumes.clear();
                    self.track_mutes.clear();
                    self.hovered_participant = None;
                    self.dragging_volume_track = None;
                    self.telemetry = VoiceTelemetrySnapshot::default();
                    self.video_telemetry = VideoTelemetrySnapshot::default();
                    self.rates.clear();
                    self.video_stage.reset();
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
            ClientUpdate::Disconnected { reason } => {
                self.connecting_target = None;
                self.connected = None;
                self.capture_thumbnails.clear();
                self.show_join_panel = true;
                // A call on a background server continues.
                if self.background.is_none() {
                    self.track_volumes.clear();
                    self.track_mutes.clear();
                    self.hovered_participant = None;
                    self.dragging_volume_track = None;
                    self.telemetry = VoiceTelemetrySnapshot::default();
                    self.video_telemetry = VideoTelemetrySnapshot::default();
                    self.rates.clear();
                    self.video_stage.reset();
                }
                if let Some(msg) = reason {
                    self.error_banner = Some(msg);
                }
            }
            ClientUpdate::LeftServer {
                server_name,
                saved_servers,
            } => {
                self.saved_servers = saved_servers;
                self.show_toast(format!("You left {server_name}."));
            }
            ClientUpdate::SavedServerRemoved {
                server_name,
                saved_servers,
            } => {
                self.saved_servers = saved_servers;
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
                    self.send_cmd(ClientCommand::LoadMessages {
                        channel_id,
                        before_message_id: None,
                        limit: MESSAGE_PAGE_LIMIT,
                    });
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
                }
                self.sync_images();
            }
            ClientUpdate::UserUpdated(user) => {
                let renamed = self.connected.as_mut().map(|conn| {
                    if user.id == conn.self_user.id {
                        // Another device of ours may have renamed us; we stay online here.
                        conn.self_user = UserInfo {
                            online: true,
                            ..user.clone()
                        };
                    }
                    let renamed = conn.chat.set_members(std::slice::from_ref(&user));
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
                self.track_volumes.clear();
                self.track_mutes.clear();
                self.hovered_participant = None;
                self.dragging_volume_track = None;
                self.telemetry = VoiceTelemetrySnapshot::default();
                self.video_telemetry = VideoTelemetrySnapshot::default();
                self.rates.clear();
                self.video_stage.reset();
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
                self.track_volumes.clear();
                self.track_mutes.clear();
                self.hovered_participant = None;
                self.dragging_volume_track = None;
                self.telemetry = VoiceTelemetrySnapshot::default();
                self.video_telemetry = VideoTelemetrySnapshot::default();
                self.rates.clear();
                self.video_stage.reset();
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
                    self.rates.sample(
                        Counter::WatchFrames(*track_id),
                        watching.frames_decoded,
                        now,
                    );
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
                    return self.apply_chat_outcome(outcome);
                }
            }
            ClientUpdate::ChatEvent(ev) => {
                let visible = self.visible_text_channel_id();
                let outcome = self.connected.as_mut().map(|conn| {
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
            ClientUpdate::Error(err) => {
                self.connecting_target = None;
                if let Some(conn) = self.connected.as_mut() {
                    conn.chat.clear_loading_flags();
                }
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

    /// Uploads `paths` for the visible text channel's next message.
    /// Sends the composer's message in `ch_id`: its draft (with mentions as tokens), the reply
    /// it answers and its uploaded files. If files are still uploading, it is sent once they
    /// have finished instead.
    fn send_chat(&mut self, ch_id: String) {
        let pending = self.connected.as_mut().and_then(|conn| {
            // The core drops requests while it reconnects; the draft waits.
            if conn.reconnect_attempt.is_some() {
                return None;
            }
            if conn.uploads.any_in_progress(&ch_id) {
                conn.send_after_uploads = Some(ch_id);
                return None;
            }
            let attachments = conn.uploads.ready_attachments(&ch_id);
            let content = conn.chat.draft(&ch_id).trim().to_string();
            if content.is_empty() && attachments.is_empty() {
                return None;
            }
            let picks = conn.chat.take_mention_picks(&ch_id);
            let content = mentions::encode(&content, &conn.users, &picks);
            conn.chat.set_draft(&ch_id, String::new());
            conn.mention_picker = MentionPicker::default();
            conn.uploads.clear(&ch_id);
            let reply_to_id = conn
                .chat
                .replying_to
                .take()
                .filter(|r| r.channel_id == ch_id)
                .map(|r| r.message_id);
            Some((ch_id, content, reply_to_id, attachments))
        });
        if let Some((channel_id, content, reply_to_id, attachments)) = pending {
            self.send_cmd(ClientCommand::SendMessage {
                channel_id,
                content,
                reply_to_id,
                attachments,
            });
        }
    }

    /// Sends the message whose Send was pressed while its files uploaded, once none is still
    /// uploading. A failed upload cancels it, so the failure stays in the composer to be seen.
    fn send_after_uploads(&mut self) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        let Some(ch_id) = conn.send_after_uploads.clone() else {
            return;
        };
        if conn.uploads.any_in_progress(&ch_id) {
            return;
        }
        conn.send_after_uploads = None;
        let failed = conn
            .uploads
            .for_channel(&ch_id)
            .iter()
            .any(|u| matches!(u.state, attachments::UploadState::Failed(_)));
        if !failed {
            self.send_chat(ch_id);
        }
    }

    fn attach_files(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        match self.visible_text_channel_id() {
            Some(channel_id) => self.send_cmd(ClientCommand::AttachFiles { channel_id, paths }),
            None => {
                self.error_banner = Some("Open a text channel to attach files".to_string());
            }
        }
    }

    /// Marks the visible text channel read, as far as it is loaded.
    fn mark_visible_channel_read(&mut self) {
        let Some(ch_id) = self.visible_text_channel_id() else {
            return;
        };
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

    /// Asks the core for the images the view needs, and drops the others.
    fn sync_images(&mut self) {
        let Some(conn) = self.connected.as_mut() else {
            return;
        };
        let (inline, others) = conn.needed_images();
        for hash in conn.images.sync(inline, &others) {
            self.send_cmd(ClientCommand::LoadImage { hash });
        }
    }

    fn is_participant_speaking(&self, participant: &VoiceParticipant, is_self: bool) -> bool {
        if is_self {
            return !self.self_muted && self.telemetry.local_speaking;
        }
        // The SFU's view also works while deafened, when no remote audio reaches the mixer.
        let sfu_speaking = self
            .voice_server()
            .is_some_and(|conn| conn.active_speakers.contains(&participant.user_id));
        sfu_speaking
            || self
                .telemetry
                .remote_tracks
                .get(&participant.voice_track_id)
                .is_some_and(|t| t.activity.speaking)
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

/// The profile at `ENTMOOT_PROFILE_DIR`, else the named profile `ENTMOOT_PROFILE`, else the
/// OS-standard one.
///
/// # Panics
/// If `ENTMOOT_PROFILE` isn't a valid name, rather than silently using another identity.
fn profile_store() -> ClientProfileStore {
    if let Some(dir) = std::env::var_os("ENTMOOT_PROFILE_DIR") {
        let p = PathBuf::from(dir);
        return ClientProfileStore::open_at(p.join("config"), p.join("data"));
    }
    match std::env::var("ENTMOOT_PROFILE") {
        Ok(name) => ClientProfileStore::open_named(&name)
            .expect("ENTMOOT_PROFILE may only contain letters, digits, '-' and '_'"),
        Err(_) => ClientProfileStore::open_default(),
    }
}

/// Window and keyboard events while connected: dragging files over a window and dropping
/// them, Ctrl+V (Cmd+V on macOS) outside text fields, Esc (closing the image viewer or the
/// mention suggestions), Up, Down and Tab (for the mention suggestions), and windows gaining
/// and losing focus (animations pause without it).
fn connected_window_event(
    event: iced::Event,
    status: event::Status,
    window_id: window::Id,
) -> Option<Message> {
    match event {
        iced::Event::Window(window::Event::FileHovered(_)) => {
            Some(Message::FilesHovered(window_id))
        }
        iced::Event::Window(window::Event::FilesHoveredLeft) => Some(Message::FilesHoveredLeft),
        iced::Event::Window(window::Event::Focused) => {
            Some(Message::WindowFocusChanged(window_id, true))
        }
        iced::Event::Window(window::Event::Unfocused) => {
            Some(Message::WindowFocusChanged(window_id, false))
        }
        iced::Event::Window(window::Event::FileDropped(path)) => {
            Some(Message::FileDropped(window_id, path))
        }
        // A text field that has focus pastes by itself; the composer then sends
        // `ChatDraftPasted`.
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Character(c),
            modifiers,
            ..
        }) if modifiers.command()
            && c.eq_ignore_ascii_case("v")
            && status == event::Status::Ignored =>
        {
            Some(Message::PasteShortcut)
        }
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(keyboard::key::Named::Escape),
            ..
        }) => Some(Message::EscapePressed),
        // Text fields ignore these keys, so they come through while typing in the composer.
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(named),
            modifiers,
            ..
        }) if status == event::Status::Ignored && modifiers.is_empty() => match named {
            keyboard::key::Named::ArrowUp => Some(Message::MentionKey(MentionKey::Previous)),
            keyboard::key::Named::ArrowDown => Some(Message::MentionKey(MentionKey::Next)),
            keyboard::key::Named::Tab => Some(Message::MentionKey(MentionKey::Accept)),
            _ => None,
        },
        _ => None,
    }
}

fn client_actor_stream() -> impl Stream<Item = Message> {
    iced::stream::channel(128, async |mut output| {
        let store = profile_store();

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<ClientCommand>();
        let (update_tx, mut update_rx) = mpsc::channel::<ClientUpdate>(128);

        let actor = tokio::spawn(run_client_actor(store, cmd_rx, update_tx));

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
        let _ = actor.await;
        let _ = output.send(Message::ActorStopped).await;
    })
}

/// Parses `job`'s Markdown off the UI thread and hands back the result.
fn parse_markdown(job: MarkdownJob) -> Task<Message> {
    Task::future(job.run()).and_then(|parsed| Task::done(Message::MarkdownParsed(Box::new(parsed))))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn connected_app() -> EntmootApp {
        let (mut app, _) = EntmootApp::boot();
        let _ = app.update(core_update(ClientUpdate::Connected {
            server_name: "Test".into(),
            host: "127.0.0.1".into(),
            port: 4433,
            server_fingerprint: CertFingerprint::from_bytes([0; 32]),
            self_user: UserInfo::default(),
            channels: Vec::new(),
            users: Vec::new(),
            read_states: Vec::new(),
            voice_channels: Vec::new(),
            saved_servers: Vec::new(),
        }));
        app
    }

    fn core_update(update: ClientUpdate) -> Message {
        Message::CoreUpdate(Box::new(update))
    }

    pub(crate) fn watching(track_id: u32) -> Message {
        core_update(ClientUpdate::VideoStreamWatching {
            track_id,
            frame_slot: VideoFrameSlot::default(),
        })
    }

    #[test]
    fn a_put_off_update_banner_returns_only_with_news() {
        let (mut app, _) = EntmootApp::boot();
        let update = |version: &str| entmoot_client_core::AvailableUpdate {
            version: version.into(),
            page_url: format!("https://github.com/prokie/entmoot/releases/tag/v{version}"),
            installable: true,
        };
        let status = |status| core_update(ClientUpdate::UpdateStatus(status));
        let shown = |app: &EntmootApp| app.view_update_banner().is_some();

        let _ = app.update(status(UpdateStatus::Available(update("0.2.0"))));
        assert!(shown(&app));
        let _ = app.update(Message::DismissUpdateBanner);
        assert!(!shown(&app));

        // The next background check finds the same release.
        let _ = app.update(status(UpdateStatus::Available(update("0.2.0"))));
        assert!(!shown(&app));

        let _ = app.update(status(UpdateStatus::Available(update("0.3.0"))));
        assert!(shown(&app), "a newer release");

        let _ = app.update(Message::InstallUpdate);
        let _ = app.update(status(UpdateStatus::Ready(update("0.3.0"))));
        let _ = app.update(Message::DismissUpdateBanner);
        assert!(!shown(&app));
        assert!(matches!(app.update_status, UpdateStatus::Ready(_)));
    }

    #[test]
    fn viewers_of_our_streams_are_named_until_they_stop() {
        let mut app = connected_app();
        let live = |track_id| LocalVideoState::Live {
            info: VideoStreamInfo {
                video_track_id: track_id,
                ..VideoStreamInfo::default()
            },
            backend_label: String::new(),
            preview: VideoFrameSlot::default(),
            hidden: false,
        };
        let viewers = |track_id, ids: &[&str]| {
            core_update(ClientUpdate::StreamViewersUpdated {
                track_id,
                user_ids: ids.iter().map(|id| id.to_string()).collect(),
            })
        };
        {
            let conn = app.connected.as_mut().unwrap();
            conn.screen_share = live(1);
            conn.webcam = live(2);
            conn.voice_participants = ["bob", "alice"]
                .into_iter()
                .map(|name| VoiceParticipant {
                    user_id: format!("id-{name}"),
                    display_name: name.into(),
                    ..VoiceParticipant::default()
                })
                .collect();
        }
        fn conn(app: &EntmootApp) -> &ConnectedServerState {
            app.connected.as_ref().unwrap()
        }
        assert_eq!(
            conn(&app).own_viewer_names(),
            None,
            "the server has not said"
        );

        let _ = app.update(viewers(1, &[]));
        assert_eq!(conn(&app).own_viewer_names(), Some(Vec::new()));
        let _ = app.update(viewers(1, &["id-bob", "id-alice"]));
        let _ = app.update(viewers(2, &["id-bob", "id-carol"]));
        assert_eq!(
            conn(&app).stream_viewer_names(1),
            Some(vec!["alice".to_string(), "bob".to_string()])
        );
        assert_eq!(
            conn(&app).own_viewer_names(),
            Some(vec!["alice".into(), "bob".into(), "id-carol".into()]),
            "each viewer once, by name where known"
        );

        let _ = app.update(core_update(ClientUpdate::ScreenShareStopped));
        assert_eq!(conn(&app).stream_viewer_names(1), None);
        assert_eq!(
            conn(&app).own_viewer_names(),
            Some(vec!["bob".into(), "id-carol".into()])
        );
    }

    #[test]
    fn fullscreen_toggles_and_ends_with_the_stream() {
        let mut app = connected_app();
        let main = app.main_window;
        let _ = app.update(Message::ToggleStreamFullscreen(7));
        assert_eq!(
            app.fullscreen, None,
            "only an active video stream goes fullscreen"
        );

        let _ = app.update(watching(7));
        let _ = app.update(Message::ToggleStreamFullscreen(7));
        assert_eq!(
            app.fullscreen,
            Some(FullscreenState {
                track_id: 7,
                window: main
            })
        );
        assert!(app.view_fullscreen_stream(main).is_some());
        let _ = app.update(Message::ToggleStreamFullscreen(7));
        assert_eq!(app.fullscreen, None, "toggling again leaves fullscreen");

        let _ = app.update(Message::ToggleStreamFullscreen(7));
        let _ = app.update(core_update(ClientUpdate::VideoStreamUnwatched {
            track_id: 7,
        }));
        assert_eq!(app.fullscreen, None, "the stream ending leaves fullscreen");
        assert!(app.view_fullscreen_stream(main).is_none());
    }

    #[test]
    fn voice_bitrate_follows_the_core_and_notes_a_channel_cap() {
        let mut app = connected_app();
        let lounge = ChannelInfo {
            id: "lounge".into(),
            name: "Lounge".into(),
            kind: ChannelKind::ChannelVoice as i32,
            position: 0,
            bitrate_cap_kbps: 96,
            afk_timeout_secs: 0,
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![lounge])));
        app.bitrate_kbps = 192;
        let _ = app.update(core_update(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: Vec::new(),
            active_streams: Vec::new(),
            active_speakers: Vec::new(),
            bitrate_kbps: 96,
        }));
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(conn.voice_bitrate_kbps, 96);
        assert!(app.view_bitrate_cap_note().is_some());

        // A preferred bitrate under the cap is sent as is.
        app.bitrate_kbps = 64;
        let _ = app.update(core_update(ClientUpdate::VoiceBitrateChanged(64)));
        assert_eq!(app.connected.as_ref().unwrap().voice_bitrate_kbps, 64);
        assert!(app.view_bitrate_cap_note().is_none());
    }

    #[test]
    fn escape_leaves_fullscreen() {
        let mut app = connected_app();
        let _ = app.update(watching(7));
        let _ = app.update(Message::ToggleStreamFullscreen(7));
        let escape = Key::Named(keyboard::key::Named::Escape);
        let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
            key: escape.clone(),
            modified_key: escape,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert_eq!(app.fullscreen, None);
    }

    #[test]
    fn settings_pages_switch_and_close_with_escape() {
        let mut app = connected_app();
        let _ = app.update(Message::ToggleSettings(SettingsPage::Audio));
        assert_eq!(app.settings_page, Some(SettingsPage::Audio));
        for page in SettingsPage::ALL {
            let _ = app.update(Message::ShowSettingsPage(page));
            assert_eq!(app.settings_page, Some(page));
            let _ = app.view(app.main_window);
        }

        // A dock button opens its page from another one, and closes the settings from its own.
        let _ = app.update(Message::ToggleSettings(SettingsPage::Audio));
        assert_eq!(app.settings_page, Some(SettingsPage::Audio));
        let _ = app.update(Message::ToggleSettings(SettingsPage::Audio));
        assert_eq!(app.settings_page, None);

        let _ = app.update(Message::ShowSettingsPage(SettingsPage::Video));
        let escape = Key::Named(keyboard::key::Named::Escape);
        let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
            key: escape.clone(),
            modified_key: escape,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert_eq!(app.settings_page, None);
    }

    #[test]
    fn popout_opens_docks_and_closes_when_streams_end() {
        let mut app = connected_app();
        // Cannot open popout when no video tiles exist.
        let _ = app.update(Message::OpenPopoutWindow);
        assert_eq!(app.popout_window, None);

        let _ = app.update(watching(7));
        let _ = app.update(watching(8));
        let _ = app.update(Message::OpenPopoutWindow);
        let popout = app.popout_window.expect("popout window should open");
        assert_ne!(popout, app.main_window);

        // Pin always-on-top toggles cleanly.
        let _ = app.update(Message::TogglePopoutOnTop);
        assert!(app.popout_on_top);

        // Docking closes the popout and clears always-on-top.
        let _ = app.update(Message::ClosePopoutWindow);
        assert_eq!(app.popout_window, None);
        assert!(!app.popout_on_top);

        // Re-opening and ending all streams auto-closes the popout.
        let _ = app.update(Message::OpenPopoutWindow);
        assert!(app.popout_window.is_some());
        let _ = app.update(core_update(ClientUpdate::VideoStreamUnwatched {
            track_id: 7,
        }));
        assert!(
            app.popout_window.is_some(),
            "popout stays open while another stream remains"
        );
        let _ = app.update(core_update(ClientUpdate::VideoStreamUnwatched {
            track_id: 8,
        }));
        assert_eq!(
            app.popout_window, None,
            "popout auto-closes when the last stream ends"
        );
    }

    #[test]
    fn popout_fullscreen_targets_popout_window_and_clears_on_close() {
        let mut app = connected_app();
        let _ = app.update(watching(11));
        let _ = app.update(watching(12));
        let _ = app.update(Message::PopOutStream(12));

        let popout = app.popout_window.expect("popout should open");
        assert_eq!(app.video_stage.layout, VideoLayout::Spotlight);
        assert_eq!(app.video_stage.spotlight_track, Some(12));

        let _ = app.update(Message::ToggleStreamFullscreen(12));
        assert_eq!(
            app.fullscreen,
            Some(FullscreenState {
                track_id: 12,
                window: popout
            })
        );
        assert!(app.view_fullscreen_stream(popout).is_some());
        assert!(app.view_fullscreen_stream(app.main_window).is_none());

        // Closing the popout via OS close button clears both popout and its fullscreen state.
        let _ = app.update(Message::WindowClosed(popout));
        assert_eq!(app.popout_window, None);
        assert_eq!(app.fullscreen, None);
    }

    #[test]
    fn leaving_voice_resets_video_stage_and_closes_popout() {
        let mut app = connected_app();
        let _ = app.update(watching(1));
        let _ = app.update(watching(2));
        let _ = app.update(Message::SpotlightStream(2));
        let _ = app.update(Message::ToggleFilmstrip);
        let _ = app.update(Message::OpenPopoutWindow);

        let _ = app.update(core_update(ClientUpdate::VoiceLeft));
        assert_eq!(app.popout_window, None);
        assert_eq!(app.video_stage, VideoStageState::default());
        assert_eq!(app.fullscreen, None);
    }

    /// Connected to a server at `host` with a text and a voice channel.
    fn connected_to(host: &str) -> Message {
        let channel = |id: &str, kind: ChannelKind| ChannelInfo {
            id: id.into(),
            name: id.into(),
            kind: kind as i32,
            ..ChannelInfo::default()
        };
        core_update(ClientUpdate::Connected {
            server_name: format!("Server {host}"),
            host: host.into(),
            port: 4433,
            server_fingerprint: CertFingerprint::from_bytes([0; 32]),
            self_user: UserInfo::default(),
            channels: vec![
                channel("general", ChannelKind::ChannelText),
                channel("lounge", ChannelKind::ChannelVoice),
            ],
            users: Vec::new(),
            read_states: Vec::new(),
            voice_channels: Vec::new(),
            saved_servers: ["10.0.0.1", "10.0.0.2"]
                .map(|host| SavedServer {
                    name: host.into(),
                    host: host.into(),
                    port: 4433,
                    fingerprint: None,
                })
                .to_vec(),
        })
    }

    fn joined_lounge() -> Message {
        core_update(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: Vec::new(),
            active_streams: Vec::new(),
            active_speakers: Vec::new(),
            bitrate_kbps: 64,
        })
    }

    fn loads(sent: &[ClientCommand]) -> Vec<&str> {
        sent.iter()
            .filter_map(|cmd| match cmd {
                ClientCommand::LoadMessages { channel_id, .. } => Some(channel_id.as_str()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_voice_call_continues_while_another_server_is_viewed() {
        let (mut app, _) = EntmootApp::boot();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let _ = app.update(connected_to("10.0.0.1"));
        let _ = app.update(joined_lounge());
        let _ = app.update(watching(7));
        let _ = app.update(Message::OpenPopoutWindow);
        sent_commands(&mut rx);

        let _ = app.update(connected_to("10.0.0.2"));
        let viewed = app.connected.as_ref().unwrap();
        assert_eq!(viewed.host, "10.0.0.2");
        assert_eq!(viewed.active_voice_channel, None);
        let call = app.background.as_ref().unwrap();
        assert_eq!(call.active_voice_channel.as_deref(), Some("lounge"));
        assert!(app.popout_window.is_some(), "the call's streams play on");
        assert_eq!(
            app.active_video_tracks(),
            [(7, VideoStreamKind::VideoStreamScreen)]
        );
        let _ = app.view(app.main_window);

        // Updates about the call go to its server.
        let _ = app.update(core_update(ClientUpdate::VoiceParticipantsUpdated(vec![
            VoiceParticipant {
                user_id: "friend".into(),
                ..VoiceParticipant::default()
            },
        ])));
        assert_eq!(app.background.as_ref().unwrap().voice_participants.len(), 1);
        assert!(
            app.connected
                .as_ref()
                .unwrap()
                .voice_participants
                .is_empty()
        );
        sent_commands(&mut rx);

        // The voice bar's Stage button goes back to the call's server.
        let _ = app.update(Message::ShowVoiceStage);
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host == "10.0.0.1"),
            "{sent:?}"
        );
        let _ = app.update(connected_to("10.0.0.1"));
        assert!(app.background.is_none());
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(conn.host, "10.0.0.1");
        assert_eq!(conn.active_voice_channel.as_deref(), Some("lounge"));
        assert_eq!(conn.voice_participants.len(), 1);
        assert_eq!(conn.active_stage, ActiveStage::VoiceStage);
        assert_eq!(conn.watched_streams.len(), 1);
        assert_eq!(
            loads(&sent_commands(&mut rx)),
            ["general"],
            "chat missed while away is reloaded"
        );
    }

    #[test]
    fn the_server_menu_closes_on_escape_and_when_an_item_is_chosen() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let menu_open = |app: &EntmootApp| app.connected.as_ref().unwrap().server_menu_open;

        let _ = app.update(Message::ShowServerMenu(true));
        let _ = app.view(app.main_window);
        assert!(menu_open(&app));
        let escape = Key::Named(keyboard::key::Named::Escape);
        let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
            key: escape.clone(),
            modified_key: escape,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert!(!menu_open(&app));

        let _ = app.update(Message::ShowServerMenu(true));
        let _ = app.update(Message::CreateInvitePressed);
        assert!(!menu_open(&app));
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::CreateInvite { .. }]
        ));

        // Leave Server swaps the menu for its confirmation dialog.
        let _ = app.update(Message::ShowServerMenu(true));
        let _ = app.update(Message::ShowLeaveServer(true));
        assert!(!menu_open(&app));
        assert!(app.connected.as_ref().unwrap().confirm_leave);
    }

    /// A voice channel `lounge` holding us and `others`, with each of them a member of `role`.
    fn in_voice_with(app: &mut EntmootApp, self_role: Role, others: &[(&str, Role)]) {
        let conn = app.connected.as_mut().unwrap();
        conn.self_user = UserInfo {
            id: "me".into(),
            display_name: "Me".into(),
            role: self_role as i32,
            online: true,
            ..UserInfo::default()
        };
        conn.users = std::iter::once(conn.self_user.clone())
            .chain(others.iter().map(|(id, role)| UserInfo {
                id: (*id).into(),
                display_name: id.to_uppercase(),
                role: *role as i32,
                online: true,
                public_key: (0..32).collect(),
                ..UserInfo::default()
            }))
            .collect();
        conn.channels = vec![ChannelInfo {
            id: "lounge".into(),
            name: "Lounge".into(),
            kind: ChannelKind::ChannelVoice as i32,
            ..ChannelInfo::default()
        }];
        conn.active_voice_channel = Some("lounge".into());
        conn.voice_participants = conn
            .users
            .iter()
            .zip(1..)
            .map(|(u, track)| VoiceParticipant {
                user_id: u.id.clone(),
                display_name: u.display_name.clone(),
                voice_track_id: track,
                ..VoiceParticipant::default()
            })
            .collect();
    }

    #[test]
    fn only_admins_and_owners_kick_and_never_above_their_rank() {
        let mut app = connected_app();
        let others = [
            ("member", Role::Member),
            ("admin", Role::Admin),
            ("owner", Role::Owner),
        ];
        let can_kick = |app: &EntmootApp| -> Vec<&'static str> {
            let conn = app.connected.as_ref().unwrap();
            ["me", "member", "admin", "owner", "stranger"]
                .into_iter()
                .filter(|id| conn.can_kick_from_voice(id))
                .collect()
        };
        in_voice_with(&mut app, Role::Member, &others);
        assert!(can_kick(&app).is_empty());
        in_voice_with(&mut app, Role::Admin, &others);
        assert_eq!(can_kick(&app), ["member", "admin"]);
        in_voice_with(&mut app, Role::Owner, &others);
        assert_eq!(can_kick(&app), ["member", "admin", "owner"]);
    }

    #[test]
    fn the_participant_menu_opens_profiles_mutes_and_kicks() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        in_voice_with(
            &mut app,
            Role::Admin,
            &[("ann", Role::Member), ("olive", Role::Owner)],
        );
        let conn = |app: &EntmootApp| -> (Option<ParticipantMenu>, Option<String>) {
            let conn = app.connected.as_ref().unwrap();
            (conn.participant_menu.clone(), conn.profile.clone())
        };
        let menu = |user_id: &str, place| ParticipantMenu {
            user_id: user_id.into(),
            place,
        };

        // Right-clicking someone on the stage opens their menu there; the view draws it.
        let _ = app.update(Message::OpenParticipantMenu(menu("ann", MenuPlace::Stage)));
        let _ = app.view(app.main_window);
        assert_eq!(conn(&app).0, Some(menu("ann", MenuPlace::Stage)));
        let conn_state = app.connected.as_ref().unwrap();
        assert_eq!(conn_state.voice_track_of("ann"), Some(2));
        assert_eq!(
            conn_state.voice_track_of("me"),
            None,
            "we cannot mute ourselves"
        );
        assert_eq!(
            conn_state.voice_channel_of("ann").map(|c| c.name.as_str()),
            Some("Lounge")
        );

        // Mute for Me keeps the menu open, as it shows the new state.
        let _ = app.update(Message::ToggleTrackMute(2));
        assert_eq!(app.track_mutes.get(&2), Some(&true));
        assert!(conn(&app).0.is_some());

        // View Profile swaps the menu for the profile card, which Esc closes.
        let _ = app.update(Message::ShowProfile(Some("ann".into())));
        let _ = app.view(app.main_window);
        assert_eq!(conn(&app), (None, Some("ann".into())));
        let escape = Key::Named(keyboard::key::Named::Escape);
        let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
            key: escape.clone(),
            modified_key: escape,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert_eq!(conn(&app), (None, None));
        sent_commands(&mut rx);

        // Kicking closes the menu; only those of our rank or below are sent to the server.
        let _ = app.update(Message::OpenParticipantMenu(menu(
            "olive",
            MenuPlace::Sidebar,
        )));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::KickFromVoice("olive".into()));
        assert_eq!(conn(&app), (None, None));
        assert!(sent_commands(&mut rx).is_empty());
        let _ = app.update(Message::KickFromVoice("ann".into()));
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::KickFromVoice { user_id }] if user_id == "ann"
        ));
    }

    #[test]
    fn being_kicked_or_moved_to_afk_says_so() {
        let mut app = connected_app();
        in_voice_with(&mut app, Role::Member, &[("ada", Role::Admin)]);
        let toast = |app: &EntmootApp| app.status_toast.as_ref().map(|t| t.text.clone());

        let _ = app.update(core_update(ClientUpdate::KickedFromVoice {
            channel_id: "lounge".into(),
            by_user_id: "ada".into(),
        }));
        let _ = app.update(core_update(ClientUpdate::VoiceLeft));
        assert_eq!(toast(&app).as_deref(), Some("ADA removed you from Lounge."));
        assert_eq!(app.connected.as_ref().unwrap().active_voice_channel, None);

        let _ = app.update(core_update(ClientUpdate::MovedToAfk {
            channel_name: "Sleeping".into(),
            idle: Duration::from_secs(15 * 60 + 20),
        }));
        assert_eq!(
            toast(&app).as_deref(),
            Some("Moved to Sleeping after 15 minutes without speaking.")
        );
    }

    #[test]
    fn dropping_a_dragged_channel_moves_it() {
        let (mut app, _) = EntmootApp::boot();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let _ = app.update(connected_to("10.0.0.1"));
        let text = |id: &str| ChannelInfo {
            id: id.into(),
            name: id.into(),
            kind: ChannelKind::ChannelText as i32,
            ..ChannelInfo::default()
        };
        let voice = ChannelInfo {
            kind: ChannelKind::ChannelVoice as i32,
            ..text("lounge")
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![
            text("a"),
            text("b"),
            text("c"),
            voice,
        ])));
        let drag = |app: &mut EntmootApp, over: &str, edge| {
            let _ = app.update(Message::ChannelDragStarted("a".into()));
            let _ = app.update(Message::ChannelDragOver(over.into(), edge));
            let _ = app.view(app.main_window);
        };

        sent_commands(&mut rx);

        // Members cannot drag.
        drag(&mut app, "c", DropEdge::Below);
        assert!(app.connected.as_ref().unwrap().channel_drag.is_none());
        let _ = app.update(Message::ChannelDropped);
        assert!(sent_commands(&mut rx).is_empty());

        app.connected.as_mut().unwrap().self_user.role = Role::Admin as i32;
        drag(&mut app, "c", DropEdge::Below);
        let _ = app.update(Message::ChannelDropped);
        assert!(app.connected.as_ref().unwrap().channel_drag.is_none());
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(
                sent.as_slice(),
                [ClientCommand::UpdateChannel { channel_id, changes }]
                    if channel_id == "a" && changes.position == Some(2)
                        && changes.name.is_none()
            ),
            "{sent:?}"
        );

        // Dropping where it already is, or on a channel of the other kind, sends nothing.
        for over in ["b", "lounge"] {
            drag(&mut app, over, DropEdge::Above);
            let _ = app.update(Message::ChannelDropped);
            assert!(sent_commands(&mut rx).is_empty());
        }

        // Esc cancels the drag.
        drag(&mut app, "c", DropEdge::Below);
        let escape = Key::Named(keyboard::key::Named::Escape);
        let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
            key: escape.clone(),
            modified_key: escape,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        let _ = app.update(Message::ChannelDropped);
        assert!(sent_commands(&mut rx).is_empty());

        // So does the dragged channel's deletion.
        drag(&mut app, "c", DropEdge::Below);
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![
            text("b"),
            text("c"),
        ])));
        assert!(app.connected.as_ref().unwrap().channel_drag.is_none());
    }

    #[test]
    fn invite_card_closes_on_copy_or_dismiss() {
        let (mut app, _) = EntmootApp::boot();
        let _ = app.update(connected_to("10.0.0.1"));
        let uri = InviteUri::new(
            "10.0.0.1",
            4433,
            Some(CertFingerprint::from_bytes([7u8; 32])),
            Some("inv_abc".into()),
        );
        let latest = |app: &EntmootApp| app.connected.as_ref().unwrap().latest_invite.clone();

        let _ = app.update(core_update(ClientUpdate::InviteCreated {
            uri: uri.clone(),
        }));
        let shown = latest(&app).expect("the invite card shows");
        let _ = app.view(app.main_window);
        let _ = app.update(Message::CopyInvitePressed(shown));
        assert_eq!(latest(&app), None);

        let _ = app.update(core_update(ClientUpdate::InviteCreated { uri }));
        assert!(latest(&app).is_some());
        let _ = app.update(Message::DismissInvite);
        assert_eq!(latest(&app), None);
    }

    #[test]
    fn leaving_a_server_asks_first_and_forgets_it() {
        let (mut app, _) = EntmootApp::boot();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let _ = app.update(connected_to("10.0.0.1"));
        let member = |id: &str, role: Role| UserInfo {
            id: id.into(),
            role: role as i32,
            ..UserInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![
            member("bob", Role::Member),
            member("carol", Role::Owner),
        ])));
        let _ = app.update(core_update(ClientUpdate::MemberLeft {
            user_id: "bob".into(),
        }));
        let users = &app.connected.as_ref().unwrap().users;
        assert_eq!(users.len(), 1);
        assert_eq!(users[0].id, "carol");
        sent_commands(&mut rx);

        // Esc closes the dialog without leaving.
        let _ = app.update(Message::ShowLeaveServer(true));
        let _ = app.view(app.main_window);
        let escape = Key::Named(keyboard::key::Named::Escape);
        let _ = app.update(Message::KeyboardEvent(keyboard::Event::KeyPressed {
            key: escape.clone(),
            modified_key: escape,
            physical_key: keyboard::key::Physical::Code(keyboard::key::Code::Escape),
            location: Location::Standard,
            modifiers: keyboard::Modifiers::empty(),
            text: None,
            repeat: false,
        }));
        assert!(!app.connected.as_ref().unwrap().confirm_leave);

        // The only owner cannot leave; with another owner, we can.
        let conn = app.connected.as_mut().unwrap();
        conn.self_user.role = Role::Owner as i32;
        conn.users.clear();
        assert!(conn.is_last_owner());
        let _ = app.update(Message::ShowLeaveServer(true));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::ConfirmLeaveServer);
        assert!(sent_commands(&mut rx).is_empty());
        let conn = app.connected.as_mut().unwrap();
        conn.users.push(member("carol", Role::Owner));
        assert!(!conn.is_last_owner());
        let _ = app.update(Message::ShowLeaveServer(true));
        let _ = app.update(Message::ConfirmLeaveServer);
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(sent.as_slice(), [ClientCommand::LeaveServer]),
            "{sent:?}"
        );
        assert!(!app.connected.as_ref().unwrap().confirm_leave);

        let _ = app.update(core_update(ClientUpdate::Disconnected { reason: None }));
        let _ = app.update(core_update(ClientUpdate::LeftServer {
            server_name: "Server 10.0.0.1".into(),
            saved_servers: app.saved_servers[1..].to_vec(),
        }));
        assert!(app.connected.is_none());
        assert!(app.show_join_panel);
        let hosts: Vec<&str> = app.saved_servers.iter().map(|s| s.host.as_str()).collect();
        assert_eq!(hosts, ["10.0.0.2"]);
        assert_eq!(
            app.status_toast.as_ref().map(|toast| toast.text.as_str()),
            Some("You left Server 10.0.0.1.")
        );
    }

    #[test]
    fn a_dropped_server_stays_shown_while_it_reconnects() {
        let (mut app, _) = EntmootApp::boot();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let _ = app.update(connected_to("10.0.0.1"));
        let _ = app.update(joined_lounge());
        let _ = app.update(Message::SelectTextChannel("general".into()));
        sent_commands(&mut rx);

        let _ = app.update(core_update(ClientUpdate::ConnectionLost {
            host: "10.0.0.1".into(),
            port: 4433,
        }));
        let _ = app.update(core_update(ClientUpdate::Reconnecting {
            host: "10.0.0.1".into(),
            port: 4433,
            attempt: 2,
        }));
        let _ = app.view(app.main_window);
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(conn.reconnect_attempt, Some(2));
        assert_eq!(conn.active_voice_channel.as_deref(), Some("lounge"));
        assert!(!app.show_join_panel);

        // Messages wait for the connection; Retry Now asks the core to try at once.
        let _ = app.update(Message::ChatDraftChanged("still there?".into()));
        let _ = app.update(Message::SendChat);
        assert!(sent_commands(&mut rx).is_empty());
        let _ = app.update(Message::RetryReconnect);
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(sent.as_slice(), [ClientCommand::Connect { uri, .. }] if uri.host == "10.0.0.1"),
            "{sent:?}"
        );

        // Back: same channel and stage, its messages reloaded, then the call rejoined.
        let _ = app.update(connected_to("10.0.0.1"));
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(conn.reconnect_attempt, None);
        assert_eq!(conn.selected_text_channel.as_deref(), Some("general"));
        assert_eq!(conn.chat.draft("general"), "still there?");
        assert_eq!(loads(&sent_commands(&mut rx)), ["general"]);
        let _ = app.update(joined_lounge());
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(conn.active_stage, ActiveStage::TextChat);
        assert_eq!(conn.active_voice_channel.as_deref(), Some("lounge"));
    }

    #[test]
    fn a_saved_server_is_removed_without_connecting() {
        let (mut app, _) = EntmootApp::boot();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let _ = app.update(connected_to("10.0.0.1"));
        sent_commands(&mut rx);

        // The connected server is left with Leave Server instead.
        let _ = app.update(Message::ShowRemoveSavedServer(0));
        assert!(app.confirm_remove_saved.is_none());

        // Cancel keeps it; confirming removes it.
        let _ = app.update(Message::ShowRemoveSavedServer(1));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::CancelRemoveSavedServer);
        assert!(sent_commands(&mut rx).is_empty());
        let _ = app.update(Message::ShowRemoveSavedServer(1));
        let _ = app.update(Message::ConfirmRemoveSavedServer);
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(
                sent.as_slice(),
                [ClientCommand::RemoveSavedServer { host, port: 4433 }] if host == "10.0.0.2"
            ),
            "{sent:?}"
        );
        assert!(app.confirm_remove_saved.is_none());

        let _ = app.update(core_update(ClientUpdate::SavedServerRemoved {
            server_name: "10.0.0.2".into(),
            saved_servers: app.saved_servers[..1].to_vec(),
        }));
        let hosts: Vec<&str> = app.saved_servers.iter().map(|s| s.host.as_str()).collect();
        assert_eq!(hosts, ["10.0.0.1"]);
        assert!(
            app.connected.is_some(),
            "still connected to the other server"
        );
    }

    #[test]
    fn the_background_server_is_dropped_when_its_call_ends() {
        let (mut app, _) = EntmootApp::boot();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let _ = app.update(connected_to("10.0.0.1"));
        let _ = app.update(joined_lounge());
        let _ = app.update(watching(7));
        let _ = app.update(connected_to("10.0.0.2"));

        // Losing the viewed server leaves the call alone.
        let _ = app.update(core_update(ClientUpdate::Disconnected { reason: None }));
        assert!(app.connected.is_none());
        assert!(app.background.is_some());
        assert_eq!(app.active_video_tracks().len(), 1);

        let _ = app.update(connected_to("10.0.0.2"));
        let _ = app.update(core_update(ClientUpdate::VoiceLeft));
        assert!(app.background.is_none());
        assert_eq!(app.connected.as_ref().unwrap().host, "10.0.0.2");
        assert!(app.active_video_tracks().is_empty());
        sent_commands(&mut rx);

        // Clicking the viewed server does not reconnect to it.
        let _ = app.update(Message::ShowJoinView);
        let _ = app.update(Message::ConnectSavedServer(1));
        assert!(!app.show_join_panel);
        assert!(sent_commands(&mut rx).is_empty());
    }

    fn sent_commands(rx: &mut mpsc::UnboundedReceiver<ClientCommand>) -> Vec<ClientCommand> {
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn blob(n: u8) -> BlobHash {
        BlobHash::from_bytes([n; 32])
    }

    #[test]
    fn sending_while_files_upload_sends_once_they_finish() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let general = ChannelInfo {
            id: "general".into(),
            name: "general".into(),
            kind: ChannelKind::ChannelText as i32,
            ..ChannelInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
        let started = |upload_id| {
            core_update(ClientUpdate::UploadStarted {
                upload_id,
                channel_id: "general".into(),
                filename: format!("{upload_id}.png"),
                size_bytes: 100,
            })
        };
        let queued = |app: &EntmootApp| app.connected.as_ref().unwrap().send_after_uploads.clone();
        sent_commands(&mut rx);

        // Enter while the image uploads queues the message.
        let _ = app.update(started(1));
        let _ = app.update(Message::ChatDraftChanged("look".into()));
        let _ = app.update(Message::SendChat);
        assert_eq!(queued(&app), Some("general".into()));
        let _ = app.view(app.main_window);
        assert!(sent_commands(&mut rx).is_empty());

        let _ = app.update(core_update(ClientUpdate::UploadFinished {
            upload_id: 1,
            hash: blob(1),
        }));
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(
                sent.as_slice(),
                [ClientCommand::SendMessage { content, attachments, .. }]
                    if content == "look" && attachments.len() == 1
            ),
            "{sent:?}"
        );
        assert_eq!(queued(&app), None);

        // A failed upload cancels the queued message, leaving the failure in the composer.
        let _ = app.update(started(2));
        let _ = app.update(started(3));
        let _ = app.update(Message::SendChat);
        let _ = app.update(core_update(ClientUpdate::UploadFailed {
            upload_id: 2,
            error: "too large".into(),
        }));
        let _ = app.update(core_update(ClientUpdate::UploadFinished {
            upload_id: 3,
            hash: blob(3),
        }));
        assert!(sent_commands(&mut rx).is_empty());
        assert_eq!(queued(&app), None);
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(conn.uploads.for_channel("general").len(), 2);
    }

    /// Where each text input sits in the main window's widget tree: the child indexes leading
    /// to it, with each node's state tag. Widget state, focus included, survives a new view
    /// only where this path stays the same.
    fn text_input_paths(app: &EntmootApp) -> Vec<Vec<(usize, iced::advanced::widget::tree::Tag)>> {
        use iced::advanced::widget::Tree;

        fn walk(
            tree: &Tree,
            input: iced::advanced::widget::tree::Tag,
            path: &mut Vec<(usize, iced::advanced::widget::tree::Tag)>,
            found: &mut Vec<Vec<(usize, iced::advanced::widget::tree::Tag)>>,
        ) {
            if tree.tag == input {
                found.push(path.clone());
            }
            for (index, child) in tree.children.iter().enumerate() {
                path.push((index, child.tag));
                walk(child, input, path, found);
                path.pop();
            }
        }

        let probe: iced::Element<'_, Message> = iced::widget::text_input("", "").into();
        let input = Tree::new(&probe).tag;
        let view = app.view(app.main_window);
        let mut found = Vec::new();
        walk(&Tree::new(&view), input, &mut Vec::new(), &mut found);
        found
    }

    #[test]
    fn the_composer_keeps_its_focus_as_things_appear_around_it() {
        let mut app = connected_app();
        let general = ChannelInfo {
            id: "general".into(),
            name: "general".into(),
            kind: ChannelKind::ChannelText as i32,
            ..ChannelInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
        let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![UserInfo {
            id: "bob".into(),
            display_name: "Bob".into(),
            ..UserInfo::default()
        }])));
        let composer = text_input_paths(&app);
        assert_eq!(composer.len(), 1);

        let steps = [
            Message::ChatDraftChanged("@".into()),
            Message::CopyInvitePressed("entmoot://invite".into()),
            Message::FilesHovered(app.main_window),
            core_update(ClientUpdate::UploadStarted {
                upload_id: 1,
                channel_id: "general".into(),
                filename: "a.png".into(),
                size_bytes: 1,
            }),
            Message::StartReply {
                channel_id: "general".into(),
                message_id: "m1".into(),
                author_name: "Bob".into(),
                snippet: "hi".into(),
            },
        ];
        for step in steps {
            let label = format!("{step:?}");
            let _ = app.update(step);
            assert_eq!(text_input_paths(&app), composer, "after {label}");
        }
        let conn = app.connected.as_ref().unwrap();
        assert!(conn.mention_suggestions().is_some() && app.status_toast.is_some());
    }

    #[test]
    fn status_toasts_fade_out() {
        let mut app = connected_app();
        let _ = app.update(Message::CopyInvitePressed("entmoot://invite".into()));
        let shown_at = app.status_toast.as_ref().unwrap().shown_at;
        assert_eq!(app.status_toast.as_ref().unwrap().opacity(shown_at), 1.0);

        let _ = app.update(Message::ToastTick(shown_at + TOAST_SHOWN));
        let half_faded = app
            .status_toast
            .as_ref()
            .unwrap()
            .opacity(shown_at + TOAST_SHOWN + TOAST_FADE / 2);
        assert!((half_faded - 0.5).abs() < 0.01, "{half_faded}");

        let _ = app.update(Message::ToastTick(shown_at + TOAST_SHOWN + TOAST_FADE));
        assert!(app.status_toast.is_none());
    }

    #[test]
    fn mentions_are_completed_in_the_composer_and_sent_as_tokens() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let general = ChannelInfo {
            id: "general".into(),
            name: "general".into(),
            kind: ChannelKind::ChannelText as i32,
            ..ChannelInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
        let user = |id: &str, name: &str| UserInfo {
            id: id.into(),
            display_name: name.into(),
            online: true,
            ..UserInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![
            user("a1", "Alex"),
            user("a2", "Alex"),
            user("b", "Bea"),
        ])));
        sent_commands(&mut rx);
        let suggested = |app: &EntmootApp| {
            app.connected
                .as_ref()
                .unwrap()
                .mention_suggestions()
                .map(|(_, found)| found.iter().map(|u| u.id.clone()).collect::<Vec<_>>())
        };
        let draft = |app: &EntmootApp| {
            app.connected
                .as_ref()
                .unwrap()
                .chat
                .draft("general")
                .to_string()
        };

        let _ = app.update(Message::ChatDraftChanged("hi @al".into()));
        assert_eq!(suggested(&app), Some(vec!["a1".into(), "a2".into()]));
        let _ = app.view(app.main_window);

        // Down, then Enter picks the second Alex instead of sending.
        let _ = app.update(Message::MentionKey(MentionKey::Next));
        let _ = app.update(Message::SendChat);
        assert_eq!(draft(&app), "hi @Alex ");
        assert!(sent_commands(&mut rx).is_empty());
        assert_eq!(suggested(&app), None);

        // Esc hides the suggestions until the draft changes; Tab picks too.
        let _ = app.update(Message::ChatDraftChanged("hi @Alex and @b".into()));
        let _ = app.update(Message::EscapePressed);
        assert_eq!(suggested(&app), None);
        let _ = app.update(Message::ChatDraftChanged("hi @Alex and @be".into()));
        let _ = app.update(Message::MentionKey(MentionKey::Accept));
        assert_eq!(draft(&app), "hi @Alex and @Bea ");

        let _ = app.update(Message::SendChat);
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(
                sent.as_slice(),
                [ClientCommand::SendMessage { content, .. }] if content == "hi <@a2> and <@b>"
            ),
            "{sent:?}"
        );

        // Editing shows names and keeps whom they mention.
        let _ = app.update(Message::StartEdit {
            message_id: "m1".into(),
            content: "hi <@a2> and <@b>".into(),
        });
        let editing = app.connected.as_ref().unwrap().chat.editing.clone();
        assert_eq!(editing.unwrap().draft, "hi @Alex and @Bea");
        let _ = app.update(Message::SubmitEdit);
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(
                sent.as_slice(),
                [ClientCommand::EditMessage { content, .. }] if content == "hi <@a2> and <@b>"
            ),
            "{sent:?}"
        );
    }

    #[test]
    fn uploads_wait_in_the_composer_and_are_sent_with_the_message() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let general = ChannelInfo {
            id: "general".into(),
            name: "general".into(),
            kind: ChannelKind::ChannelText as i32,
            ..ChannelInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
        let started = |upload_id, filename: &str| {
            core_update(ClientUpdate::UploadStarted {
                upload_id,
                channel_id: "general".into(),
                filename: filename.into(),
                size_bytes: 100,
            })
        };
        let _ = app.update(started(1, "notes.txt"));
        let _ = app.update(started(2, "huge.iso"));
        let _ = app.update(core_update(ClientUpdate::UploadProgress {
            upload_id: 1,
            sent_bytes: 40,
        }));
        let _ = app.view(app.main_window);
        sent_commands(&mut rx);

        // Nothing is sent while an upload is running.
        let _ = app.update(Message::SendChat);
        assert!(sent_commands(&mut rx).is_empty());

        // A failed upload is left out; a message may be only attachments.
        let _ = app.update(core_update(ClientUpdate::UploadFinished {
            upload_id: 1,
            hash: blob(1),
        }));
        let _ = app.update(core_update(ClientUpdate::UploadFailed {
            upload_id: 2,
            error: "too large".into(),
        }));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::SendChat);
        let sent = sent_commands(&mut rx);
        assert!(
            matches!(
                sent.as_slice(),
                [ClientCommand::SendMessage { channel_id, content, attachments, .. }]
                    if channel_id == "general"
                        && content.is_empty()
                        && attachments.len() == 1
                        && attachments[0].blake3_hash == blob(1).to_string()
                        && attachments[0].filename == "notes.txt"
            ),
            "{sent:?}"
        );
        let conn = app.connected.as_ref().unwrap();
        assert!(conn.uploads.for_channel("general").is_empty());

        // Removing an upload in progress cancels it; past ten files, more are cancelled.
        let _ = app.update(started(3, "a.txt"));
        let _ = app.update(Message::RemoveUpload(3));
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::CancelUpload { upload_id: 3 }]
        ));
        for id in 10..21 {
            let _ = app.update(started(id, "many.txt"));
        }
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::CancelUpload { upload_id: 20 }]
        ));
        assert!(app.error_banner.is_some());
    }

    #[test]
    fn pasted_files_are_attached_without_their_text() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let general = ChannelInfo {
            id: "general".into(),
            name: "general".into(),
            kind: ChannelKind::ChannelText as i32,
            ..ChannelInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
        let _ = app.update(Message::SelectTextChannel("general".into()));
        let _ = app.update(Message::ChatDraftChanged("see ".into()));
        sent_commands(&mut rx);
        let draft = |app: &EntmootApp| {
            app.connected
                .as_ref()
                .unwrap()
                .chat
                .draft("general")
                .to_string()
        };
        let pasted = || {
            core_update(ClientUpdate::FilesPasted {
                channel_id: "general".into(),
                paths: vec![PathBuf::from("/tmp/a.txt")],
            })
        };
        let attached = |sent: &[ClientCommand]| {
            matches!(
                sent,
                [ClientCommand::AttachFiles { channel_id, paths }]
                    if channel_id == "general" && paths == &[PathBuf::from("/tmp/a.txt")]
            )
        };

        // A file manager also put the path on the clipboard as text: it leaves the draft.
        let _ = app.update(Message::ChatDraftPasted("see /tmp/a.txt".into()));
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::AttachClipboard { channel_id }] if channel_id == "general"
        ));
        let _ = app.update(pasted());
        assert!(attached(&sent_commands(&mut rx)));
        assert_eq!(draft(&app), "see ");

        // Text typed after the paste stays.
        let _ = app.update(Message::ChatDraftPasted("see /tmp/a.txt".into()));
        let _ = app.update(Message::ChatDraftChanged("see /tmp/a.txt!".into()));
        let _ = app.update(pasted());
        assert_eq!(draft(&app), "see /tmp/a.txt!");

        // Text pasted earlier stays when files are pasted outside the composer.
        let _ = app.update(Message::ChatDraftPasted("pasted text".into()));
        let _ = app.update(Message::PasteShortcut);
        sent_commands(&mut rx);
        let _ = app.update(pasted());
        assert!(attached(&sent_commands(&mut rx)));
        assert_eq!(draft(&app), "pasted text");
    }

    #[test]
    fn member_avatars_load_and_stay_until_removed() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let bob = |avatar: Option<BlobHash>| UserInfo {
            id: "bob".into(),
            display_name: "Bob".into(),
            online: true,
            avatar_hash: avatar.map(|hash| hash.to_string()),
            ..UserInfo::default()
        };
        let load_requests = |rx: &mut mpsc::UnboundedReceiver<ClientCommand>| -> Vec<BlobHash> {
            sent_commands(rx)
                .into_iter()
                .filter_map(|cmd| match cmd {
                    ClientCommand::LoadImage { hash } => Some(hash),
                    _ => None,
                })
                .collect()
        };

        let _ = app.update(core_update(ClientUpdate::UsersUpdated(vec![bob(Some(
            blob(7),
        ))])));
        assert_eq!(load_requests(&mut rx), vec![blob(7)]);
        let _ = app.update(core_update(ClientUpdate::ImageLoaded {
            hash: blob(7),
            result: Ok(entmoot_client_core::DecodedImage {
                width: 1,
                height: 1,
                frames: vec![entmoot_client_core::ImageFrame {
                    rgba: vec![0u8; 4].into(),
                    delay: std::time::Duration::ZERO,
                }],
            }),
        }));
        let images = |app: &EntmootApp| -> bool {
            matches!(
                app.connected.as_ref().unwrap().images.get(&blob(7)),
                Some(attachments::ImageSlot::Ready(_))
            )
        };
        assert!(images(&app));
        let _ = app.view(app.main_window);

        // Other changes to Bob keep his avatar; a new one replaces it.
        let _ = app.update(core_update(ClientUpdate::UserUpdated(UserInfo {
            online: false,
            ..bob(Some(blob(7)))
        })));
        assert!(images(&app));
        assert!(load_requests(&mut rx).is_empty());
        let _ = app.update(core_update(ClientUpdate::UserUpdated(bob(Some(blob(8))))));
        assert_eq!(load_requests(&mut rx), vec![blob(8)]);
        assert!(
            app.connected
                .as_ref()
                .unwrap()
                .images
                .get(&blob(7))
                .is_none()
        );

        let _ = app.update(core_update(ClientUpdate::MemberLeft {
            user_id: "bob".into(),
        }));
        assert!(
            app.connected
                .as_ref()
                .unwrap()
                .images
                .get(&blob(8))
                .is_none()
        );

        // Our own avatar is shown from the profile, connected or not.
        let _ = app.update(core_update(ClientUpdate::AvatarChanged(Some(
            entmoot_client_core::DecodedImage {
                width: 1,
                height: 1,
                frames: vec![entmoot_client_core::ImageFrame {
                    rgba: vec![0u8; 4].into(),
                    delay: std::time::Duration::ZERO,
                }],
            },
        ))));
        assert!(app.own_avatar.is_some());
        let _ = app.view(app.main_window);
        let _ = app.update(Message::RemoveAvatar);
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::SetAvatar { path: None }]
        ));
        let _ = app.update(core_update(ClientUpdate::AvatarChanged(None)));
        assert!(app.own_avatar.is_none());
    }

    #[test]
    fn thumbnails_load_for_the_open_channel_and_full_images_for_the_viewer() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let general = ChannelInfo {
            id: "general".into(),
            name: "general".into(),
            kind: ChannelKind::ChannelText as i32,
            ..ChannelInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(vec![general])));
        let photo = AttachmentInfo {
            id: "a1".into(),
            blob_hash: blob(1).to_string(),
            filename: "photo.jpg".into(),
            mime_type: "image/jpeg".into(),
            size_bytes: 3_000_000,
            width: Some(4000),
            height: Some(3000),
            thumb_hash: Some(blob(2).to_string()),
        };
        let notes = AttachmentInfo {
            id: "a2".into(),
            blob_hash: blob(3).to_string(),
            filename: "notes.txt".into(),
            mime_type: "text/plain".into(),
            size_bytes: 12,
            ..AttachmentInfo::default()
        };
        sent_commands(&mut rx);
        let _ = app.update(core_update(ClientUpdate::MessagesLoaded {
            channel_id: "general".into(),
            before_message_id: None,
            messages: vec![entmoot_proto::wire::ChatMessage {
                id: "m1".into(),
                channel_id: "general".into(),
                attachments: vec![photo.clone(), notes.clone()],
                ..Default::default()
            }],
            has_more: false,
        }));
        let load_requests = |sent: Vec<ClientCommand>| -> Vec<BlobHash> {
            sent.into_iter()
                .filter_map(|cmd| match cmd {
                    ClientCommand::LoadImage { hash } => Some(hash),
                    _ => None,
                })
                .collect()
        };
        // Only the image's thumbnail is fetched, once.
        assert_eq!(load_requests(sent_commands(&mut rx)), vec![blob(2)]);
        let _ = app.view(app.main_window);
        use std::time::Duration;
        let image = |delays_ms: &[u64]| entmoot_client_core::DecodedImage {
            width: 1,
            height: 1,
            frames: delays_ms
                .iter()
                .map(|ms| entmoot_client_core::ImageFrame {
                    rgba: vec![0u8; 4].into(),
                    delay: Duration::from_millis(*ms),
                })
                .collect(),
        };
        // An animated thumbnail plays inline, and an animated full image in the viewer.
        let _ = app.update(core_update(ClientUpdate::ImageLoaded {
            hash: blob(2),
            result: Ok(image(&[0, 80])),
        }));
        let tick = |app: &EntmootApp| app.connected.as_ref().unwrap().images.tick_interval();
        assert_eq!(tick(&app), Some(Duration::from_millis(80)));
        let _ = app.view(app.main_window);

        let _ = app.update(Message::OpenImageViewer(Box::new(photo)));
        assert_eq!(load_requests(sent_commands(&mut rx)), vec![blob(1)]);
        let _ = app.view(app.main_window);
        let _ = app.update(core_update(ClientUpdate::ImageLoaded {
            hash: blob(1),
            result: Ok(image(&[40, 60])),
        }));
        assert_eq!(tick(&app), Some(Duration::from_millis(40)));
        let later = Instant::now() + Duration::from_millis(50);
        let _ = app.update(Message::AnimationTick(later));
        assert_eq!(app.connected.as_ref().unwrap().animation_now, later);
        let _ = app.view(app.main_window);

        // Animations pause while no window has focus, wherever focus moves first.
        let popout = window::Id::unique();
        let _ = app.update(Message::WindowFocusChanged(popout, true));
        let _ = app.update(Message::WindowFocusChanged(app.main_window, false));
        assert!(!app.focused_windows.is_empty());
        let _ = app.update(Message::WindowFocusChanged(popout, false));
        assert!(app.focused_windows.is_empty());

        // Closing the viewer frees the full image but keeps the thumbnail.
        let _ = app.update(Message::CloseImageViewer);
        let conn = app.connected.as_ref().unwrap();
        assert!(conn.image_viewer.is_none());
        assert!(conn.images.get(&blob(1)).is_none());
        assert!(conn.images.get(&blob(2)).is_some());

        // Saving reports progress and where the file went.
        let _ = app.update(Message::SaveTargetChosen(
            Box::new(notes),
            Some(PathBuf::from("/tmp/notes.txt")),
        ));
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::SaveAttachment { attachment_id, .. }] if attachment_id == "a2"
        ));
        let _ = app.update(core_update(ClientUpdate::SaveFinished {
            attachment_id: "a2".into(),
            path: PathBuf::from("/tmp/notes.txt"),
        }));
        let _ = app.view(app.main_window);
        assert_eq!(
            app.connected.as_ref().unwrap().saves.get("a2"),
            Some(&SaveState::Saved(PathBuf::from("/tmp/notes.txt")))
        );
    }

    #[test]
    fn views_and_titles_render_for_grid_spotlight_popout_and_fullscreen() {
        let mut app = connected_app();
        let _ = app.update(watching(1));
        let _ = app.update(watching(2));
        let _ = app.update(watching(3));

        // Main window renders in Grid and Spotlight + Filmstrip modes.
        let _ = app.view(app.main_window);
        let _ = app.update(Message::SetVideoLayout(VideoLayout::Spotlight));
        assert_eq!(app.video_stage.spotlight_track, Some(1));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::SpotlightStream(3));
        assert_eq!(app.video_stage.spotlight_track, Some(3));
        let _ = app.update(Message::ToggleFilmstrip);
        let _ = app.view(app.main_window);

        // Popout window renders in Spotlight, Grid, and Fullscreen modes with a distinct title.
        let _ = app.update(Message::OpenPopoutWindow);
        let popout = app.popout_window.expect("popout should open");
        assert!(app.title(popout).contains("Entmoot"));
        assert_ne!(app.title(popout), app.title(app.main_window));
        let _ = app.view(app.main_window);
        let _ = app.view(popout);

        let _ = app.update(Message::SetVideoLayout(VideoLayout::Grid));
        let _ = app.view(popout);

        let _ = app.update(Message::ToggleStreamFullscreen(2));
        let _ = app.view(popout);
    }

    #[test]
    fn own_streams_can_be_hidden_and_shown_without_stopping() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let _ = app.update(joined_lounge());

        let self_id = app.connected.as_ref().unwrap().self_user.id.clone();
        let screen_info = VideoStreamInfo {
            video_track_id: 10,
            owner_user_id: self_id.clone(),
            owner_display_name: "Me".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };
        let cam_info = VideoStreamInfo {
            video_track_id: 20,
            owner_user_id: self_id,
            owner_display_name: "Me".into(),
            kind: VideoStreamKind::VideoStreamWebcam as i32,
            ..VideoStreamInfo::default()
        };
        let _ = app.update(core_update(ClientUpdate::ScreenShareStarted {
            info: screen_info.clone(),
            backend_label: "test".into(),
            preview: VideoFrameSlot::default(),
        }));
        let _ = app.update(core_update(ClientUpdate::WebcamStarted {
            info: cam_info.clone(),
            backend_label: "test".into(),
            preview: VideoFrameSlot::default(),
        }));
        let _ = app.update(core_update(ClientUpdate::VideoStreamsUpdated(vec![
            screen_info.clone(),
            cam_info.clone(),
        ])));
        let _ = app.update(core_update(ClientUpdate::StreamViewersUpdated {
            track_id: 10,
            user_ids: vec!["alice".into()],
        }));
        sent_commands(&mut rx);

        assert_eq!(
            app.active_video_tracks(),
            [
                (10, VideoStreamKind::VideoStreamScreen),
                (20, VideoStreamKind::VideoStreamWebcam),
            ]
        );
        assert!(app.find_video_slot(10).is_some());
        assert!(!app.connected.as_ref().unwrap().has_hidden_own_stream());

        // Enter spotlight + fullscreen on our screen share, and open popout.
        let _ = app.update(Message::SpotlightStream(10));
        let _ = app.update(Message::OpenPopoutWindow);
        let _ = app.update(Message::ToggleStreamFullscreen(10));
        assert!(app.fullscreen.is_some());
        assert!(app.popout_window.is_some());

        // Hide screen share: leaves fullscreen, moves spotlight to webcam, keeps stream live and
        // sends no stop command to the core.
        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 10,
            hidden: true,
        });
        assert!(sent_commands(&mut rx).is_empty());
        assert_eq!(app.fullscreen, None);
        assert_eq!(
            app.active_video_tracks(),
            [(20, VideoStreamKind::VideoStreamWebcam)]
        );
        assert_eq!(app.video_stage.spotlight_track, Some(20));
        assert!(app.find_video_slot(10).is_none());
        assert!(app.popout_window.is_some());
        let conn = app.connected.as_ref().unwrap();
        assert!(matches!(
            conn.screen_share,
            LocalVideoState::Live { hidden: true, .. }
        ));
        assert!(conn.has_hidden_own_stream());
        assert_eq!(conn.own_viewer_names(), Some(vec!["alice".into()]));
        let _ = app.view(app.main_window);

        // Hiding the remaining webcam closes the empty popout window.
        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 20,
            hidden: true,
        });
        assert!(app.active_video_tracks().is_empty());
        assert_eq!(app.popout_window, None);
        let _ = app.view(app.main_window);

        // Showing screen share brings its tile and slot back.
        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 10,
            hidden: false,
        });
        assert_eq!(
            app.active_video_tracks(),
            [(10, VideoStreamKind::VideoStreamScreen)]
        );
        assert!(app.find_video_slot(10).is_some());
        let _ = app.view(app.main_window);
    }

    #[test]
    fn closing_main_window_drops_actor_channel_for_clean_disconnect() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let _ = app.update(Message::ActorReady(tx));
        let _ = app.update(watching(7));
        let _ = app.update(Message::OpenPopoutWindow);
        assert!(app.popout_window.is_some());
        assert!(!app.shutting_down);

        let _ = app.update(Message::WindowClosed(app.main_window));
        assert!(app.shutting_down);
        assert!(app.cmd_tx.is_none());
        assert!(app.popout_window.is_none());
        assert!(
            matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)),
            "actor command channel must close immediately so QUIC CONNECTION_CLOSE is sent"
        );
    }

    #[test]
    fn dragging_voice_users_moves_them_or_joins_for_self() {
        let mut app = connected_app();
        let (tx, mut rx) = mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);

        let voice = |id: &str, name: &str| ChannelInfo {
            id: id.into(),
            name: name.into(),
            kind: ChannelKind::ChannelVoice as i32,
            ..ChannelInfo::default()
        };
        let user = |id: &str, name: &str, role: Role| UserInfo {
            id: id.into(),
            display_name: name.into(),
            role: role as i32,
            online: true,
            ..UserInfo::default()
        };
        {
            let conn = app.connected.as_mut().unwrap();
            conn.self_user = user("me", "Ada", Role::Admin);
            conn.channels = vec![voice("lounge", "Lounge"), voice("gaming", "Gaming")];
            conn.users = vec![
                user("me", "Ada", Role::Admin),
                user("bob", "Bob", Role::Member),
                user("olive", "Olive", Role::Owner),
            ];
            conn.active_voice_channel = Some("lounge".into());
            conn.voice_participants = vec![
                VoiceParticipant {
                    user_id: "me".into(),
                    display_name: "Ada".into(),
                    voice_track_id: 1,
                    ..VoiceParticipant::default()
                },
                VoiceParticipant {
                    user_id: "bob".into(),
                    display_name: "Bob".into(),
                    voice_track_id: 2,
                    ..VoiceParticipant::default()
                },
                VoiceParticipant {
                    user_id: "olive".into(),
                    display_name: "Olive".into(),
                    voice_track_id: 3,
                    ..VoiceParticipant::default()
                },
            ];
        }
        sent_commands(&mut rx);

        // Admin cannot drag an Owner.
        let _ = app.update(Message::VoiceUserDragStarted {
            user_id: "olive".into(),
            from_channel_id: "lounge".into(),
        });
        assert!(app.connected.as_ref().unwrap().voice_user_drag.is_none());

        // Dragging Bob onto Gaming sends MoveVoiceUser.
        let _ = app.update(Message::VoiceUserDragStarted {
            user_id: "bob".into(),
            from_channel_id: "lounge".into(),
        });
        let _ = app.update(Message::VoiceUserDragOver("gaming".into()));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::VoiceUserDropped);
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::MoveVoiceUser {
                user_id,
                target_channel_id,
            }] if user_id == "bob" && target_channel_id == "gaming"
        ));

        // Leaving the target channel before dropping cancels without sending a command.
        let _ = app.update(Message::VoiceUserDragStarted {
            user_id: "bob".into(),
            from_channel_id: "lounge".into(),
        });
        let _ = app.update(Message::VoiceUserDragOver("gaming".into()));
        let _ = app.update(Message::VoiceUserDragLeave("gaming".into()));
        let _ = app.update(Message::VoiceUserDropped);
        assert!(sent_commands(&mut rx).is_empty());

        // Dragging yourself onto another voice channel sends JoinVoice (works for Members too).
        app.connected.as_mut().unwrap().self_user.role = Role::Member as i32;
        assert!(!app.connected.as_ref().unwrap().can_move_voice_user("bob"));
        assert!(app.connected.as_ref().unwrap().can_move_voice_user("me"));
        let _ = app.update(Message::VoiceUserDragStarted {
            user_id: "me".into(),
            from_channel_id: "lounge".into(),
        });
        let _ = app.update(Message::VoiceUserDragOver("gaming".into()));
        let _ = app.update(Message::VoiceUserDropped);
        assert!(matches!(
            sent_commands(&mut rx).as_slice(),
            [ClientCommand::JoinVoice { channel_id }] if channel_id == "gaming"
        ));

        // MovedInVoice shows a toast naming who moved us and where.
        let _ = app.update(core_update(ClientUpdate::MovedInVoice {
            channel_id: "gaming".into(),
            by_user_id: "olive".into(),
        }));
        assert_eq!(
            app.status_toast.as_ref().map(|t| t.text.as_str()),
            Some("Olive moved you to Gaming.")
        );
    }
}
