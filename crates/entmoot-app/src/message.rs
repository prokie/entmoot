//! Elm messages and small UI mode/selection types passed between views and update handlers.

use std::fmt;
use std::path::PathBuf;
use std::time::Instant;

use entmoot_client_core::{
    ClientCommand, ClientUpdate, NoiseSuppressionMode, PttKey, SavedInputMode, SoundEffect,
    StreamQuality, UploadId,
};
use entmoot_proto::wire::{AttachmentInfo, ChannelKind, Role, VideoStreamKind};
use iced::keyboard;
use iced::widget::markdown;
use iced::window;
use tokio::sync::mpsc;

use crate::channel_dialog::ChannelDialogMsg;
use crate::channel_drag::DropEdge;
use crate::chat::{ParsedMarkdown, SelectionBlock};
use crate::emoji::EmojiTab;
use crate::share_dialog::ShareDialogMsg;
use crate::state::EmojiTarget;
use crate::tray::TrayEvent;
use crate::video_stage::VideoLayout;

/// An audio or webcam device entry shown in Settings pick lists (`id: None` = System Default).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DeviceOption {
    pub(crate) id: Option<String>,
    pub(crate) label: String,
}

impl DeviceOption {
    pub(crate) fn system_default() -> Self {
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

/// A page of the settings, picked from the list the sidebar shows while they are open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SettingsPage {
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
    pub(crate) const ALL: [Self; 5] = [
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
pub(crate) enum MenuPlace {
    Sidebar,
    Stage,
}

/// A voice participant's menu (profile, mute, kick), opened by right-clicking them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParticipantMenu {
    pub(crate) user_id: String,
    pub(crate) place: MenuPlace,
}

/// A page of the viewed server's settings, picked from the list the sidebar shows while they
/// are open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerSettingsPage {
    /// The server's avatar, address and certificate fingerprint.
    Overview,
    /// Everyone on the server and their roles, which Admins and Owners change here.
    Members,
    /// The server's soundboard clips: previewed, added and deleted here.
    Soundboard,
    /// The invites that can still be used, and the people banned (Admins and Owners).
    InvitesAndBans,
}

impl ServerSettingsPage {
    /// Every page, in the order the sidebar lists them.
    pub(crate) const ALL: [Self; 4] = [
        Self::Overview,
        Self::Members,
        Self::Soundboard,
        Self::InvitesAndBans,
    ];
}

/// Which main view fills the stage while connected to a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActiveStage {
    TextChat,
    VoiceStage,
}

/// Keys for the members suggested while an `@name` is typed in the composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MentionKey {
    /// Up: selects the suggestion above, wrapping around.
    Previous,
    /// Down: selects the suggestion below, wrapping around.
    Next,
    /// Tab (or Enter, through `SendChat`): completes the `@name` to the selected member.
    Accept,
}

/// An arrow key, moving the open emoji picker's highlight, or else (up and down) through the
/// mention suggestions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Arrow {
    Up,
    Down,
    Left,
    Right,
}

/// All Iced UI, subscription, and core-actor events processed by [`crate::EntmootApp::update`].
#[derive(Debug, Clone)]
pub(crate) enum Message {
    ActorReady(mpsc::UnboundedSender<ClientCommand>),
    /// Core actor exited after closing its QUIC sessions.
    ActorStopped,
    /// Safety timeout fired while waiting for the core actor to finish shutting down.
    ShutdownTimedOut,
    CoreUpdate(Box<ClientUpdate>),
    KeyboardEvent(keyboard::Event),
    WindowClosed(window::Id),
    /// The OS asked to close a window (its close button, `Alt+F4`). The main window hides in
    /// the tray while there is one; otherwise the window closes.
    WindowCloseRequested(window::Id),
    /// The tray icon asked to show the main window or to quit.
    #[cfg_attr(
        not(target_os = "windows"),
        allow(dead_code, reason = "only Windows has a tray icon so far")
    )]
    Tray(TrayEvent),
    ShowJoinView,
    /// Opens the settings at a page, or closes them if that page is open.
    ToggleSettings(SettingsPage),
    /// Shows a page of the open settings, picked in the sidebar.
    ShowSettingsPage(SettingsPage),
    /// Closes the settings (Done, or Esc).
    CloseSettings,
    DisplayNameChanged(String),
    /// Renames us to the typed display name on every server (Settings → Profile).
    SaveDisplayName,
    InviteUriChanged(String),
    ConnectSubmitted,
    ConnectSavedServer(usize),
    /// Stops connecting to the server at `host:port`.
    CancelConnect {
        host: String,
        port: u16,
    },
    DisconnectPressed,
    /// Tries to reconnect to the viewed server now, rather than after the current delay.
    RetryReconnect,
    /// Opens (`true`) or closes the viewed server's menu (invite, server settings, disconnect,
    /// leave).
    ShowServerMenu(bool),
    /// Opens the viewed server's settings at a page, or shows that page of the open ones.
    ShowServerSettings(ServerSettingsPage),
    /// Closes the viewed server's settings (Done, or Esc), back to the channel they covered.
    CloseServerSettings,
    /// The text filtering the list (members or clips) on the shown page of the viewed server's
    /// settings.
    ServerSettingsFilterChanged(String),
    /// Opens (`true`) or closes the dialog confirming that we leave the viewed server.
    ShowLeaveServer(bool),
    /// Opens a voice participant's menu, right-clicked in the sidebar or on the stage.
    OpenParticipantMenu(ParticipantMenu),
    /// Closes the voice participant menu.
    CloseParticipantMenu,
    /// Opens the profile card of the member with this user ID, or closes it (`None`).
    ShowProfile(Option<String>),
    /// Copies a member's public key, as hex, from their profile card.
    CopyMemberKey(String),
    /// Copies the TLS certificate fingerprint of the server we view, from its menu or settings.
    CopyServerFingerprint,
    /// Copies the address (`host:port`) of the server we view, from its settings.
    CopyServerAddress,
    /// Removes the member with this user ID from their voice channel (Admins and Owners).
    KickFromVoice(String),
    /// Gives a member another role (Admins and Owners). Making them an Owner asks first.
    SetMemberRole {
        user_id: String,
        role: Role,
    },
    /// Makes the member an Owner, as confirmed in its dialog.
    ConfirmMakeOwner,
    /// Closes that dialog without changing their role.
    CancelMakeOwner,
    /// Opens the dialog confirming that we remove the member with this user ID from the server,
    /// banning them with `ban`.
    AskRemoveMember {
        user_id: String,
        ban: bool,
    },
    /// Closes that dialog without removing them.
    CancelRemoveMember,
    /// Removes the member, as confirmed in its dialog.
    ConfirmRemoveMember,
    /// Picks how long invites made in Server Settings → Invites & Bans last, in seconds
    /// (`0` = forever).
    InviteExpiryPicked(u64),
    /// Copies the URI of an invite listed in Server Settings → Invites & Bans.
    CopyListedInvite(String),
    /// Revokes the invite with this code.
    RevokeInvite(String),
    /// Lifts the ban on the person with this user ID.
    Unban(String),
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
    /// An arrow key no text field took, or left or right whether one did: it moves the open
    /// emoji picker's highlight, or else (up and down) through the mention suggestions.
    ArrowKey(Arrow),
    /// Esc while connected: hides the mention suggestions. When a text field took it
    /// (`captured`, unfocusing itself), it also closes the image viewer over it and the emoji
    /// picker, whose search field has the focus while it is open; Esc that no field takes
    /// reaches them through [`Message::KeyboardEvent`] instead.
    EscapePressed {
        captured: bool,
    },
    LoadOlderMessages,
    /// Loads the messages after the older part shown of the selected channel.
    LoadNewerMessages,
    /// Back from an older part of the selected channel to its newest messages.
    JumpToPresent,
    /// Scrolls the timeline to the found message we jumped to.
    ScrollToJumpTarget,
    /// Ctrl+F (Cmd+F on macOS) in this window.
    SearchShortcut(window::Id),
    /// Opens the message search next to the chat.
    OpenSearch,
    CloseSearch,
    SearchInputChanged(String),
    /// Searches for the words typed.
    SubmitSearch,
    LoadMoreSearchResults,
    /// Shows a found message in its channel.
    OpenSearchResult {
        channel_id: String,
        message_id: String,
    },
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
    /// Copies a chat message's plain text to the clipboard.
    CopyMessageText(String),
    /// Copies the currently selected chat text to the clipboard.
    CopySelection(String),
    /// Updates or clears the active text selection inside a chat message block.
    ChatSelectionChanged {
        block: SelectionBlock,
        text: Option<String>,
    },
    /// Opens a chat message's right-click context menu.
    OpenMessageMenu(String),
    /// Closes the open chat message context menu.
    CloseMessageMenu,
    ToggleReactionPicker(String),
    ToggleReaction {
        message_id: String,
        emoji: String,
    },
    MarkdownLinkClicked(markdown::Uri),
    /// Result of opening a clicked chat link in the system browser.
    LinkOpenResult {
        url: String,
        error: Option<String>,
    },
    /// Opens the file picker to choose our avatar.
    PickAvatar,
    /// An image was chosen as our avatar (`None` if the dialog was cancelled).
    AvatarPicked(Option<PathBuf>),
    /// Removes our avatar.
    RemoveAvatar,
    /// Opens the file picker to choose the viewed server's avatar (Admin/Owner only).
    PickServerAvatar,
    /// An image was chosen as the server's avatar (`None` if the dialog was cancelled).
    ServerAvatarPicked(Option<PathBuf>),
    /// Removes the viewed server's avatar (Admin/Owner only).
    RemoveServerAvatar,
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
    /// Time to draw the next frame of what moves on screen: animated images, the soundboard's
    /// progress, and the pulsing status dots of servers we are connecting to.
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
    /// Opens (`true`) or closes the soundboard modal, which plays clips in our voice call.
    ShowSoundboard(bool),
    /// Updates the new soundboard clip name input.
    SoundboardNameChanged(String),
    /// Updates the soundboard clip filter.
    SoundboardFilterChanged(String),
    /// Opens the file picker to select an audio file for the soundboard.
    PickSoundboardFile,
    /// An audio file was selected for the soundboard (`None` if cancelled).
    SoundboardFilePicked(Option<PathBuf>),
    /// Uploads the chosen audio clip and adds it to the server soundboard.
    SubmitSoundboardSound,
    /// Deletes a soundboard clip from the server.
    DeleteSoundboardSound(String),
    /// Starts renaming a soundboard clip in Server Settings → Soundboard.
    StartRenameSoundboardSound(String),
    /// Updates the name typed for the soundboard clip being renamed.
    RenameSoundboardDraftChanged(String),
    /// Saves the typed name of the soundboard clip being renamed.
    SubmitRenameSoundboardSound,
    /// Stops renaming the soundboard clip, keeping its name.
    CancelRenameSoundboardSound,
    /// Opens the emoji picker for a soundboard clip's icon, a chat message's reactions or the
    /// composer, or closes it if it is open for that already.
    ToggleEmojiPicker(EmojiTarget),
    /// Shows a tab of the open emoji picker, clearing its search.
    EmojiTabPicked(EmojiTab),
    /// Updates the search typed into the open emoji picker.
    EmojiSearchChanged(String),
    /// Picks this emoji in the open emoji picker: a clip's icon (empty removes it), a reaction,
    /// or the end of the message being written.
    PickEmoji(String),
    /// Enter in the open emoji picker: picks its highlighted emoji.
    SubmitEmojiSearch,
    /// Highlights the emoji at this index of those the open emoji picker shows.
    EmojiHighlighted(usize),
    /// The open emoji picker's grid scrolled this far down.
    EmojiGridScrolled(f32),
    /// Closes the open emoji picker, clicked or scrolled outside.
    CloseEmojiPicker,
    /// Plays a soundboard clip to everyone in the active voice channel.
    PlaySoundboardSound(String),
    /// Plays a soundboard clip of the viewed server to us alone, in a call or not.
    PreviewSoundboardSound(String),
    /// Locally mutes or unmutes server soundboard playback.
    ToggleSoundboardMuted,
    /// Moves the soundboard volume slider; saved on release.
    SoundboardVolumeDragged(f32),
    /// Releases the soundboard volume slider, persisting it.
    SoundboardVolumeReleased,
    /// Saves new resolution, framerate and bitrate settings for screen shares or the camera.
    SetStreamQuality(VideoStreamKind, StreamQuality),
    /// Moves a stream bitrate slider; saved when it is released.
    StreamBitrateDragged(VideoStreamKind, u32),
    /// Releases a stream bitrate slider, saving the bitrate it was moved to.
    StreamBitrateReleased(VideoStreamKind),
    /// Shows or hides each stream's format, encoder, frame rates, bitrate and timings.
    ToggleStreamInfo,
    /// Shows or hides voice diagnostics (packet counts, xruns, RTT, uplink/downlink loss, and
    /// per-track codec, bitrate and jitter) in the voice stage.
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
    /// Pins or unpins the `Stream Stats` popover for a specific video tile.
    TogglePinStreamStats(u32),
    /// Dismisses any pinned `Stream Stats` popover.
    UnpinStreamStats,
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
    /// Makes a Member invite for 5 uses: lasting as picked in Server Settings while its Invites
    /// & Bans page is open, and for a day otherwise.
    CreateInvitePressed,
    /// Copies the invite URI and closes its card.
    CopyInvitePressed(String),
    /// Closes the invite card without copying.
    DismissInvite,
    DismissError,
}
