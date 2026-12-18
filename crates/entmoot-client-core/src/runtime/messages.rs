//! Public IPC contract between the headless client actor and any UI frontend.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use entmoot_audio::{
    AudioAppSource, AudioDeviceInfo, MicTestSnapshot, SoundEffect, VoiceDspConfig,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::cert::CertFingerprint;
use entmoot_proto::invite::InviteUri;
use entmoot_proto::wire::{
    BanInfo, ChannelInfo, ChannelKind, ChatEvent, InviteInfo, ListMessagesResponse, NewAttachment,
    ReadStateInfo, Role, SearchMessagesResponse, SoundboardSoundInfo, UserInfo, VideoStreamInfo,
    VideoStreamKind, VoiceChannelParticipants, VoiceParticipant,
};
use entmoot_video::{CaptureTargetInfo, CaptureThumbnail, VideoCapabilities, WebcamDeviceInfo};

use crate::attachments::{DecodedImage, UploadId};
use crate::client::{ChannelChanges, MessagePage};
use crate::ptt::{PttKey, PttStatus};
use crate::storage::{ClientConfig, SavedInputMode, SavedServer};
#[cfg(feature = "self-update")]
use crate::update::UpdateStatus;
use crate::video::{
    ScreenShareConfig, StreamQuality, VideoFrameSlot, VideoTelemetrySnapshot, WebcamShareConfig,
};
use crate::voice::VoiceTelemetrySnapshot;

/// How we stopped being a member of a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Departure {
    /// We left, here or on another device.
    Left,
    /// An Admin or Owner removed us; a new invite brings us back.
    Removed,
    /// An Admin or Owner banned us; no invite brings us back until they lift the ban.
    Banned,
}

/// An invite that can still be used, as [`ClientUpdate::InvitesListed`] lists it.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedInvite {
    /// The invite as the server describes it.
    pub info: InviteInfo,
    /// The `entmoot://` URI joining with it, as [`ClientUpdate::InviteCreated`] gives one.
    pub uri: InviteUri,
}

/// Commands issued by the UI layer into the headless client actor.
#[derive(Debug, Clone)]
pub enum ClientCommand {
    /// Connect to a server via an `entmoot://` invite or saved-server URI, in the background (see
    /// [`ClientUpdate::Connecting`]). One connect runs at a time: a new one stops the last
    /// ([`ClientUpdate::ConnectCancelled`]). For a server being reconnected to (see
    /// [`ClientUpdate::ConnectionLost`]), tries again at once instead.
    Connect {
        /// Parsed target URI (with optional TOFU fingerprint and invite code).
        uri: InviteUri,
        /// Display name to advertise during authentication.
        display_name: String,
    },
    /// Stop connecting to the server at `host:port`. Answered with
    /// [`ClientUpdate::ConnectCancelled`], unless connecting already ended.
    CancelConnect {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
    },
    /// Disconnect cleanly from the active server (and leave voice if active).
    Disconnect,
    /// Leave the viewed server: we stop being a member (coming back needs a new invite), and it
    /// is removed from the saved servers. Answered with [`ClientUpdate::LeftServer`].
    LeaveServer,
    /// Remove a saved server without connecting to it, e.g. one that no longer exists. We stay a
    /// member; connecting again needs its address. Refused while connected to it. Answered with
    /// [`ClientUpdate::SavedServerRemoved`].
    RemoveSavedServer {
        /// The saved server's host.
        host: String,
        /// The saved server's UDP port.
        port: u16,
    },
    /// Join or switch to a voice channel and start full-duplex audio.
    JoinVoice {
        /// Target voice channel ID.
        channel_id: String,
    },
    /// Leave the active voice channel and stop OS audio capture/playback.
    LeaveVoice,
    /// Toggle local microphone mute (updates both audio engine and SFU).
    SetSelfMuted(bool),
    /// Toggle local deafen state (updates both audio engine and SFU).
    SetSelfDeafened(bool),
    /// Update Push-to-Talk key state (from global hotkey or in-app hold button).
    SetPttPressed(bool),
    /// Switch sender transmission gating mode (VAD / PTT / Open Mic) and persist it.
    SetSavedInputMode(SavedInputMode),
    /// Adjust VAD gate open threshold in dBFS (`-65.0..=-10.0`) and persist it.
    SetVadThresholdDbfs(f32),
    /// Change the preferred global Push-to-Talk key preset and rebind if in PTT mode.
    SetPttKey(PttKey),
    /// Adjust live Opus voice encoder bitrate (`16..=510` kbps) and persist preference.
    SetBitrateKbps(u32),
    /// Update sender voice DSP settings (HPF, AEC3, noise suppression, AGC2) and persist them.
    SetDspConfig(VoiceDspConfig),
    /// Select OS microphone device (`None` = system default) and restart active audio if needed.
    SetCaptureDevice(Option<String>),
    /// Select OS speaker/headset device (`None` = system default) and restart active audio if needed.
    SetPlaybackDevice(Option<String>),
    /// Enable or disable local notification sounds for voice and chat events, and persist it.
    SetSoundsEnabled(bool),
    /// Adjust local notification sound volume (`0.0..=1.0`) and persist it.
    SetSoundVolume(f32),
    /// Play a notification sound cue immediately at the configured volume (e.g. from Settings).
    PreviewSound(SoundEffect),
    /// Adjust server soundboard playback volume (`0.0..=1.0`) and persist it.
    SetSoundboardVolume(f32),
    /// Mute or unmute local playback of server soundboard clips and persist it.
    SetSoundboardMuted(bool),
    /// Upload an audio file (MP3, WAV, OGG, FLAC; max 10 seconds) to the viewed server's
    /// soundboard. Answered with [`ClientUpdate::SoundboardUploadFinished`].
    CreateSoundboardSound {
        /// Display name shown on the soundboard button.
        name: String,
        /// Emoji shown with the clip; empty for none.
        emoji: String,
        /// Path to the local audio file to decode and upload.
        path: PathBuf,
    },
    /// Rename a soundboard clip on the viewed server (uploader or Admin/Owner only). The new
    /// name arrives with the next [`ClientUpdate::SoundboardUpdated`].
    RenameSoundboardSound {
        /// Soundboard clip ID to rename.
        sound_id: String,
        /// New display name shown on the soundboard button.
        name: String,
    },
    /// Set the emoji of a soundboard clip on the viewed server, or remove it when `emoji` is
    /// empty (uploader or Admin/Owner only). The change arrives with the next
    /// [`ClientUpdate::SoundboardUpdated`].
    SetSoundboardSoundEmoji {
        /// Soundboard clip ID to change.
        sound_id: String,
        /// New emoji; empty removes it.
        emoji: String,
    },
    /// Delete a soundboard clip from the viewed server (uploader or Admin/Owner only).
    DeleteSoundboardSound {
        /// Soundboard clip ID to remove.
        sound_id: String,
    },
    /// Play a soundboard clip to everyone in the active voice channel.
    PlaySoundboardSound {
        /// Soundboard clip ID to trigger.
        sound_id: String,
    },
    /// Play one of the viewed server's soundboard clips to us alone, at the soundboard volume,
    /// in or out of a voice call. Plays even while the soundboard is muted, as it was asked for.
    PreviewSoundboardSound {
        /// Soundboard clip ID to preview.
        sound_id: String,
    },
    /// Re-enumerate available PipeWire / WASAPI audio input and output devices.
    RefreshDevices,
    /// Start local mic -> DSP -> VAD/PTT -> Opus -> speaker loopback test in Settings.
    StartMicTest,
    /// Stop local microphone loopback test.
    StopMicTest,
    /// Adjust a remote participant's linear playback volume (`0.0..=2.0`).
    SetTrackVolume {
        /// SFU-assigned track ID of the remote speaker.
        track_id: u32,
        /// Linear gain (`0.0..=2.0`, i.e. `0%..=200%`).
        volume: f32,
    },
    /// Locally mute or unmute a specific remote participant, or a watched stream's audio. The
    /// server stops sending a stream's audio while it is muted.
    SetTrackMuted {
        /// SFU-assigned track ID of the remote speaker or the stream's audio.
        track_id: u32,
        /// Local mute state.
        muted: bool,
    },
    /// Remove a member from the viewed server's voice channel they are in (Admin/Owner only;
    /// Admins cannot remove Owners).
    KickFromVoice {
        /// Who to remove.
        user_id: String,
    },
    /// Move a member from their current voice channel to `target_channel_id` on the viewed server
    /// (Admin/Owner only; Admins cannot move Owners).
    MoveVoiceUser {
        /// Who to move.
        user_id: String,
        /// Destination voice channel ID.
        target_channel_id: String,
    },
    /// Remove a member from the viewed server, banning them with `ban` (Admin/Owner only; Owners
    /// can remove anyone but themselves, Admins only Members).
    RemoveMember {
        /// Who to remove.
        user_id: String,
        /// Whether to ban them too, so no invite brings them back until they are unbanned.
        ban: bool,
    },
    /// Give a member of the viewed server another role (Admin/Owner only; Owners can give anyone
    /// but themselves any role, Admins only make Members into Admins).
    SetMemberRole {
        /// Whose role to change.
        user_id: String,
        /// Their new role.
        role: Role,
    },
    /// List the viewed server's usable invites (Admin/Owner only). Answered with
    /// [`ClientUpdate::InvitesListed`].
    ListInvites,
    /// Delete an invite of the viewed server so nobody can join with it any more (Admin/Owner
    /// only). Answered with [`ClientUpdate::InvitesListed`].
    RevokeInvite {
        /// The invite's code.
        code: String,
    },
    /// List the people banned from the viewed server (Admin/Owner only). Answered with
    /// [`ClientUpdate::BansListed`].
    ListBans,
    /// Lift a ban on the viewed server (Admin/Owner only). Answered with
    /// [`ClientUpdate::BansListed`].
    Unban {
        /// Who to unban.
        user_id: String,
    },
    /// Request the server to mint a new invite code (Admin/Owner only).
    CreateInvite {
        /// Role assigned to users redeeming the invite.
        role: Role,
        /// Maximum uses (`0` = unlimited).
        max_uses: u32,
        /// Optional lifetime in seconds (`0` = never expires).
        expires_in_secs: u64,
    },
    /// Create a new text or voice channel (Admin/Owner only).
    CreateChannel {
        /// Channel display name.
        name: String,
        /// Text or Voice channel kind.
        kind: ChannelKind,
        /// Voice bitrate cap in kbps (`0` = server default; ignored for text channels).
        bitrate_cap_kbps: u32,
    },
    /// Rename, re-cap or move a channel (Admin/Owner only).
    UpdateChannel {
        /// Target channel ID.
        channel_id: String,
        /// Fields to change.
        changes: ChannelChanges,
    },
    /// Delete a channel and all of its messages (Admin/Owner only).
    DeleteChannel {
        /// Target channel ID.
        channel_id: String,
    },
    /// Refresh channels and online user roster from the active server.
    RefreshState,
    /// Load a page of historical messages for a text channel.
    LoadMessages {
        /// Target text channel ID.
        channel_id: String,
        /// Which of its messages to load.
        page: MessagePage,
        /// Maximum number of messages to fetch (server clamps to `1..=100`).
        limit: u32,
    },
    /// Find messages by their words in every text channel of the viewed server. Answered by
    /// [`ClientUpdate::MessageSearchFinished`].
    SearchMessages {
        /// The words to find.
        query: String,
        /// The last message found so far, to find older ones (`None` = start from the newest).
        before_message_id: Option<String>,
        /// Maximum number of messages to find (server clamps to `1..=100`).
        limit: u32,
    },
    /// Send a new Markdown text message in a text channel.
    SendMessage {
        /// Target text channel ID.
        channel_id: String,
        /// Message text body (may be empty if the message attaches files).
        content: String,
        /// Optional parent message ID being replied to.
        reply_to_id: Option<String>,
        /// Uploaded files to attach (see [`ClientUpdate::UploadFinished`]).
        attachments: Vec<NewAttachment>,
    },
    /// Upload files to attach to the next message in a text channel. Each is reported with
    /// [`ClientUpdate::UploadStarted`] and then finished or failed.
    AttachFiles {
        /// Text channel the files are for.
        channel_id: String,
        /// Files to upload.
        paths: Vec<PathBuf>,
    },
    /// Attach what the clipboard holds: files copied in a file manager are reported with
    /// [`ClientUpdate::FilesPasted`], to be attached with [`Self::AttachFiles`]; otherwise its
    /// image is uploaded as a PNG file, like [`Self::AttachFiles`]. Does nothing if the
    /// clipboard holds neither.
    AttachClipboard {
        /// Text channel the files or image are for.
        channel_id: String,
    },
    /// Stop an upload that is still running.
    CancelUpload {
        /// The upload, from [`ClientUpdate::UploadStarted`].
        upload_id: UploadId,
    },
    /// Fetch an image blob (an attachment or its thumbnail) and decode it for display; answered
    /// with [`ClientUpdate::ImageLoaded`].
    LoadImage {
        /// The image's blob.
        hash: BlobHash,
    },
    /// Save an attachment's file to disk.
    SaveAttachment {
        /// The attachment, to name it in progress updates.
        attachment_id: String,
        /// Its blob.
        hash: BlobHash,
        /// Where to save it; a file already there is replaced.
        dest: PathBuf,
    },
    /// Rename us to `display_name` (trimmed; 1 to 32 characters) on every server: it is saved
    /// with the profile, set on the servers we are connected to, and sent when connecting to
    /// others. Answered with [`ClientUpdate::DisplayNameChanged`], or [`ClientUpdate::Error`]
    /// for a name of another length.
    SetDisplayName(String),
    /// Use the middle square of the image at `path` as our avatar on every server, or remove
    /// our avatar with `None`. It is saved with the profile, and set on each server we connect
    /// to from then on. Answered with [`ClientUpdate::AvatarChanged`].
    SetAvatar {
        /// A PNG, JPEG, GIF or WebP image.
        path: Option<PathBuf>,
    },
    /// Use the middle square of the image at `path` as the viewed server's avatar, or remove
    /// it with `None` (Admin/Owner only). The server broadcasts the change as
    /// [`ClientUpdate::ServerAvatarUpdated`].
    SetServerAvatar {
        /// A PNG, JPEG, GIF or WebP image.
        path: Option<PathBuf>,
    },
    /// Edit one of the local user's existing messages.
    EditMessage {
        /// Target message ID.
        message_id: String,
        /// Updated message text body.
        content: String,
    },
    /// Soft-delete a message (own message or Admin/Owner moderation).
    DeleteMessage {
        /// Target message ID.
        message_id: String,
    },
    /// Toggle an emoji reaction on a message.
    ToggleReaction {
        /// Target message ID.
        message_id: String,
        /// Unicode emoji string.
        emoji: String,
    },
    /// Persist the local user's latest read message ID for a text channel.
    MarkRead {
        /// Target text channel ID.
        channel_id: String,
        /// ULID of the latest read message.
        last_read_message_id: String,
    },
    /// Re-enumerate OS screen capture targets (Windows WGC) and per-app audio capture sources.
    RefreshVideoSources,
    /// Re-enumerate OS screen capture targets and audio sources, and capture preview thumbnails
    /// for the Share Screen picker.
    RefreshShareSources,
    /// Open OS screen/window capture and begin publishing a live video (+ optional audio) stream.
    StartScreenShare(ScreenShareConfig),
    /// Stop the local user's active screen/game stream.
    StopScreenShare,
    /// Adjust live target video bitrate in kbps for the active outgoing screen share.
    SetScreenShareBitrateKbps(u32),
    /// Save the resolution, framerate and bitrate for screen shares or the camera. A live stream
    /// of that kind switches to the new bitrate at once; resolution and framerate apply from its
    /// next start.
    SetStreamQuality {
        /// Which outgoing stream the settings are for.
        kind: VideoStreamKind,
        /// The new settings.
        quality: StreamQuality,
    },
    /// Save whether the UI shows each stream's format, encoder, frame rates, bitrate and timings.
    SetShowStreamInfo(bool),
    /// Save whether the voice stage shows audio diagnostics (packet counts, xruns, RTT,
    /// uplink/downlink loss, and per-track codec, bitrate and jitter).
    SetShowAudioInfo(bool),
    /// Look for a new release now, answered with [`ClientUpdate::UpdateStatus`].
    #[cfg(feature = "self-update")]
    CheckForUpdates,
    /// Save whether to look for a new release at startup and every 12 hours. Turning it on
    /// checks at once when self-updates are enabled.
    SetCheckForUpdates(bool),
    /// Download and install the release the last check found, if this build can install it.
    /// The new version runs from the next start.
    #[cfg(feature = "self-update")]
    InstallUpdate,
    /// Open OS webcam capture and begin publishing a live webcam video stream.
    StartWebcam(WebcamShareConfig),
    /// Stop the local user's active webcam stream.
    StopWebcam,
    /// Select OS webcam device (`None` = system default) and restart active webcam if live.
    SetWebcamDevice(Option<String>),
    /// Opt in to watching an active remote video stream (and optional paired game/app audio).
    WatchVideoStream {
        /// SFU-assigned video track ID of the remote stream.
        track_id: u32,
        /// Whether to also receive the stream's paired stereo Opus audio track.
        include_audio: bool,
    },
    /// Stop watching a remote video stream (releases decoder and unsubscribes on the SFU).
    StopWatchingVideoStream {
        /// SFU-assigned video track ID of the remote stream.
        track_id: u32,
    },
    /// Configure automatic ducking of screen/game audio while friends are speaking.
    SetStreamDucking {
        /// Enable or disable voice ducking on screen audio tracks.
        enabled: bool,
        /// Linear attenuation gain while friends speak (`0.05..=1.0`).
        gain: f32,
    },
}

/// State transitions and live snapshots emitted by the headless client actor to the UI.
#[derive(Debug, Clone)]
pub enum ClientUpdate {
    /// What is known about app updates changed.
    #[cfg(feature = "self-update")]
    UpdateStatus(UpdateStatus),
    /// Initial persisted config and Ed25519 identity loaded on startup.
    ProfileLoaded {
        /// Loaded client preferences and saved servers.
        config: ClientConfig,
        /// Short hex prefix of the client's Ed25519 public key for identity display.
        public_key_short: String,
    },
    /// Available OS audio input and output devices enumerated from PipeWire / WASAPI.
    DevicesUpdated(Vec<AudioDeviceInfo>),
    /// Status update for global OS Push-to-Talk hotkey registration.
    PttStatusChanged(PttStatus),
    /// Live Push-to-Talk pressed/released indicator for UI feedback.
    PttPressedChanged(bool),
    /// Local microphone loopback test started, stopped, or emitted a 20 Hz level sample.
    MicTestUpdate {
        /// True while the local loopback test is running.
        running: bool,
        /// Latest post-DSP RMS, dBFS, and gate state.
        snapshot: MicTestSnapshot,
    },
    /// QUIC connection + Ed25519 handshake with the server at `host:port` is in progress. Ends
    /// with [`Self::Connected`], [`Self::ConnectFailed`] or [`Self::ConnectCancelled`].
    Connecting {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
    },
    /// Connecting to the server at `host:port` failed: a [`ClientCommand::Connect`] failed, or
    /// we gave up reconnecting to it after its connection dropped (see [`Self::ConnectionLost`]).
    ConnectFailed {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
        /// Why, in a few words, such as `Timed out` or `Certificate rejected`.
        reason: String,
    },
    /// We stopped connecting to the server at `host:port`: as asked with
    /// [`ClientCommand::CancelConnect`], or to connect to another server.
    ConnectCancelled {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
    },
    /// Authenticated to a server with initial channels and member roster.
    Connected {
        /// Server display name.
        server_name: String,
        /// BLAKE3 hash of the server's avatar blob, if set.
        server_avatar_hash: Option<String>,
        /// Connected host.
        host: String,
        /// Connected UDP port.
        port: u16,
        /// Verified leaf TLS certificate SHA-256 fingerprint.
        server_fingerprint: CertFingerprint,
        /// Authenticated user's own profile.
        self_user: UserInfo,
        /// Initial channel list.
        channels: Vec<ChannelInfo>,
        /// Initial user roster with live presence.
        users: Vec<UserInfo>,
        /// Initial per-channel read markers for unread badge computation.
        read_states: Vec<ReadStateInfo>,
        /// Who is in each occupied voice channel.
        voice_channels: Vec<VoiceChannelParticipants>,
        /// Soundboard clips available on this server.
        soundboard_sounds: Vec<SoundboardSoundInfo>,
        /// Updated list of saved server bookmarks.
        saved_servers: Vec<SavedServer>,
    },
    /// The connection to the server at `host:port` dropped unexpectedly. The client reconnects
    /// in the background ([`Self::Reconnecting`] before each attempt) and then sends
    /// [`Self::Connected`] for the viewed server, and rejoins the voice call it was in, if any,
    /// with [`Self::VoiceJoined`]. If it gives up, it sends [`Self::ConnectFailed`], then
    /// [`Self::Disconnected`] for the viewed server, or [`Self::VoiceLeft`] for the background
    /// call's server.
    ConnectionLost {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
    },
    /// A reconnect attempt to the server at `host:port` is starting.
    Reconnecting {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
        /// `1` for the first attempt after the connection dropped.
        attempt: u32,
    },
    /// Disconnected from the viewed server.
    Disconnected,
    /// We left a server, here or on another device, or were removed from it, and are
    /// disconnected from it: after [`Self::Disconnected`] for the viewed server, or
    /// [`Self::VoiceLeft`] for one kept for a voice call.
    LeftServer {
        /// The server's name.
        server_name: String,
        /// The saved servers, without that one.
        saved_servers: Vec<SavedServer>,
        /// Whether we left or were removed.
        departure: Departure,
    },
    /// A saved server was removed with [`ClientCommand::RemoveSavedServer`].
    SavedServerRemoved {
        /// The removed server's name.
        server_name: String,
        /// The saved servers, without that one.
        saved_servers: Vec<SavedServer>,
    },
    /// Updated channel list (refreshed, or pushed by the server after any channel change).
    ChannelsUpdated(Vec<ChannelInfo>),
    /// A channel this client asked for was created.
    ChannelCreated(ChannelInfo),
    /// Updated member roster.
    UsersUpdated(Vec<UserInfo>),
    /// One member came online, went offline, joined the server or changed their profile; replaces
    /// (or adds) the member with that ID.
    UserUpdated(UserInfo),
    /// A member left the server; removes them from the member list.
    MemberLeft {
        /// Who left.
        user_id: String,
    },
    /// Joined a voice channel and started the full-duplex audio engine.
    VoiceJoined {
        /// Joined voice channel ID.
        channel_id: String,
        /// SFU-assigned voice track ID for the local user.
        assigned_track_id: u32,
        /// Current participants in the voice room.
        participants: Vec<VoiceParticipant>,
        /// Currently active screen/webcam streams in the joined voice room.
        active_streams: Vec<VideoStreamInfo>,
        /// User IDs the SFU reported as speaking at join time.
        active_speakers: Vec<String>,
        /// Opus bitrate our voice is sent at: the preferred one, lowered to the channel's cap.
        bitrate_kbps: u32,
    },
    /// The bitrate our voice is sent at changed, because the preferred bitrate or the voice
    /// channel's cap changed.
    VoiceBitrateChanged(u32),
    /// Participant joined, left, or updated mute/deafen state in the active voice room.
    VoiceParticipantsUpdated(Vec<VoiceParticipant>),
    /// Someone joined, left, muted or deafened in any voice channel, joined or not; replaces that
    /// channel's participant list (empty once nobody is left).
    VoiceChannelParticipantsUpdated(VoiceChannelParticipants),
    /// The SFU's set of participants speaking in the active voice room changed (sorted user IDs).
    ActiveSpeakersUpdated(Vec<String>),
    /// Active video streams in the joined voice room changed (started or stopped).
    VideoStreamsUpdated(Vec<VideoStreamInfo>),
    /// Who is watching one of our own streams: sent empty when it starts, then on every change.
    StreamViewersUpdated {
        /// Our stream's video track ID.
        track_id: u32,
        /// Sorted user IDs of the viewers.
        user_ids: Vec<String>,
    },
    /// Left the active voice channel.
    VoiceLeft,
    /// An admin removed us from our voice channel; [`Self::VoiceLeft`] follows right after.
    KickedFromVoice {
        /// The channel we were removed from.
        channel_id: String,
        /// The admin or owner who removed us.
        by_user_id: String,
    },
    /// An admin moved us to another voice channel; [`Self::VoiceJoined`] for that channel came
    /// just before.
    MovedInVoice {
        /// The channel we were moved to.
        channel_id: String,
        /// The admin or owner who moved us.
        by_user_id: String,
    },
    /// We had not spoken for the server's AFK timeout, so we moved to its AFK channel;
    /// [`Self::VoiceJoined`] for that channel came just before.
    MovedToAfk {
        /// The AFK channel's name.
        channel_name: String,
        /// How long we had not spoken.
        idle: Duration,
    },
    /// Periodic 20 Hz speaking-level and jitter telemetry while in voice.
    VoiceTelemetry(VoiceTelemetrySnapshot),
    /// Periodic live video publish and watched-stream telemetry while in voice.
    VideoTelemetry(VideoTelemetrySnapshot),
    /// Available OS capture targets, webcams, per-app audio sources, and probed video codecs.
    VideoSourcesUpdated {
        /// Direct capture targets (monitors/windows on Windows; empty on Linux XDG Portal).
        capture_targets: Vec<CaptureTargetInfo>,
        /// Available OS webcam devices (Media Foundation on Windows; PipeWire / V4L2 on Linux).
        webcam_devices: Vec<WebcamDeviceInfo>,
        /// Selectable system loopback and per-application audio sources.
        app_audio_sources: Vec<AudioAppSource>,
        /// Probed local video encoder and decoder capabilities.
        capabilities: VideoCapabilities,
    },
    /// Preview RGBA thumbnails for selectable capture targets (keyed by [`CaptureTargetInfo::id`]),
    /// emitted after [`ClientCommand::RefreshShareSources`].
    CaptureThumbnails(HashMap<String, CaptureThumbnail>),
    /// Local screen share started successfully and is publishing to the SFU.
    ScreenShareStarted {
        /// SFU stream descriptor assigned to the local screen share.
        info: VideoStreamInfo,
        /// Human-readable encoder backend label (e.g. `"av1_vaapi (VA-API)"`).
        backend_label: String,
        /// Downscaled NV12 frames of the local capture for a self-preview; the UI renders
        /// directly from it.
        preview: VideoFrameSlot,
    },
    /// User dismissed or cancelled the OS screen picker without starting a stream.
    ScreenShareCancelled,
    /// Whether a previously shared screen or window is remembered, so the next share starts
    /// without the OS source picker (Linux ScreenCast portal). Also see
    /// [`ClientConfig::screen_share_restore_token`].
    ScreenShareSourceRemembered(bool),
    /// Local screen share stopped.
    ScreenShareStopped,
    /// Local webcam stream started successfully and is publishing to the SFU.
    WebcamStarted {
        /// SFU stream descriptor assigned to the local webcam stream.
        info: VideoStreamInfo,
        /// Human-readable encoder backend label (e.g. `"h264_amf (AMF)"`).
        backend_label: String,
        /// Downscaled NV12 frames of the local camera for a self-preview.
        preview: VideoFrameSlot,
    },
    /// User denied or cancelled the OS camera permission dialog without starting a stream.
    WebcamCancelled,
    /// Local webcam stream stopped.
    WebcamStopped,
    /// Our own stream of this kind was stopped because the shared window was closed or the camera
    /// went away. Follows its [`Self::ScreenShareStopped`] or [`Self::WebcamStopped`].
    StreamSourceClosed(VideoStreamKind),
    /// Started watching a remote video stream; UI renders directly from `frame_slot`.
    VideoStreamWatching {
        /// SFU-assigned video track ID.
        track_id: u32,
        /// Double-buffered NV12 decoded frame slot for the `wgpu` shader widget.
        frame_slot: VideoFrameSlot,
    },
    /// Stopped watching a remote video stream (manually or because the publisher stopped).
    VideoStreamUnwatched {
        /// SFU-assigned video track ID.
        track_id: u32,
    },
    /// Server minted a shareable `entmoot://` invite URI.
    InviteCreated {
        /// Ready-to-share TOFU-pinned invite URI.
        uri: InviteUri,
    },
    /// The viewed server's usable invites, newest first, after [`ClientCommand::ListInvites`]
    /// or [`ClientCommand::RevokeInvite`].
    InvitesListed(Vec<ListedInvite>),
    /// The people banned from the viewed server, most recently banned first, after
    /// [`ClientCommand::ListBans`] or [`ClientCommand::Unban`].
    BansListed(Vec<BanInfo>),
    /// A [`ClientCommand::LoadMessages`] finished.
    MessagesLoaded {
        /// The text channel.
        channel_id: String,
        /// The page that was asked for.
        page: MessagePage,
        /// The page of messages, or why it could not be loaded.
        result: Result<ListMessagesResponse, String>,
    },
    /// A [`ClientCommand::SearchMessages`] finished.
    MessageSearchFinished {
        /// The words that were searched for.
        query: String,
        /// Where the search went on from (`None` = the newest message).
        before_message_id: Option<String>,
        /// The messages found, newest first, or why the search failed.
        result: Result<SearchMessagesResponse, String>,
    },
    /// Real-time text chat event broadcast by the server.
    ChatEvent(ChatEvent),
    /// [`ClientCommand::AttachClipboard`] found files copied in a file manager. Attach them with
    /// [`ClientCommand::AttachFiles`].
    FilesPasted {
        /// Text channel the files are for.
        channel_id: String,
        /// The copied files and folders.
        paths: Vec<PathBuf>,
    },
    /// A file to attach to the next message in a channel started uploading.
    UploadStarted {
        /// Names the upload in later updates.
        upload_id: UploadId,
        /// Text channel the file is for.
        channel_id: String,
        /// The file's name.
        filename: String,
        /// The file's size.
        size_bytes: u64,
    },
    /// Bytes of an upload sent so far, reported now and then.
    UploadProgress {
        /// The upload.
        upload_id: UploadId,
        /// Bytes sent.
        sent_bytes: u64,
    },
    /// An upload is stored on the server and can be attached as `hash`.
    UploadFinished {
        /// The upload.
        upload_id: UploadId,
        /// The file's blob.
        hash: BlobHash,
    },
    /// An upload failed.
    UploadFailed {
        /// The upload.
        upload_id: UploadId,
        /// Why.
        error: String,
    },
    /// An image asked for with [`ClientCommand::LoadImage`] was decoded, or could not be.
    ImageLoaded {
        /// The image's blob.
        hash: BlobHash,
        /// The decoded image, or why it is unavailable.
        result: Result<DecodedImage, String>,
    },
    /// Bytes of an attachment being saved received so far, reported now and then.
    SaveProgress {
        /// The attachment.
        attachment_id: String,
        /// Bytes received.
        received_bytes: u64,
    },
    /// An attachment was saved.
    SaveFinished {
        /// The attachment.
        attachment_id: String,
        /// Where it was saved.
        path: PathBuf,
    },
    /// Saving an attachment failed.
    SaveFailed {
        /// The attachment.
        attachment_id: String,
        /// Why.
        error: String,
    },
    /// Our saved display name changed, after [`ClientCommand::SetDisplayName`] or connecting
    /// with another name.
    DisplayNameChanged(String),
    /// Our avatar: at startup if we have one, and after [`ClientCommand::SetAvatar`]. Servers
    /// show it as [`UserInfo::avatar_hash`].
    AvatarChanged(Option<DecodedImage>),
    /// A server's avatar was set or removed.
    ServerAvatarUpdated {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
        /// BLAKE3 hash of the new server avatar blob, or `None` once removed.
        avatar_hash: Option<String>,
        /// Updated saved server bookmarks with the new avatar hash.
        saved_servers: Vec<SavedServer>,
    },
    /// A saved server's previously cached avatar loaded from disk at startup.
    ServerAvatarCached {
        /// The server's host.
        host: String,
        /// The server's UDP port.
        port: u16,
        /// Decoded server avatar image.
        image: DecodedImage,
    },
    /// The viewed server's soundboard list changed; replaces the local list.
    SoundboardUpdated(Vec<SoundboardSoundInfo>),
    /// An upload initiated by [`ClientCommand::CreateSoundboardSound`] completed or failed.
    SoundboardUploadFinished {
        /// The created sound on success, or an error description on failure.
        result: Result<SoundboardSoundInfo, String>,
    },
    /// A soundboard clip was triggered in the active voice channel.
    SoundboardPlayed {
        /// ID of the soundboard clip being played.
        sound_id: String,
        /// User ID of the participant who triggered it.
        triggered_by_user_id: String,
    },
    /// Recoverable error message for inline UI notification.
    Error(String),
}
