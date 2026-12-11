//! Async headless client actor coordinating QUIC sessions, live voice calls, local mic tests,
//! global Push-to-Talk hotkeys, and profile storage.
//!
//! Designed so any frontend (`entmoot-app` Iced GUI, CLI, or TUI) communicates exclusively via
//! [`ClientCommand`] and [`ClientUpdate`] channels without owning networking or audio internals.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use entmoot_audio::{
    AudioAppSource, AudioBackend, AudioDeviceInfo, AudioProfile, FrameDurationMode, InputMode,
    LocalMicTest, MicTestSnapshot, SoundEffect, SoundPlayer, StreamConfig, VoiceDspConfig,
    default_backend,
};
use entmoot_proto::blob::BlobHash;
use entmoot_proto::invite::{CertFingerprint, InviteUri};
use entmoot_proto::media::VideoCodecId;
use entmoot_proto::mention;
use entmoot_proto::wire::{
    AuthErrorCode, ChannelInfo, ChannelKind, ChatEvent, ChatMessage, NewAttachment, ReadStateInfo,
    Role, StartVideoStreamRequest, UserInfo, VideoStreamInfo, VideoStreamKind,
    VoiceChannelParticipants, VoiceParticipant, chat_event, voice_room_event,
};
use entmoot_video::{
    CaptureConfig, CaptureError, CaptureTargetInfo, CaptureThumbnail, FfmpegVideoEncoder,
    VideoCapabilities, VideoCaptureStream, VideoEncoder, VideoEncoderConfig, WebcamConfig,
    WebcamDeviceInfo, capture_target_thumbnails, list_capture_targets, list_webcam_devices,
    probe_capabilities, start_screen_capture, start_webcam_capture,
};
use rand::RngExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use crate::attachments::{
    Attachments, DecodedImage, IMAGE_CACHE_MAX_BYTES, UploadId, server_cache_dir, trim_image_cache,
};
use crate::avatar::{self, LocalAvatar};
use crate::client::{ChannelChanges, ClientError, ClientSession, ServerEvent};
use crate::identity::ClientIdentity;
use crate::ptt::{GlobalPttListener, PttKey, PttStatus};
use crate::storage::{ClientConfig, ClientProfileStore, SavedInputMode, SavedServer};
use crate::update::{self, UpdateStatus, Updater};
use crate::video::{
    AttachedStreamAudio, ScreenShareConfig, StreamQuality, VideoFrameSlot, VideoPublishEngine,
    VideoPublishStartParams, VideoTelemetrySnapshot, VideoViewerManager, WebcamShareConfig,
    capabilities_to_proto, compute_encode_dimensions, negotiate_codec_for_participants,
    participant_decoder_codecs, proto_codec_from_video,
};
use crate::voice::{VoiceCallEngine, VoiceEngineConfig, VoiceTelemetrySnapshot};

/// Commands issued by the UI layer into the headless client actor.
#[derive(Debug, Clone)]
pub enum ClientCommand {
    /// Connect to a server via an `entmoot://` invite or saved-server URI. For a server being
    /// reconnected to (see [`ClientUpdate::ConnectionLost`]), tries again at once instead.
    Connect {
        /// Parsed target URI (with optional TOFU fingerprint and invite code).
        uri: InviteUri,
        /// Display name to advertise during authentication.
        display_name: String,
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
    /// Locally mute or unmute a specific remote participant.
    SetTrackMuted {
        /// SFU-assigned track ID of the remote speaker.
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
        /// Optional ULID cursor to load messages strictly older than this ID.
        before_message_id: Option<String>,
        /// Maximum number of messages to fetch (server clamps to `1..=100`).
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
    /// Use the middle square of the image at `path` as our avatar on every server, or remove
    /// our avatar with `None`. It is saved with the profile, and set on each server we connect
    /// to from then on. Answered with [`ClientUpdate::AvatarChanged`].
    SetAvatar {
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
    /// Save whether the voice stage shows audio diagnostics (packet counts, xruns, RTT, jitter).
    SetShowAudioInfo(bool),
    /// Look for a new release now, answered with [`ClientUpdate::UpdateStatus`].
    CheckForUpdates,
    /// Save whether to look for a new release at startup and every 12 hours. Turning it on
    /// checks at once.
    SetCheckForUpdates(bool),
    /// Download and install the release the last check found, if this build can install it.
    /// The new version runs from the next start.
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
    /// QUIC connection + Ed25519 handshake is in progress.
    Connecting {
        /// Target `host:port`.
        target: String,
    },
    /// Authenticated to a server with initial channels and member roster.
    Connected {
        /// Server display name.
        server_name: String,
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
        /// Updated list of saved server bookmarks.
        saved_servers: Vec<SavedServer>,
    },
    /// The connection to the server at `host:port` dropped unexpectedly. The client reconnects
    /// in the background ([`Self::Reconnecting`] before each attempt) and then sends
    /// [`Self::Connected`] for the viewed server, and rejoins the voice call it was in, if any,
    /// with [`Self::VoiceJoined`]. If it gives up, it sends [`Self::Disconnected`] for the viewed
    /// server, or [`Self::VoiceLeft`] for the background call's server.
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
    /// Disconnected from the server.
    Disconnected {
        /// Optional human-readable disconnect reason.
        reason: Option<String>,
    },
    /// We left a server, here or on another device, and are disconnected from it: after
    /// [`Self::Disconnected`] for the viewed server, or [`Self::VoiceLeft`] for one kept for a
    /// voice call.
    LeftServer {
        /// The server's name.
        server_name: String,
        /// The saved servers, without that one.
        saved_servers: Vec<SavedServer>,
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
    /// Page of historical messages fetched for a text channel.
    MessagesLoaded {
        /// Channel whose messages were loaded.
        channel_id: String,
        /// Cursor that was queried (`None` = newest page).
        before_message_id: Option<String>,
        /// Messages in oldest-to-newest chronological order.
        messages: Vec<ChatMessage>,
        /// True when even older messages exist before the first item.
        has_more: bool,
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
    /// Our avatar: at startup if we have one, and after [`ClientCommand::SetAvatar`]. Servers
    /// show it as [`UserInfo::avatar_hash`].
    AvatarChanged(Option<DecodedImage>),
    /// Recoverable error message for inline UI notification.
    Error(String),
}

struct ActiveConnection {
    session: ClientSession,
    host: String,
    port: u16,
    /// Pinned TOFU SHA-256 fingerprint (`None` when connected via WebPKI CA validation).
    pinned_fingerprint: Option<CertFingerprint>,
    /// The server's channels, kept current from its pushes (for voice bitrate caps).
    channels: Vec<ChannelInfo>,
    /// Who is in each occupied voice channel, kept current from the server's pushes.
    voice_channels: Vec<VoiceChannelParticipants>,
    /// Our read markers, kept current as we mark channels read.
    read_states: Vec<ReadStateInfo>,
    voice: Option<ActiveVoice>,
    /// Uploads, image loads and saves on this connection.
    attachments: Attachments,
}

impl ActiveConnection {
    /// Opus bitrate to send voice at in `channel_id`: `preferred_kbps`, lowered to the channel's
    /// cap.
    fn voice_bitrate_kbps(&self, channel_id: &str, preferred_kbps: u32) -> u32 {
        let cap_kbps = self
            .channels
            .iter()
            .find(|c| c.id == channel_id)
            .map_or(0, |c| c.bitrate_cap_kbps);
        capped_voice_bitrate_kbps(preferred_kbps, cap_kbps)
    }

    /// Notes who is in a voice channel now.
    fn track_voice_channel(&mut self, occupants: &VoiceChannelParticipants) {
        self.voice_channels
            .retain(|c| c.channel_id != occupants.channel_id);
        if !occupants.participants.is_empty() {
            self.voice_channels.push(occupants.clone());
        }
    }

    /// Notes that we read `channel_id` up to `last_read_message_id`.
    fn track_read(&mut self, channel_id: String, last_read_message_id: String) {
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
struct Servers {
    /// The server the UI shows.
    viewed: Option<ActiveConnection>,
    /// The server of a voice call that continues while the UI shows another server. It is
    /// closed once that call ends.
    background: Option<ActiveConnection>,
    /// The viewed server, while reconnecting to it after its connection dropped (`viewed` is
    /// then `None`).
    viewed_reconnect: Option<Reconnect>,
    /// The background call's server, while reconnecting to it (`background` is then `None`).
    background_reconnect: Option<Reconnect>,
}

/// One of the [`Servers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Viewed,
    Background,
}

impl Servers {
    fn take(&mut self, slot: Slot) -> Option<ActiveConnection> {
        match slot {
            Slot::Viewed => self.viewed.take(),
            Slot::Background => self.background.take(),
        }
    }

    fn get_mut(&mut self, slot: Slot) -> Option<&mut ActiveConnection> {
        match slot {
            Slot::Viewed => self.viewed.as_mut(),
            Slot::Background => self.background.as_mut(),
        }
    }

    /// The connection we are in voice on.
    fn voice_server(&self) -> Option<&ActiveConnection> {
        self.background
            .iter()
            .chain(&self.viewed)
            .find(|c| c.voice.is_some())
    }

    /// The connection we are in voice on.
    fn voice_server_mut(&mut self) -> Option<&mut ActiveConnection> {
        self.background
            .iter_mut()
            .chain(&mut self.viewed)
            .find(|c| c.voice.is_some())
    }

    fn voice(&self) -> Option<&ActiveVoice> {
        self.voice_server().and_then(|c| c.voice.as_ref())
    }

    fn voice_mut(&mut self) -> Option<&mut ActiveVoice> {
        self.voice_server_mut().and_then(|c| c.voice.as_mut())
    }

    fn reconnect_mut(&mut self, slot: Slot) -> &mut Option<Reconnect> {
        match slot {
            Slot::Viewed => &mut self.viewed_reconnect,
            Slot::Background => &mut self.background_reconnect,
        }
    }

    /// The slot whose server we are reconnecting to that matches `pred`.
    fn reconnect_slot(&self, pred: impl Fn(&Reconnect) -> bool) -> Option<Slot> {
        if self.viewed_reconnect.as_ref().is_some_and(&pred) {
            Some(Slot::Viewed)
        } else if self.background_reconnect.as_ref().is_some_and(&pred) {
            Some(Slot::Background)
        } else {
            None
        }
    }

    /// Whether we are connected, or reconnecting, to the server at `host:port`.
    fn holds(&self, host: &str, port: u16) -> bool {
        [&self.viewed, &self.background]
            .into_iter()
            .flatten()
            .any(|c| c.host == host && c.port == port)
            || self.reconnect_slot(|r| r.is(host, port)).is_some()
    }
}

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

/// A server whose connection dropped, being reconnected to by a background task. Dropping it
/// stops the task.
struct Reconnect {
    /// Tells this reconnect's result from that of one it replaced.
    id: u64,
    /// Invite-free address with the pinned fingerprint, if any.
    uri: InviteUri,
    server_name: String,
    /// The voice channel to rejoin once reconnected.
    voice_channel_id: Option<String>,
    task: JoinHandle<()>,
}

impl Reconnect {
    fn is(&self, host: &str, port: u16) -> bool {
        self.uri.host == host && self.uri.port == port
    }
}

impl Drop for Reconnect {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The end of a [`Reconnect`]: a new session, or the error that made it give up.
struct ReconnectDone {
    id: u64,
    result: Result<ClientSession, ClientError>,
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
                host: uri.host.clone(),
                port: uri.port,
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

/// The next event from `conn`; never, without a connection.
async fn next_server_event(conn: Option<&mut ActiveConnection>) -> Option<ServerEvent> {
    match conn {
        Some(conn) => conn.session.next_event().await,
        None => std::future::pending().await,
    }
}

struct ActiveVoice {
    channel_id: String,
    assigned_track_id: u32,
    /// Opus bitrate the voice engine sends at.
    bitrate_kbps: u32,
    participants: Vec<VoiceParticipant>,
    active_streams: Vec<VideoStreamInfo>,
    track_volumes: HashMap<u32, f32>,
    track_mutes: HashMap<u32, bool>,
    /// Maps watched `video_track_id` -> optional paired `audio_track_id` for cleanup on unwatch.
    watched_audio_tracks: HashMap<u32, u32>,
    engine: VoiceCallEngine,
    screen_publisher: Option<(VideoStreamInfo, VideoPublishEngine)>,
    webcam_publisher: Option<(VideoStreamInfo, VideoPublishEngine)>,
    video_viewers: VideoViewerManager,
    /// The engine's speech frame count when we last looked (see
    /// [`ActorState::move_to_afk_if_idle`]).
    speech_frames_seen: u64,
    /// When we last spoke, or joined this channel.
    last_spoke: Instant,
}

impl ActiveVoice {
    fn shutdown(mut self) {
        for stream in LocalStream::ALL {
            if let Some((_, publisher)) = self.publisher_mut(stream).take() {
                publisher.stop();
            }
        }
        self.video_viewers.stop();
        self.engine.stop();
    }

    /// Our publisher for `stream` and its SFU descriptor, while it is live.
    fn publisher_mut(
        &mut self,
        stream: LocalStream,
    ) -> &mut Option<(VideoStreamInfo, VideoPublishEngine)> {
        match stream {
            LocalStream::Screen => &mut self.screen_publisher,
            LocalStream::Webcam => &mut self.webcam_publisher,
        }
    }

    /// Our publisher whose SFU stream is `track_id`, if any.
    fn own_publisher(&self, track_id: u32) -> Option<&VideoPublishEngine> {
        [&self.screen_publisher, &self.webcam_publisher]
            .into_iter()
            .flatten()
            .find(|(info, _)| info.video_track_id == track_id)
            .map(|(_, publisher)| publisher)
    }

    /// Stops and removes our publisher whose SFU stream is `track_id`, returning which one.
    fn stop_own_publisher(&mut self, track_id: u32) -> Option<LocalStream> {
        for stream in LocalStream::ALL {
            let slot = self.publisher_mut(stream);
            if slot
                .as_ref()
                .is_some_and(|(info, _)| info.video_track_id == track_id)
                && let Some((_, publisher)) = slot.take()
            {
                publisher.stop();
                return Some(stream);
            }
        }
        None
    }
}

/// One of our own outgoing video streams. A user publishes at most one of each at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalStream {
    Screen,
    Webcam,
}

impl LocalStream {
    const ALL: [Self; 2] = [Self::Screen, Self::Webcam];

    const fn wire_kind(self) -> VideoStreamKind {
        match self {
            Self::Screen => VideoStreamKind::VideoStreamScreen,
            Self::Webcam => VideoStreamKind::VideoStreamWebcam,
        }
    }

    /// Lower-case name for logs and error messages.
    const fn noun(self) -> &'static str {
        match self {
            Self::Screen => "screen share",
            Self::Webcam => "webcam",
        }
    }

    /// Name of its capture source, for error messages.
    const fn capture_name(self) -> &'static str {
        match self {
            Self::Screen => "Screen capture",
            Self::Webcam => "Webcam capture",
        }
    }

    fn started(
        self,
        info: VideoStreamInfo,
        backend_label: String,
        preview: VideoFrameSlot,
    ) -> ClientUpdate {
        match self {
            Self::Screen => ClientUpdate::ScreenShareStarted {
                info,
                backend_label,
                preview,
            },
            Self::Webcam => ClientUpdate::WebcamStarted {
                info,
                backend_label,
                preview,
            },
        }
    }

    const fn stopped(self) -> ClientUpdate {
        match self {
            Self::Screen => ClientUpdate::ScreenShareStopped,
            Self::Webcam => ClientUpdate::WebcamStopped,
        }
    }

    const fn cancelled(self) -> ClientUpdate {
        match self {
            Self::Screen => ClientUpdate::ScreenShareCancelled,
            Self::Webcam => ClientUpdate::WebcamCancelled,
        }
    }
}

/// Encoder and stream settings for a [`LocalStream`], taken from its share config and clamped
/// to that kind's limits.
struct PublishSettings {
    stream: LocalStream,
    /// Bounding box for the encoded size (`0` keeps the capture size).
    max_width: u32,
    /// See [`Self::max_width`].
    max_height: u32,
    fps_num: u32,
    bitrate_kbps: u32,
    gop_secs: u32,
    /// `None` picks the best probed codec.
    codec: Option<VideoCodecId>,
    chroma_444: bool,
    prefer_hardware: bool,
    /// Screen shares only: app or system audio source to publish with the video.
    audio_source_id: Option<String>,
    audio_bitrate_kbps: u32,
}

impl PublishSettings {
    fn screen(config: &ScreenShareConfig) -> Self {
        Self {
            stream: LocalStream::Screen,
            max_width: config.target_width,
            max_height: config.target_height,
            fps_num: config.fps_num.clamp(1, 240),
            bitrate_kbps: config.bitrate_kbps.clamp(200, 150_000),
            gop_secs: config.gop_secs.clamp(1, 10),
            codec: config.codec,
            chroma_444: config.chroma_444,
            prefer_hardware: config.prefer_hardware,
            audio_source_id: config.audio_source_id.clone(),
            audio_bitrate_kbps: config.audio_bitrate_kbps.clamp(64, 510),
        }
    }

    fn webcam(config: &WebcamShareConfig) -> Self {
        Self {
            stream: LocalStream::Webcam,
            max_width: config.target_width,
            max_height: config.target_height,
            fps_num: config.fps_num.clamp(1, 60),
            bitrate_kbps: config.bitrate_kbps.clamp(200, 25_000),
            gop_secs: config.gop_secs.clamp(1, 10),
            codec: config.codec,
            chroma_444: false,
            prefer_hardware: config.prefer_hardware,
            audio_source_id: None,
            audio_bitrate_kbps: 0,
        }
    }
}

/// Our avatar's background work, finished.
enum AvatarEvent {
    /// The image picked with [`ClientCommand::SetAvatar`] was made into our avatar, or could not
    /// be.
    Made {
        /// Which [`ClientCommand::SetAvatar`] it was for (see [`ActorState::avatar_request`]).
        request: u64,
        result: Result<LocalAvatar, String>,
    },
    /// Our avatar's image was uploaded to the server at `host:port`, which lacked it, or could
    /// not be.
    Uploaded {
        host: String,
        port: u16,
        hash: BlobHash,
        /// Whether the user just picked the avatar, so failures are shown.
        interactive: bool,
        result: Result<(), String>,
    },
}

/// A capture that finished starting in the background (or failed), ready to be published.
struct PendingPublish {
    origin_channel_id: String,
    settings: PublishSettings,
    result: Result<VideoCaptureStream, CaptureError>,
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
    let identity = match store.load_or_create_identity() {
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
    let config = store.load_config().unwrap_or_default();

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

    let (ptt_event_tx, mut ptt_event_rx) = mpsc::channel::<bool>(32);
    let (video_pli_tx, mut video_pli_rx) = mpsc::unbounded_channel::<u32>();
    let (publish_ready_tx, mut publish_ready_rx) = mpsc::channel::<PendingPublish>(4);
    let (reconnect_tx, mut reconnect_rx) = mpsc::channel::<ReconnectDone>(2);
    let (avatar_tx, mut avatar_rx) = mpsc::channel::<AvatarEvent>(4);

    let video_capabilities = tokio::task::spawn_blocking(probe_capabilities)
        .await
        .unwrap_or_default();
    let (updater, mut update_event_rx) = Updater::new(store.update_cache_dir());
    update::spawn_cleanup();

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
        last_deafen_cue: None,
        ptt_listener: None,
        ptt_event_tx,
        video_pli_tx,
        publish_ready_tx,
        reconnect_tx,
        next_reconnect_id: 0,
        avatar: None,
        avatar_request: 0,
        avatar_tx,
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

    let image_cache = actor.store.image_cache_dir();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = trim_image_cache(&image_cache, IMAGE_CACHE_MAX_BYTES) {
            warn!(error = %e, "failed to trim the image cache");
        }
    });
    let avatar_path = actor.store.avatar_path();
    match tokio::task::spawn_blocking(move || LocalAvatar::load(&avatar_path)).await {
        Ok(Ok(Some(avatar))) => {
            actor
                .update_tx
                .emit(ClientUpdate::AvatarChanged(Some(avatar.image.clone())))
                .await;
            actor.avatar = Some(avatar);
        }
        Ok(Ok(None)) => {}
        Ok(Err(e)) => warn!(error = %e, "failed to load our avatar"),
        Err(e) => error!(error = %e, "avatar loading task panicked"),
    }
    actor.emit_device_list().await;
    actor.emit_video_sources().await;
    if actor.config.input_mode == SavedInputMode::PushToTalk {
        actor.rebind_global_ptt().await;
    }

    let mut telemetry_tick = tokio::time::interval(Duration::from_millis(50));
    telemetry_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut update_tick = tokio::time::interval_at(
        tokio::time::Instant::now() + update::FIRST_CHECK_DELAY,
        update::CHECK_INTERVAL,
    );
    update_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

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
            maybe_ptt = ptt_event_rx.recv() => {
                if let Some(pressed) = maybe_ptt {
                    actor.apply_ptt_pressed(pressed).await;
                }
            }
            maybe_pli_track = video_pli_rx.recv() => {
                if let Some(track_id) = maybe_pli_track
                    && let Some(conn) = actor.servers.voice_server_mut()
                    && conn
                        .voice
                        .as_ref()
                        .is_some_and(|v| v.video_viewers.is_watching(track_id))
                    && let Err(e) = conn.session.request_keyframe(track_id).await
                {
                    warn!(track_id, error = %e, "failed to send recovery keyframe request");
                }
            }
            maybe_done = publish_ready_rx.recv() => {
                if let Some(done) = maybe_done {
                    actor.finish_start_stream(done).await;
                }
            }
            maybe_done = reconnect_rx.recv() => {
                if let Some(done) = maybe_done {
                    actor.finish_reconnect(done).await;
                }
            }
            maybe_event = avatar_rx.recv() => {
                if let Some(event) = maybe_event {
                    actor.handle_avatar_event(event).await;
                }
            }
            _ = update_tick.tick() => {
                if actor.config.check_for_updates
                    && let Some(status) = actor.updater.check(false)
                {
                    actor.update_tx.emit(ClientUpdate::UpdateStatus(status)).await;
                }
            }
            maybe_event = update_event_rx.recv() => {
                if let Some(event) = maybe_event
                    && let Some(status) = actor.updater.handle(event)
                {
                    actor.update_tx.emit(ClientUpdate::UpdateStatus(status)).await;
                }
            }
            maybe_event = next_server_event(actor.servers.viewed.as_mut()) => {
                actor.handle_server_event(Slot::Viewed, maybe_event).await;
            }
            maybe_event = next_server_event(actor.servers.background.as_mut()) => {
                actor.handle_server_event(Slot::Background, maybe_event).await;
            }
            _ = telemetry_tick.tick(), if needs_ticks => {
                actor.move_to_afk_if_idle().await;
                if let Some(conn) = actor.servers.voice_server()
                    && let Some(voice) = conn.voice.as_ref()
                {
                    let mut snap = voice.engine.control().telemetry_snapshot();
                    snap.path = conn.session.path_telemetry();
                    let reconnecting = snap.capture_reconnecting || snap.playback_reconnecting;
                    actor.update_tx.try_emit(ClientUpdate::VoiceTelemetry(snap));
                    if reconnecting != actor.audio_reconnecting {
                        // A device went away or came back: show the current list in Settings.
                        actor.audio_reconnecting = reconnecting;
                        actor.emit_device_list().await;
                    }

                    let video_snap = VideoTelemetrySnapshot {
                        publishing: voice
                            .screen_publisher
                            .as_ref()
                            .map(|(_, eng)| eng.control().telemetry_snapshot()),
                        webcam_publishing: voice
                            .webcam_publisher
                            .as_ref()
                            .map(|(_, eng)| eng.control().telemetry_snapshot()),
                        watching: voice.video_viewers.telemetry_snapshot(),
                    };
                    if video_snap.publishing.is_some()
                        || video_snap.webcam_publishing.is_some()
                        || !video_snap.watching.is_empty()
                    {
                        actor.update_tx.try_emit(ClientUpdate::VideoTelemetry(video_snap));
                    }
                }
                if let Some(test) = actor.mic_test.as_ref() {
                    let snap = test.handle().snapshot();
                    actor.update_tx.try_emit(ClientUpdate::MicTestUpdate {
                        running: true,
                        snapshot: snap,
                    });
                }
            }
        }
    }

    // Clean shutdown when UI exits: transmit QUIC CONNECTION_CLOSE first so the server removes
    // us from voice immediately rather than waiting for local teardown or the 30s idle timeout.
    let mut open_conns: Vec<ActiveConnection> =
        [actor.servers.viewed.take(), actor.servers.background.take()]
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

    actor.ptt_listener = None;
    actor.sound_player.stop();
    if let Some(test) = actor.mic_test.take() {
        test.stop();
    }
    for conn in open_conns {
        if let Some(voice) = conn.voice {
            voice.shutdown();
        }
        let _ = tokio::time::timeout(Duration::from_millis(500), conn.session.close()).await;
    }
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
    /// When a deafen/undeafen cue last played, to avoid stacking an unmute cue on top of
    /// undeafen when unmuting automatically clears deafen.
    last_deafen_cue: Option<Instant>,
    ptt_listener: Option<GlobalPttListener>,
    ptt_event_tx: mpsc::Sender<bool>,
    video_pli_tx: mpsc::UnboundedSender<u32>,
    publish_ready_tx: mpsc::Sender<PendingPublish>,
    /// Where reconnect tasks send their results.
    reconnect_tx: mpsc::Sender<ReconnectDone>,
    next_reconnect_id: u64,
    /// Our avatar, set on every server we connect to.
    avatar: Option<LocalAvatar>,
    /// Counts [`ClientCommand::SetAvatar`]s, so an avatar made for an earlier one is dropped.
    avatar_request: u64,
    /// Where avatar tasks send their results.
    avatar_tx: mpsc::Sender<AvatarEvent>,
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
    updater: Updater,
    update_tx: UpdateSender,
}

impl ActorState {
    fn play_sound(&self, effect: SoundEffect) {
        if self.config.sounds_enabled {
            self.sound_player.play(effect, self.config.sound_volume);
        }
    }

    fn voice_profile(&self, bitrate_kbps: u32) -> AudioProfile {
        if self.config.stereo_voice {
            AudioProfile::VoiceStereo { bitrate_kbps }
        } else {
            AudioProfile::VoiceMono { bitrate_kbps }
        }
    }

    /// Moves the voice engine to the bitrate for the current preference and channel cap, and
    /// tells the UI if it changed.
    async fn sync_voice_bitrate(&mut self) {
        let Some(conn) = self.servers.voice_server_mut() else {
            return;
        };
        let Some(channel_id) = conn.voice.as_ref().map(|v| v.channel_id.clone()) else {
            return;
        };
        let kbps = conn.voice_bitrate_kbps(&channel_id, self.config.audio_bitrate_kbps);
        let Some(voice) = conn.voice.as_mut() else {
            return;
        };
        if voice.bitrate_kbps == kbps {
            return;
        }
        voice.bitrate_kbps = kbps;
        voice.engine.control().set_bitrate_kbps(kbps);
        info!(
            %channel_id,
            kbps,
            preferred_kbps = self.config.audio_bitrate_kbps,
            "voice bitrate changed"
        );
        self.update_tx
            .emit(ClientUpdate::VoiceBitrateChanged(kbps))
            .await;
    }

    fn build_voice_config(&self, bitrate_kbps: u32) -> VoiceEngineConfig {
        VoiceEngineConfig {
            profile: self.voice_profile(bitrate_kbps),
            frame_mode: FrameDurationMode::Ms20,
            input_mode: self.config.effective_input_mode(),
            dsp: self.config.dsp,
            capture_device_id: self.config.capture_device_id.clone(),
            playback_device_id: self.config.playback_device_id.clone(),
            stream_ducking_enabled: self.stream_ducking_enabled,
            stream_ducking_gain: self.stream_ducking_gain,
            ..VoiceEngineConfig::default()
        }
    }

    async fn emit_video_sources(&self) -> Vec<CaptureTargetInfo> {
        let caps = self.video_capabilities.clone();
        let enumerated = tokio::task::spawn_blocking(|| {
            let capture_targets = list_capture_targets().unwrap_or_default();
            let webcam_devices = list_webcam_devices().unwrap_or_default();
            let mut app_audio_sources = default_backend()
                .list_app_audio_sources()
                .unwrap_or_default();
            enrich_app_audio_names(&mut app_audio_sources, &capture_targets);
            (capture_targets, webcam_devices, app_audio_sources)
        })
        .await;

        if let Ok((capture_targets, webcam_devices, app_audio_sources)) = enumerated {
            self.update_tx
                .emit(ClientUpdate::VideoSourcesUpdated {
                    capture_targets: capture_targets.clone(),
                    webcam_devices,
                    app_audio_sources,
                    capabilities: caps,
                })
                .await;
            return capture_targets;
        }
        Vec::new()
    }

    async fn emit_share_sources_with_thumbnails(&self) {
        let targets = self.emit_video_sources().await;
        if targets.is_empty() {
            return;
        }
        let update_tx = self.update_tx.clone();
        tokio::spawn(async move {
            let thumbs =
                tokio::task::spawn_blocking(move || capture_target_thumbnails(&targets, 320, 180))
                    .await
                    .unwrap_or_default();
            if !thumbs.is_empty() {
                update_tx
                    .emit(ClientUpdate::CaptureThumbnails(thumbs))
                    .await;
            }
        });
    }

    async fn emit_device_list(&self) {
        let backend = default_backend();
        match tokio::task::spawn_blocking(move || backend.list_devices()).await {
            Ok(Ok(devices)) => {
                self.update_tx
                    .emit(ClientUpdate::DevicesUpdated(devices))
                    .await;
            }
            Ok(Err(e)) => {
                warn!(error = %e, "audio device enumeration failed");
            }
            Err(e) => {
                warn!(error = %e, "audio device enumeration task failed");
            }
        }
    }

    async fn rebind_global_ptt(&mut self) {
        self.ptt_listener = None;
        if self.config.input_mode != SavedInputMode::PushToTalk {
            self.update_tx
                .emit(ClientUpdate::PttStatusChanged(PttStatus::Inactive))
                .await;
            return;
        }

        let tx = self.ptt_event_tx.clone();
        let on_state: Arc<dyn Fn(bool) + Send + Sync> = Arc::new(move |pressed| {
            let _ = tx.try_send(pressed);
        });
        let (listener, status) = GlobalPttListener::start(self.config.ptt_key, on_state).await;
        self.ptt_listener = listener;
        self.update_tx
            .emit(ClientUpdate::PttStatusChanged(status))
            .await;
    }

    async fn apply_ptt_pressed(&self, pressed: bool) {
        if let Some(voice) = self.servers.voice() {
            voice.engine.control().set_ptt_pressed(pressed);
        }
        if let Some(test) = self.mic_test.as_ref() {
            test.handle().set_ptt_pressed(pressed);
        }
        self.update_tx
            .try_emit(ClientUpdate::PttPressedChanged(pressed));
    }

    fn sync_input_mode_live(&self) {
        let mode: InputMode = self.config.effective_input_mode();
        if let Some(voice) = self.servers.voice() {
            voice.engine.control().set_input_mode(mode);
        }
        if let Some(test) = self.mic_test.as_ref() {
            test.handle().set_input_mode(mode);
        }
    }

    async fn stop_mic_test(&mut self) {
        if let Some(test) = self.mic_test.take() {
            test.stop();
            self.update_tx
                .emit(ClientUpdate::MicTestUpdate {
                    running: false,
                    snapshot: MicTestSnapshot::default(),
                })
                .await;
        }
    }

    async fn restart_active_audio_streams(&mut self) {
        // Restart active voice engine if currently in a voice channel, preserving any active
        // screen share and watched video streams uninterrupted.
        let bitrate_kbps = self.servers.voice().map_or(0, |v| v.bitrate_kbps);
        let voice_cfg = self.build_voice_config(bitrate_kbps);
        if let Some(conn) = self.servers.voice_server_mut()
            && let Some(prev_voice) = conn.voice.take()
        {
            let channel_id = prev_voice.channel_id;
            let assigned_track_id = prev_voice.assigned_track_id;
            let participants = prev_voice.participants;
            let active_streams = prev_voice.active_streams;
            let track_volumes = prev_voice.track_volumes;
            let track_mutes = prev_voice.track_mutes;
            let watched_audio_tracks = prev_voice.watched_audio_tracks;
            let screen_publisher = prev_voice.screen_publisher;
            let webcam_publisher = prev_voice.webcam_publisher;
            let video_viewers = prev_voice.video_viewers;
            let last_spoke = prev_voice.last_spoke;
            prev_voice.engine.stop();

            match VoiceCallEngine::start(
                Arc::new(default_backend()),
                conn.session.datagram_transport(),
                assigned_track_id,
                self.self_muted,
                self.self_deafened,
                voice_cfg,
            ) {
                Ok(engine) => {
                    let ctl = engine.control();
                    for (&track_id, &volume) in &track_volumes {
                        ctl.set_track_volume(track_id, volume);
                    }
                    for (&track_id, &muted) in &track_mutes {
                        ctl.set_track_muted(track_id, muted);
                    }
                    conn.voice = Some(ActiveVoice {
                        channel_id,
                        assigned_track_id,
                        bitrate_kbps,
                        participants,
                        active_streams,
                        track_volumes,
                        track_mutes,
                        watched_audio_tracks,
                        engine,
                        screen_publisher,
                        webcam_publisher,
                        video_viewers,
                        // The new engine counts speech frames from zero.
                        speech_frames_seen: 0,
                        last_spoke,
                    });
                }
                Err(e) => {
                    warn!(error = %e, "failed to reopen voice audio streams on new device");
                    if let Some((_, publisher)) = screen_publisher {
                        publisher.stop();
                    }
                    if let Some((_, publisher)) = webcam_publisher {
                        publisher.stop();
                    }
                    video_viewers.stop();
                    let _ = conn.session.leave_voice().await;
                    self.update_tx.emit(ClientUpdate::VoiceLeft).await;
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Audio device error: {e}")))
                        .await;
                }
            }
        }

        // Restart local mic test if currently running.
        if self.mic_test.is_some() {
            self.stop_mic_test().await;
            self.start_mic_test().await;
        }
    }

    async fn start_mic_test(&mut self) {
        if self.servers.voice().is_some() {
            self.update_tx
                .emit(ClientUpdate::Error(
                    "Leave the active voice channel before running Mic Test".into(),
                ))
                .await;
            return;
        }

        self.stop_mic_test().await;
        let backend = default_backend();
        match LocalMicTest::start(
            &backend,
            self.config.capture_device_id.clone(),
            self.config.playback_device_id.clone(),
            self.voice_profile(self.config.audio_bitrate_kbps),
            self.config.dsp,
            self.config.effective_input_mode(),
        ) {
            Ok(test) => {
                self.mic_test = Some(test);
                self.update_tx
                    .emit(ClientUpdate::MicTestUpdate {
                        running: true,
                        snapshot: MicTestSnapshot::default(),
                    })
                    .await;
            }
            Err(e) => {
                warn!(error = %e, "failed to start local mic test");
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Mic test failed: {e}")))
                    .await;
            }
        }
    }

    async fn handle_command(&mut self, cmd: ClientCommand) {
        match cmd {
            ClientCommand::Connect { uri, display_name } => {
                // A server we are reconnecting to: try again now.
                if let Some(slot) = self.servers.reconnect_slot(|r| r.is(&uri.host, uri.port)) {
                    self.retry_reconnect_now(slot);
                    return;
                }
                let is_target =
                    |conn: &ActiveConnection| conn.host == uri.host && conn.port == uri.port;
                if self.servers.background.as_ref().is_some_and(is_target) {
                    self.view_background().await;
                    return;
                }
                // Reconnecting closes the viewed server first. Another viewed server stays
                // connected until this one is, and is then set aside.
                if let Some(prev) = self.servers.viewed.take_if(|c| is_target(c)) {
                    self.close_connection(prev, true).await;
                }

                let target = uri.socket_host_port();
                self.update_tx
                    .emit(ClientUpdate::Connecting {
                        target: target.clone(),
                    })
                    .await;

                let name = display_name.trim().to_string();
                let caps = capabilities_to_proto(&self.video_capabilities);

                match ClientSession::connect(&uri, &self.identity, &name, caps).await {
                    Ok(session) => {
                        let server_name = session.server_name().to_string();
                        let server_fingerprint = session.server_fingerprint();

                        if !name.is_empty() {
                            self.config.display_name = name;
                        }
                        // Preserve WebPKI trust (`None`) for CA-signed domains so certificate
                        // renewals do not break reconnect; pin SHA-256 only for TOFU URIs.
                        let pinned_fingerprint = uri.fingerprint.map(|_| server_fingerprint);
                        self.config.upsert_server(SavedServer {
                            name: server_name.clone(),
                            host: uri.host.clone(),
                            port: uri.port,
                            fingerprint: pinned_fingerprint,
                        });
                        if let Err(e) = self.store.save_config(&self.config) {
                            warn!(error = %e, "failed to persist client config");
                        }

                        let conn =
                            self.open_connection(session, uri.host, uri.port, pinned_fingerprint);
                        let connected =
                            self.connected_update(&conn, conn.session.initial_users().to_vec());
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
                            .emit(ClientUpdate::Error(format!("Connection failed: {e}")))
                            .await;
                    }
                }
            }

            ClientCommand::Disconnect => {
                if let Some(conn) = self.servers.viewed.take() {
                    self.close_connection(conn, true).await;
                }
                if let Some(r) = self.servers.viewed_reconnect.take() {
                    info!(server = %r.server_name, "stopped reconnecting to the server");
                }
                self.update_tx
                    .emit(ClientUpdate::Disconnected { reason: None })
                    .await;
                self.view_background().await;
            }

            ClientCommand::LeaveServer => {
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
                    self.finish_leaving(conn, Slot::Viewed).await;
                }
            }

            ClientCommand::RemoveSavedServer { host, port } => {
                self.remove_saved_server(&host, port).await;
            }

            ClientCommand::JoinVoice { channel_id } => {
                if self.servers.viewed.is_none() {
                    return;
                }
                // One call at a time: a call on another server ends first.
                if let Some(conn) = self.servers.background.take() {
                    info!(
                        server = conn.session.server_name(),
                        "leaving voice on the background server to join another"
                    );
                    self.close_connection(conn, false).await;
                }
                if let Some(r) = self.servers.background_reconnect.take() {
                    info!(
                        server = %r.server_name,
                        "stopped reconnecting to the voice call's server to join another call"
                    );
                    self.update_tx.emit(ClientUpdate::VoiceLeft).await;
                }
                self.join_voice(Slot::Viewed, channel_id).await;
            }

            ClientCommand::LeaveVoice => {
                let mut had_voice = false;
                if let Some(conn) = self.servers.voice_server_mut() {
                    if let Some(voice) = conn.voice.take() {
                        voice.shutdown();
                        had_voice = true;
                    }
                    let _ = conn.session.leave_voice().await;
                }
                // A call being reconnected ends too.
                if let Some(r) = self.servers.background_reconnect.take() {
                    info!(server = %r.server_name, "left voice; stopped reconnecting to its server");
                    had_voice = true;
                }
                if let Some(r) = self.servers.viewed_reconnect.as_mut()
                    && r.voice_channel_id.take().is_some()
                {
                    had_voice = true;
                }
                if had_voice {
                    self.play_sound(SoundEffect::VoiceLeave);
                }
                self.update_tx.emit(ClientUpdate::VoiceLeft).await;
            }

            ClientCommand::SetSelfMuted(muted) => {
                let changed = self.self_muted != muted;
                self.self_muted = muted;
                if changed {
                    let just_undeafened = !muted
                        && self
                            .last_deafen_cue
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(100));
                    if !just_undeafened {
                        self.play_sound(if muted {
                            SoundEffect::Mute
                        } else {
                            SoundEffect::Unmute
                        });
                    }
                }
                if let Some(conn) = self.servers.voice_server_mut()
                    && let Some(voice) = conn.voice.as_mut()
                {
                    voice.engine.control().set_self_muted(self.self_muted);
                    if let Err(e) = conn
                        .session
                        .set_voice_state(self.self_muted, self.self_deafened)
                        .await
                    {
                        warn!(error = %e, "failed to sync mute state to SFU");
                    } else {
                        update_local_participant(
                            voice,
                            &conn.session.self_user().id,
                            self.self_muted,
                            self.self_deafened,
                        );
                        self.update_tx
                            .emit(ClientUpdate::VoiceParticipantsUpdated(
                                voice.participants.clone(),
                            ))
                            .await;
                    }
                }
            }

            ClientCommand::SetSelfDeafened(deafened) => {
                let changed = self.self_deafened != deafened;
                self.self_deafened = deafened;
                if self.self_deafened {
                    self.self_muted = true;
                }
                if changed {
                    self.last_deafen_cue = Some(Instant::now());
                    self.play_sound(if deafened {
                        SoundEffect::Deafen
                    } else {
                        SoundEffect::Undeafen
                    });
                }
                if let Some(conn) = self.servers.voice_server_mut()
                    && let Some(voice) = conn.voice.as_mut()
                {
                    let ctl = voice.engine.control();
                    ctl.set_self_muted(self.self_muted);
                    ctl.set_self_deafened(self.self_deafened);
                    if let Err(e) = conn
                        .session
                        .set_voice_state(self.self_muted, self.self_deafened)
                        .await
                    {
                        warn!(error = %e, "failed to sync deafen state to SFU");
                    } else {
                        update_local_participant(
                            voice,
                            &conn.session.self_user().id,
                            self.self_muted,
                            self.self_deafened,
                        );
                        self.update_tx
                            .emit(ClientUpdate::VoiceParticipantsUpdated(
                                voice.participants.clone(),
                            ))
                            .await;
                    }
                }
            }

            ClientCommand::SetPttPressed(pressed) => {
                self.apply_ptt_pressed(pressed).await;
            }

            ClientCommand::SetSavedInputMode(mode) => {
                self.config.input_mode = mode;
                let _ = self.store.save_config(&self.config);
                self.sync_input_mode_live();
                self.rebind_global_ptt().await;
            }

            ClientCommand::SetVadThresholdDbfs(threshold) => {
                self.config.vad_threshold_dbfs = threshold.clamp(-65.0, -10.0);
                let _ = self.store.save_config(&self.config);
                self.sync_input_mode_live();
            }

            ClientCommand::SetPttKey(key) => {
                self.config.ptt_key = key;
                let _ = self.store.save_config(&self.config);
                if self.config.input_mode == SavedInputMode::PushToTalk {
                    self.rebind_global_ptt().await;
                }
            }

            ClientCommand::SetBitrateKbps(kbps) => {
                self.config.audio_bitrate_kbps = kbps.clamp(16, 510);
                let _ = self.store.save_config(&self.config);
                self.sync_voice_bitrate().await;
                if let Some(test) = self.mic_test.as_ref() {
                    test.handle()
                        .set_bitrate_kbps(self.config.audio_bitrate_kbps);
                }
            }

            ClientCommand::SetDspConfig(dsp_cfg) => {
                self.config.dsp = dsp_cfg;
                let _ = self.store.save_config(&self.config);
                if let Some(voice) = self.servers.voice() {
                    voice.engine.control().set_dsp_config(dsp_cfg);
                }
                if let Some(test) = self.mic_test.as_ref() {
                    test.handle().set_dsp_config(dsp_cfg);
                }
            }

            ClientCommand::SetCaptureDevice(device_id) => {
                self.config.capture_device_id = device_id;
                let _ = self.store.save_config(&self.config);
                self.restart_active_audio_streams().await;
            }

            ClientCommand::SetPlaybackDevice(device_id) => {
                self.config.playback_device_id = device_id;
                let _ = self.store.save_config(&self.config);
                self.sound_player
                    .set_device(self.config.playback_device_id.clone());
                self.restart_active_audio_streams().await;
            }

            ClientCommand::SetSoundsEnabled(enabled) => {
                self.config.sounds_enabled = enabled;
                if let Err(e) = self.store.save_config(&self.config) {
                    warn!(error = %e, "failed to persist client config");
                }
                info!(enabled, "saved notification sounds setting");
            }

            ClientCommand::SetSoundVolume(volume) => {
                self.config.sound_volume = volume.clamp(0.0, 1.0);
                if let Err(e) = self.store.save_config(&self.config) {
                    warn!(error = %e, "failed to persist client config");
                }
                debug!(
                    volume = self.config.sound_volume,
                    "saved notification sound volume"
                );
            }

            ClientCommand::PreviewSound(effect) => {
                self.sound_player.play(effect, self.config.sound_volume);
            }

            ClientCommand::RefreshDevices => {
                self.emit_device_list().await;
            }

            ClientCommand::StartMicTest => {
                self.start_mic_test().await;
            }

            ClientCommand::StopMicTest => {
                self.stop_mic_test().await;
            }

            ClientCommand::SetTrackVolume { track_id, volume } => {
                if let Some(voice) = self.servers.voice_mut() {
                    voice.track_volumes.insert(track_id, volume);
                    voice.engine.control().set_track_volume(track_id, volume);
                }
            }

            ClientCommand::SetTrackMuted { track_id, muted } => {
                if let Some(voice) = self.servers.voice_mut() {
                    voice.track_mutes.insert(track_id, muted);
                    voice.engine.control().set_track_muted(track_id, muted);
                }
            }

            ClientCommand::CreateInvite {
                role,
                max_uses,
                expires_in_secs,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                match conn
                    .session
                    .create_invite(role, max_uses, expires_in_secs)
                    .await
                {
                    Ok(resp) => {
                        let (host, port) = invite_address(
                            &resp.public_host,
                            resp.public_port,
                            &conn.host,
                            conn.port,
                        );
                        let uri =
                            InviteUri::new(host, port, conn.pinned_fingerprint, Some(resp.code));
                        self.update_tx
                            .emit(ClientUpdate::InviteCreated { uri })
                            .await;
                    }
                    Err(e) => {
                        self.update_tx
                            .emit(ClientUpdate::Error(format!("Create invite failed: {e}")))
                            .await;
                    }
                }
            }

            ClientCommand::CreateChannel {
                name,
                kind,
                bitrate_cap_kbps,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                // The server pushes the new channel list to everyone, us included.
                match conn
                    .session
                    .create_channel(name, kind, bitrate_cap_kbps)
                    .await
                {
                    Ok(channel) => {
                        self.update_tx
                            .emit(ClientUpdate::ChannelCreated(channel))
                            .await;
                    }
                    Err(e) => {
                        self.update_tx
                            .emit(ClientUpdate::Error(format!("Create channel failed: {e}")))
                            .await;
                    }
                }
            }

            ClientCommand::UpdateChannel {
                channel_id,
                changes,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                if let Err(e) = conn.session.update_channel(channel_id, changes).await {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Change channel failed: {e}")))
                        .await;
                }
            }

            ClientCommand::KickFromVoice { user_id } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                if let Err(e) = conn.session.kick_from_voice(user_id).await {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Kick from voice failed: {e}")))
                        .await;
                }
            }

            ClientCommand::MoveVoiceUser {
                user_id,
                target_channel_id,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                if let Err(e) = conn
                    .session
                    .move_voice_user(user_id, target_channel_id)
                    .await
                {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Move voice user failed: {e}")))
                        .await;
                }
            }

            ClientCommand::DeleteChannel { channel_id } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                if let Err(e) = conn.session.delete_channel(channel_id).await {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Delete channel failed: {e}")))
                        .await;
                }
            }

            ClientCommand::RefreshState => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                let channels = conn.session.list_channels().await;
                let users = conn.session.list_users().await;
                if let Ok(channels) = channels {
                    self.apply_channels_updated(Slot::Viewed, channels).await;
                }
                if let Ok(users) = users {
                    self.update_tx.emit(ClientUpdate::UsersUpdated(users)).await;
                }
            }

            ClientCommand::LoadMessages {
                channel_id,
                before_message_id,
                limit,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                match conn
                    .session
                    .list_messages(&channel_id, before_message_id.clone(), limit)
                    .await
                {
                    Ok((messages, has_more)) => {
                        self.update_tx
                            .emit(ClientUpdate::MessagesLoaded {
                                channel_id,
                                before_message_id,
                                messages,
                                has_more,
                            })
                            .await;
                    }
                    Err(e) => {
                        self.update_tx
                            .emit(ClientUpdate::Error(format!("Load messages failed: {e}")))
                            .await;
                    }
                }
            }

            ClientCommand::SendMessage {
                channel_id,
                content,
                reply_to_id,
                attachments,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                match conn
                    .session
                    .send_message_with_attachments(channel_id, content, reply_to_id, attachments)
                    .await
                {
                    Ok(_) => self.play_sound(SoundEffect::MessageSent),
                    Err(e) => {
                        self.update_tx
                            .emit(ClientUpdate::Error(format!("Send message failed: {e}")))
                            .await;
                    }
                }
            }

            ClientCommand::AttachFiles { channel_id, paths } => {
                if let Some(conn) = self.servers.viewed.as_mut() {
                    conn.attachments.upload_files(&channel_id, paths);
                }
            }

            ClientCommand::AttachClipboard { channel_id } => {
                if let Some(conn) = self.servers.viewed.as_mut() {
                    conn.attachments.upload_clipboard(&channel_id);
                }
            }

            ClientCommand::CancelUpload { upload_id } => {
                if let Some(conn) = self.servers.viewed.as_mut() {
                    conn.attachments.cancel_upload(upload_id);
                }
            }

            ClientCommand::LoadImage { hash } => {
                if let Some(conn) = self.servers.viewed.as_mut() {
                    conn.attachments.load_image(hash);
                }
            }

            ClientCommand::SetAvatar { path } => {
                self.avatar_request += 1;
                let request = self.avatar_request;
                match path {
                    Some(path) => {
                        let tx = self.avatar_tx.clone();
                        tokio::spawn(async move {
                            let result = tokio::task::spawn_blocking(move || {
                                LocalAvatar::from_image_file(&path)
                            })
                            .await
                            .unwrap_or_else(|e| Err(format!("avatar task failed: {e}")));
                            let _ = tx.send(AvatarEvent::Made { request, result }).await;
                        });
                    }
                    None => self.replace_avatar(None).await,
                }
            }

            ClientCommand::SaveAttachment {
                attachment_id,
                hash,
                dest,
            } => {
                if let Some(conn) = self.servers.viewed.as_mut() {
                    conn.attachments.save(attachment_id, hash, dest);
                }
            }

            ClientCommand::EditMessage {
                message_id,
                content,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                if let Err(e) = conn.session.edit_message(message_id, content).await {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Edit message failed: {e}")))
                        .await;
                }
            }

            ClientCommand::DeleteMessage { message_id } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                if let Err(e) = conn.session.delete_message(message_id).await {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Delete message failed: {e}")))
                        .await;
                }
            }

            ClientCommand::ToggleReaction { message_id, emoji } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                if let Err(e) = conn.session.toggle_reaction(message_id, emoji).await {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Toggle reaction failed: {e}")))
                        .await;
                }
            }

            ClientCommand::MarkRead {
                channel_id,
                last_read_message_id,
            } => {
                let Some(conn) = self.servers.viewed.as_mut() else {
                    return;
                };
                match conn
                    .session
                    .mark_read(channel_id.clone(), last_read_message_id.clone())
                    .await
                {
                    Ok(()) => conn.track_read(channel_id, last_read_message_id),
                    Err(e) => warn!(error = %e, "failed to update channel read state"),
                }
            }

            ClientCommand::RefreshVideoSources => {
                let _ = self.emit_video_sources().await;
            }

            ClientCommand::RefreshShareSources => {
                self.emit_share_sources_with_thumbnails().await;
            }

            ClientCommand::StartScreenShare(config) => {
                let capture = start_screen_capture(CaptureConfig {
                    target_fps: config.fps_num.clamp(1, 240),
                    include_cursor: config.include_cursor,
                    source_id: config.capture_source_id.clone(),
                    restore_token: if config.choose_new_source {
                        None
                    } else {
                        self.config.screen_share_restore_token.clone()
                    },
                });
                self.begin_start_stream(PublishSettings::screen(&config), capture)
                    .await;
            }

            ClientCommand::StopScreenShare => {
                self.stop_local_stream(LocalStream::Screen).await;
            }

            ClientCommand::SetScreenShareBitrateKbps(kbps) => {
                if let Some(voice) = self.servers.voice()
                    && let Some((_, publisher)) = voice.screen_publisher.as_ref()
                {
                    publisher.control().set_bitrate_kbps(kbps);
                }
            }

            ClientCommand::SetStreamQuality { kind, quality } => {
                let quality = quality.sanitized(kind);
                match kind {
                    VideoStreamKind::VideoStreamScreen => {
                        self.config.screen_share_quality = quality
                    }
                    VideoStreamKind::VideoStreamWebcam => self.config.webcam_quality = quality,
                }
                if let Err(e) = self.store.save_config(&self.config) {
                    warn!(error = %e, "failed to persist client config");
                }
                let live = self.servers.voice().and_then(|voice| match kind {
                    VideoStreamKind::VideoStreamScreen => voice.screen_publisher.as_ref(),
                    VideoStreamKind::VideoStreamWebcam => voice.webcam_publisher.as_ref(),
                });
                if let Some((_, publisher)) = live {
                    publisher.control().set_bitrate_kbps(quality.bitrate_kbps);
                }
                info!(
                    ?kind,
                    max_height = quality.max_height,
                    fps = quality.fps,
                    bitrate_kbps = quality.bitrate_kbps,
                    live = live.is_some(),
                    "saved stream quality settings"
                );
            }

            ClientCommand::SetShowStreamInfo(show) => {
                self.config.show_stream_info = show;
                if let Err(e) = self.store.save_config(&self.config) {
                    warn!(error = %e, "failed to persist client config");
                }
                debug!(show, "saved stream information visibility");
            }

            ClientCommand::SetShowAudioInfo(show) => {
                self.config.show_audio_info = show;
                if let Err(e) = self.store.save_config(&self.config) {
                    warn!(error = %e, "failed to persist client config");
                }
                debug!(show, "saved audio information visibility");
            }

            ClientCommand::CheckForUpdates => {
                if let Some(status) = self.updater.check(true) {
                    self.update_tx
                        .emit(ClientUpdate::UpdateStatus(status))
                        .await;
                }
            }

            ClientCommand::SetCheckForUpdates(enabled) => {
                self.config.check_for_updates = enabled;
                if let Err(e) = self.store.save_config(&self.config) {
                    warn!(error = %e, "failed to persist client config");
                }
                info!(enabled, "saved automatic update checks");
                if enabled && let Some(status) = self.updater.check(false) {
                    self.update_tx
                        .emit(ClientUpdate::UpdateStatus(status))
                        .await;
                }
            }

            ClientCommand::InstallUpdate => {
                if let Some(status) = self.updater.install() {
                    self.update_tx
                        .emit(ClientUpdate::UpdateStatus(status))
                        .await;
                }
            }

            ClientCommand::StartWebcam(config) => {
                self.begin_start_webcam(config).await;
            }

            ClientCommand::StopWebcam => {
                self.stop_local_stream(LocalStream::Webcam).await;
            }

            ClientCommand::SetWebcamDevice(device_id) => {
                self.config.webcam_device_id = device_id.clone();
                let _ = self.store.save_config(&self.config);
                let webcam_is_live = self
                    .servers
                    .voice()
                    .is_some_and(|v| v.webcam_publisher.is_some());
                if webcam_is_live && !self.pending_webcam {
                    let mut cfg = self.active_webcam_config.clone();
                    cfg.device_id = device_id;
                    self.stop_local_stream(LocalStream::Webcam).await;
                    self.begin_start_webcam(cfg).await;
                }
            }

            ClientCommand::WatchVideoStream {
                track_id,
                include_audio,
            } => {
                let Some(conn) = self.servers.voice_server_mut() else {
                    return;
                };
                let Some(voice) = conn.voice.as_mut() else {
                    return;
                };

                let frame_slot = match voice.video_viewers.watch_track(track_id) {
                    Ok(slot) => slot,
                    Err(e) => {
                        warn!(track_id, error = %e, "failed to start video viewer decoder");
                        self.update_tx
                            .emit(ClientUpdate::Error(format!(
                                "Failed to start video decoder: {e}"
                            )))
                            .await;
                        return;
                    }
                };

                match conn.session.subscribe_video(track_id, include_audio).await {
                    Ok(info) => {
                        if include_audio && info.audio_track_id > 0 {
                            voice
                                .watched_audio_tracks
                                .insert(track_id, info.audio_track_id);
                        } else if let Some(audio_track_id) =
                            voice.watched_audio_tracks.remove(&track_id)
                        {
                            voice.engine.control().remove_track(audio_track_id);
                        }
                        self.update_tx
                            .emit(ClientUpdate::VideoStreamWatching {
                                track_id,
                                frame_slot,
                            })
                            .await;
                    }
                    Err(e) => {
                        voice.video_viewers.unwatch_track(track_id);
                        warn!(track_id, error = %e, "subscribe_video RPC failed");
                        self.update_tx
                            .emit(ClientUpdate::Error(format!("Watch stream failed: {e}")))
                            .await;
                    }
                }
            }

            ClientCommand::StopWatchingVideoStream { track_id } => {
                let Some(conn) = self.servers.voice_server_mut() else {
                    return;
                };
                let Some(voice) = conn.voice.as_mut() else {
                    return;
                };
                voice.video_viewers.unwatch_track(track_id);
                if let Some(audio_track_id) = voice.watched_audio_tracks.remove(&track_id) {
                    voice.engine.control().remove_track(audio_track_id);
                }
                if let Err(e) = conn.session.unsubscribe_video(track_id).await {
                    warn!(track_id, error = %e, "unsubscribe_video RPC failed");
                }
                self.update_tx
                    .emit(ClientUpdate::VideoStreamUnwatched { track_id })
                    .await;
            }

            ClientCommand::SetStreamDucking { enabled, gain } => {
                self.stream_ducking_enabled = enabled;
                self.stream_ducking_gain = gain.clamp(0.05, 1.0);
                if let Some(voice) = self.servers.voice() {
                    voice
                        .engine
                        .control()
                        .set_stream_ducking(self.stream_ducking_enabled, self.stream_ducking_gain);
                }
            }
        }
    }

    /// Stops our local `stream` if it is live, and tells the SFU and the UI.
    async fn stop_local_stream(&mut self, stream: LocalStream) {
        let Some(conn) = self.servers.voice_server_mut() else {
            return;
        };
        let Some(voice) = conn.voice.as_mut() else {
            return;
        };
        let Some((info, publisher)) = voice.publisher_mut(stream).take() else {
            return;
        };
        publisher.stop();
        if let Err(e) = conn.session.stop_video_stream(info.video_track_id).await {
            warn!(
                stream = stream.noun(),
                track_id = info.video_track_id,
                error = %e,
                "stop_video_stream RPC failed"
            );
        }
        voice
            .active_streams
            .retain(|s| s.video_track_id != info.video_track_id);
        let streams = voice.active_streams.clone();
        self.update_tx.emit(stream.stopped()).await;
        self.update_tx
            .emit(ClientUpdate::VideoStreamsUpdated(streams))
            .await;
        self.play_sound(SoundEffect::StreamStop);
    }

    /// Whether a capture for `stream` is starting (e.g. its OS picker is open).
    fn pending_mut(&mut self, stream: LocalStream) -> &mut bool {
        match stream {
            LocalStream::Screen => &mut self.pending_screen_share,
            LocalStream::Webcam => &mut self.pending_webcam,
        }
    }

    /// Starts `capture` in the background, then publishes it with [`Self::finish_start_stream`].
    ///
    /// Returns `false` (and drops `capture` unstarted) when not in voice or while a capture for
    /// the same kind of stream is still starting.
    async fn begin_start_stream(
        &mut self,
        settings: PublishSettings,
        capture: impl Future<Output = Result<VideoCaptureStream, CaptureError>> + Send + 'static,
    ) -> bool {
        let stream = settings.stream;
        let Some(origin_channel_id) = self.servers.voice().map(|v| v.channel_id.clone()) else {
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Join a voice channel before starting your {}",
                    stream.noun()
                )))
                .await;
            return false;
        };
        if std::mem::replace(self.pending_mut(stream), true) {
            return false;
        }
        let tx = self.publish_ready_tx.clone();
        // Capture startup can show an interactive picker (e.g. the ScreenCast portal), so it
        // runs in a task to keep mute, chat and voice responsive meanwhile.
        tokio::spawn(async move {
            let result = capture.await;
            let _ = tx
                .send(PendingPublish {
                    origin_channel_id,
                    settings,
                    result,
                })
                .await;
        });
        true
    }

    async fn begin_start_webcam(&mut self, mut config: WebcamShareConfig) {
        if config.device_id.is_none() {
            config.device_id = self.config.webcam_device_id.clone();
        }
        let capture = start_webcam_capture(WebcamConfig {
            device_id: config.device_id.clone(),
            target_width: config.target_width.clamp(160, 3840),
            target_height: config.target_height.clamp(120, 2160),
            target_fps: config.fps_num.clamp(1, 60),
        });
        if self
            .begin_start_stream(PublishSettings::webcam(&config), capture)
            .await
        {
            self.active_webcam_config = config;
        }
    }

    /// Saves the restore token of the screen share that just started (`None` when the portal
    /// does not persist sources) and tells the UI whether a source is now remembered.
    async fn remember_screen_source(&mut self, token: Option<String>) {
        if self.config.screen_share_restore_token == token {
            return;
        }
        let was_remembered = self.config.screen_share_restore_token.is_some();
        let remembered = token.is_some();
        self.config.screen_share_restore_token = token;
        if let Err(e) = self.store.save_config(&self.config) {
            warn!(error = %e, "failed to persist client config");
        }
        if remembered != was_remembered {
            debug!(remembered, "screen share source memory changed");
            self.update_tx
                .emit(ClientUpdate::ScreenShareSourceRemembered(remembered))
                .await;
        }
    }

    /// Publishes a capture started by [`Self::begin_start_stream`]: opens the encoder (and any
    /// paired audio), registers the stream with the SFU and starts the publisher, replacing a
    /// previous stream of the same kind.
    async fn finish_start_stream(&mut self, done: PendingPublish) {
        let PendingPublish {
            origin_channel_id,
            settings,
            result,
        } = done;
        let stream = settings.stream;
        *self.pending_mut(stream) = false;
        let capture = match result {
            Ok(capture) => capture,
            Err(CaptureError::Cancelled) => {
                self.update_tx.emit(stream.cancelled()).await;
                return;
            }
            Err(e) => {
                warn!(stream = stream.noun(), error = %e, "video capture failed to start");
                self.update_tx
                    .emit(ClientUpdate::Error(format!(
                        "{} failed: {e}",
                        stream.capture_name()
                    )))
                    .await;
                return;
            }
        };
        if stream == LocalStream::Screen {
            // The portal has used up any token it was given, so save its new one even if the
            // share goes no further.
            self.remember_screen_source(capture.info().restore_token.clone())
                .await;
        }

        // Ensure the user is still in the voice channel where they started it.
        let still_same_room = self
            .servers
            .voice()
            .is_some_and(|v| v.channel_id == origin_channel_id);
        if !still_same_room {
            capture.stop();
            return;
        }

        self.stop_local_stream(stream).await;

        let cap_info = capture.info().clone();
        let (encode_w, encode_h) = compute_encode_dimensions(
            cap_info.width,
            cap_info.height,
            settings.max_width,
            settings.max_height,
        );

        let chosen_codec = match settings.codec {
            Some(codec) => codec,
            None => {
                let (participants, self_user_id) = self
                    .servers
                    .voice_server()
                    .and_then(|conn| {
                        conn.voice.as_ref().map(|v| {
                            (
                                v.participants.as_slice(),
                                conn.session.self_user().id.as_str(),
                            )
                        })
                    })
                    .unwrap_or((&[], ""));
                let codec = negotiate_codec_for_participants(
                    &self.video_capabilities,
                    participants,
                    self_user_id,
                );
                let viewers_with_caps = participants
                    .iter()
                    .filter(|p| p.user_id != self_user_id)
                    .filter(|p| !participant_decoder_codecs(p.capabilities.as_ref()).is_empty())
                    .count();
                info!(
                    stream = stream.noun(),
                    ?codec,
                    viewers_with_caps,
                    "negotiated video codec for outgoing stream"
                );
                codec
            }
        };

        let enc_cfg = VideoEncoderConfig {
            codec: chosen_codec,
            width: encode_w,
            height: encode_h,
            fps_num: settings.fps_num,
            bitrate_kbps: settings.bitrate_kbps,
            gop_secs: settings.gop_secs,
            chroma_444: settings.chroma_444,
            prefer_hardware: settings.prefer_hardware,
        };

        let encoder = match tokio::task::spawn_blocking(move || FfmpegVideoEncoder::open(enc_cfg))
            .await
        {
            Ok(Ok(enc)) => enc,
            Ok(Err(e)) => {
                warn!(stream = stream.noun(), ?chosen_codec, error = %e, "failed to open video encoder");
                capture.stop();
                self.update_tx
                    .emit(ClientUpdate::Error(format!(
                        "Video encoder for your {} failed to start: {e}",
                        stream.noun()
                    )))
                    .await;
                return;
            }
            Err(_) => {
                capture.stop();
                return;
            }
        };

        // Open optional paired app/system audio capture before signaling `has_audio` to the SFU.
        let audio_capture = match settings.audio_source_id.clone() {
            Some(source_id) => {
                match tokio::task::spawn_blocking(move || {
                    default_backend().open_app_audio_capture(
                        &source_id,
                        StreamConfig::new("Entmoot Stream Audio", 2),
                    )
                })
                .await
                {
                    Ok(Ok(audio)) => Some(audio),
                    Ok(Err(e)) => {
                        warn!(error = %e, "failed to open paired stream audio capture; continuing video-only");
                        None
                    }
                    Err(_) => None,
                }
            }
            None => None,
        };

        let backend_label = encoder.backend_label();
        let wire_codec = proto_codec_from_video(encoder.codec());

        let Some(conn) = self.servers.voice_server_mut() else {
            capture.stop();
            return;
        };
        if conn
            .voice
            .as_ref()
            .is_none_or(|v| v.channel_id != origin_channel_id)
        {
            capture.stop();
            return;
        }

        let stream_info = match conn
            .session
            .start_video_stream(StartVideoStreamRequest {
                kind: stream.wire_kind() as i32,
                codec: wire_codec as i32,
                width: encode_w,
                height: encode_h,
                fps_num: settings.fps_num,
                chroma_444: settings.chroma_444,
                with_audio: audio_capture.is_some(),
            })
            .await
        {
            Ok(info) => info,
            Err(e) => {
                warn!(stream = stream.noun(), error = %e, "start_video_stream RPC failed");
                capture.stop();
                self.update_tx
                    .emit(ClientUpdate::Error(format!(
                        "Failed to publish your {}: {e}",
                        stream.noun()
                    )))
                    .await;
                return;
            }
        };

        let attached_audio = audio_capture
            .filter(|_| stream_info.audio_track_id > 0)
            .map(|audio| AttachedStreamAudio {
                capture: audio,
                audio_track_id: stream_info.audio_track_id,
                bitrate_kbps: settings.audio_bitrate_kbps,
                transport: conn.session.datagram_transport(),
            });

        let video_transport = conn.session.video_transport();
        match VideoPublishEngine::start(
            capture,
            Box::new(encoder),
            VideoPublishStartParams {
                video_track_id: stream_info.video_track_id,
                kind: stream.wire_kind(),
                width: encode_w,
                height: encode_h,
                max_width: settings.max_width,
                max_height: settings.max_height,
                fps_num: settings.fps_num,
                bitrate_kbps: settings.bitrate_kbps,
                chroma_444: settings.chroma_444,
                video_transport,
                attached_audio,
            },
        ) {
            Ok(publisher) => {
                let preview = publisher.preview_slot();
                if let Some(voice) = conn.voice.as_mut() {
                    voice
                        .active_streams
                        .retain(|s| s.video_track_id != stream_info.video_track_id);
                    voice.active_streams.push(stream_info.clone());
                    *voice.publisher_mut(stream) = Some((stream_info.clone(), publisher));
                    let streams = voice.active_streams.clone();
                    self.update_tx
                        .emit(stream.started(stream_info, backend_label, preview))
                        .await;
                    self.update_tx
                        .emit(ClientUpdate::VideoStreamsUpdated(streams))
                        .await;
                    self.play_sound(SoundEffect::StreamStart);
                }
            }
            Err(e) => {
                warn!(stream = stream.noun(), error = %e, "failed to launch VideoPublishEngine");
                let _ = conn
                    .session
                    .stop_video_stream(stream_info.video_track_id)
                    .await;
                self.update_tx
                    .emit(ClientUpdate::Error(format!(
                        "Failed to start your {} publisher: {e}",
                        stream.noun()
                    )))
                    .await;
            }
        }
    }

    /// Handles `event` from the server in `slot`; `None` means its connection closed.
    async fn handle_server_event(&mut self, slot: Slot, event: Option<ServerEvent>) {
        let viewed = slot == Slot::Viewed;
        match event {
            Some(ServerEvent::VoiceRoom(ev)) => {
                self.handle_voice_room_event(slot, ev).await;
            }
            Some(ServerEvent::ChannelsUpdated(channels)) => {
                self.apply_channels_updated(slot, channels).await;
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
                    let self_id = self
                        .servers
                        .viewed
                        .as_ref()
                        .map(|c| c.session.self_user().id.as_str());
                    if let Some(chat_event::Event::MessageCreated(msg)) = &ev.event
                        && let Some(self_id) = self_id
                        && msg.author_id != self_id
                    {
                        self.play_sound(if mention::mentions(&msg.content, self_id) {
                            SoundEffect::Mention
                        } else {
                            SoundEffect::MessageReceived
                        });
                    }
                    self.update_tx.emit(ClientUpdate::ChatEvent(ev)).await;
                }
            }
            Some(ServerEvent::UserUpdated(user)) => {
                if viewed {
                    debug!(user_id = %user.id, online = user.online, "member presence updated");
                    self.update_tx.emit(ClientUpdate::UserUpdated(user)).await;
                }
            }
            Some(ServerEvent::MemberLeft { user_id }) => {
                let we_left = self
                    .servers
                    .get_mut(slot)
                    .is_some_and(|conn| conn.session.self_user().id == user_id);
                if we_left {
                    // On another device; the server closes this connection soon.
                    if let Some(conn) = self.servers.take(slot) {
                        self.finish_leaving(conn, slot).await;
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

    /// Closes `conn`, the server in `slot`, which we left, and removes it from the saved servers.
    async fn finish_leaving(&mut self, conn: ActiveConnection, slot: Slot) {
        let server_name = conn.session.server_name().to_string();
        info!(server = %server_name, ?slot, "left the server");
        if self.config.remove_server(&conn.host, conn.port)
            && let Err(e) = self.store.save_config(&self.config)
        {
            warn!(error = %e, "failed to persist client config");
        }
        self.close_connection(conn, true).await;
        if slot == Slot::Viewed {
            self.update_tx
                .emit(ClientUpdate::Disconnected { reason: None })
                .await;
        }
        self.update_tx
            .emit(ClientUpdate::LeftServer {
                server_name,
                saved_servers: self.config.servers.clone(),
            })
            .await;
        if slot == Slot::Viewed {
            self.view_background().await;
        }
    }

    /// Removes the saved server at `(host, port)` unless we are connected to it.
    async fn remove_saved_server(&mut self, host: &str, port: u16) {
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
        if let Err(e) = self.store.save_config(&self.config) {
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
    async fn close_connection(&self, conn: ActiveConnection, play_leave_sound: bool) {
        if let Some(voice) = conn.voice {
            voice.shutdown();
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
    async fn close_idle_background(&mut self) {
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
            host: conn.host.clone(),
            port: conn.port,
            server_fingerprint: conn.session.server_fingerprint(),
            self_user: conn.session.self_user().clone(),
            channels: conn.channels.clone(),
            users,
            read_states: conn.read_states.clone(),
            voice_channels: conn.voice_channels.clone(),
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
        let attachments = Attachments::new(
            session.blob_transport(),
            server_cache_dir(
                &self.store.image_cache_dir(),
                &fingerprint_hex[..fingerprint_hex.len().min(32)],
            ),
            self.update_tx.clone(),
        );
        ActiveConnection {
            channels: session.initial_channels().to_vec(),
            voice_channels: session.initial_voice_channels().to_vec(),
            read_states: session.initial_read_states().to_vec(),
            session,
            host,
            port,
            pinned_fingerprint,
            voice: None,
            attachments,
        }
    }

    /// Moves us to the AFK channel of the server we are in voice on, once we have not spoken
    /// for its AFK timeout. Called on every telemetry tick while in voice.
    async fn move_to_afk_if_idle(&mut self) {
        let slot = if self
            .servers
            .background
            .as_ref()
            .is_some_and(|c| c.voice.is_some())
        {
            Slot::Background
        } else {
            Slot::Viewed
        };
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        let Some(voice) = conn.voice.as_mut() else {
            return;
        };
        let now = Instant::now();
        let spoken = voice.engine.control().speech_frames();
        if spoken != voice.speech_frames_seen {
            voice.speech_frames_seen = spoken;
            voice.last_spoke = now;
            return;
        }
        let idle = now.duration_since(voice.last_spoke);
        let Some(afk) = afk_move_due(&conn.channels, &voice.channel_id, idle) else {
            return;
        };
        let (afk_id, afk_name) = (afk.id.clone(), afk.name.clone());
        info!(channel_id = %afk_id, idle_secs = idle.as_secs(), "moving to the AFK channel after not speaking");
        if self.join_voice(slot, afk_id).await {
            self.update_tx
                .emit(ClientUpdate::MovedToAfk {
                    channel_name: afk_name,
                    idle,
                })
                .await;
        }
    }

    /// Joins `channel_id` on the server in `slot` and starts the call's audio, ending a call we
    /// are in there. Returns whether we joined; if not, the UI has been told why.
    async fn join_voice(&mut self, slot: Slot, channel_id: String) -> bool {
        self.stop_mic_test().await;
        let Some(bitrate_kbps) = self
            .servers
            .get_mut(slot)
            .map(|conn| conn.voice_bitrate_kbps(&channel_id, self.config.audio_bitrate_kbps))
        else {
            return false;
        };
        let voice_cfg = self.build_voice_config(bitrate_kbps);
        let Some(conn) = self.servers.get_mut(slot) else {
            return false;
        };
        if let Some(prev_voice) = conn.voice.take() {
            prev_voice.shutdown();
        }

        let resp = match conn
            .session
            .join_voice(&channel_id, self.self_muted, self.self_deafened)
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Join voice failed: {e}")))
                    .await;
                return false;
            }
        };
        let engine = match VoiceCallEngine::start(
            Arc::new(default_backend()),
            conn.session.datagram_transport(),
            resp.assigned_voice_track_id,
            self.self_muted,
            self.self_deafened,
            voice_cfg,
        ) {
            Ok(engine) => engine,
            Err(e) => {
                warn!(error = %e, "failed to open OS audio streams; leaving voice");
                let _ = conn.session.leave_voice().await;
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Audio device error: {e}")))
                    .await;
                return false;
            }
        };
        info!(channel_id = %resp.channel_id, track_id = resp.assigned_voice_track_id, bitrate_kbps, "joined voice channel with live audio");
        let video_viewers = VideoViewerManager::new(
            conn.session.video_transport(),
            self.video_pli_tx.clone(),
            true,
        );
        conn.voice = Some(ActiveVoice {
            channel_id: resp.channel_id.clone(),
            assigned_track_id: resp.assigned_voice_track_id,
            bitrate_kbps,
            participants: resp.participants.clone(),
            active_streams: resp.active_streams.clone(),
            track_volumes: HashMap::new(),
            track_mutes: HashMap::new(),
            watched_audio_tracks: HashMap::new(),
            engine,
            screen_publisher: None,
            webcam_publisher: None,
            video_viewers,
            speech_frames_seen: 0,
            last_spoke: Instant::now(),
        });
        self.update_tx
            .emit(ClientUpdate::VoiceJoined {
                channel_id: resp.channel_id,
                assigned_track_id: resp.assigned_voice_track_id,
                participants: resp.participants,
                active_streams: resp.active_streams,
                active_speakers: resp.active_speaker_user_ids,
                bitrate_kbps,
            })
            .await;
        self.play_sound(SoundEffect::VoiceJoin);
        true
    }

    /// Handles `conn`, the server in `slot`, closing unexpectedly: ends our call on it and
    /// starts reconnecting to it, to rejoin the call too.
    async fn connection_lost(&mut self, slot: Slot, conn: ActiveConnection) {
        let server_name = conn.session.server_name().to_string();
        let voice_channel_id = conn.voice.as_ref().map(|v| v.channel_id.clone());
        let uri = InviteUri::new(conn.host.clone(), conn.port, conn.pinned_fingerprint, None);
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
            voice.shutdown();
            self.play_sound(SoundEffect::VoiceLeave);
        }
        conn.session.close().await;
        self.update_tx
            .emit(ClientUpdate::ConnectionLost {
                host: uri.host.clone(),
                port: uri.port,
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
            self.reconnect_tx.clone(),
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
    async fn finish_reconnect(&mut self, done: ReconnectDone) {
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
                let reason = format!("Lost the connection to {server_name}: {e}");
                match slot {
                    Slot::Viewed => {
                        self.update_tx
                            .emit(ClientUpdate::Disconnected {
                                reason: Some(reason),
                            })
                            .await;
                        self.view_background().await;
                    }
                    Slot::Background => {
                        self.update_tx.emit(ClientUpdate::VoiceLeft).await;
                        self.update_tx.emit(ClientUpdate::Error(reason)).await;
                    }
                }
                return;
            }
        };
        info!(server = %session.server_name(), ?slot, "reconnected to the server");
        let uri = &reconnect.uri;
        let conn = self.open_connection(session, uri.host.clone(), uri.port, uri.fingerprint);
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

    /// Saves `avatar` as ours (or removes ours), tells the UI, and sets it on the servers we are
    /// connected to.
    async fn replace_avatar(&mut self, avatar: Option<LocalAvatar>) {
        let path = self.store.avatar_path();
        let saved = match &avatar {
            Some(avatar) => avatar.save(&path),
            None => avatar::remove_saved(&path),
        };
        if let Err(e) = saved {
            warn!(path = %path.display(), error = %e, "failed to save our avatar");
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Could not save your avatar: {e}"
                )))
                .await;
            return;
        }
        info!(avatar = ?avatar.as_ref().map(|a| a.hash), "avatar changed");
        self.update_tx
            .emit(ClientUpdate::AvatarChanged(
                avatar.as_ref().map(|a| a.image.clone()),
            ))
            .await;
        self.avatar = avatar;
        for slot in [Slot::Viewed, Slot::Background] {
            self.sync_avatar(slot, true, true).await;
        }
    }

    /// Sets our avatar on the server just connected to in `slot`, unless neither it nor we
    /// have one.
    async fn sync_avatar_on_connect(&mut self, slot: Slot) {
        let server_has_one = self
            .servers
            .get_mut(slot)
            .is_some_and(|conn| conn.session.self_user().avatar_hash.is_some());
        if self.avatar.is_some() || server_has_one {
            self.sync_avatar(slot, false, true).await;
        }
    }

    /// Sets our avatar (or its absence) on the server in `slot`. If the server lacks the image
    /// and `may_upload`, uploads it in the background and tries again once it is there.
    /// Failures are logged, and shown if the user is waiting for the avatar (`interactive`).
    async fn sync_avatar(&mut self, slot: Slot, interactive: bool, may_upload: bool) {
        let image = self.avatar.as_ref().map(|a| a.hash);
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        let error = match conn.session.set_avatar(image).await {
            Ok(avatar_hash) => {
                debug!(server = %conn.session.server_name(), ?avatar_hash, "avatar set on the server");
                return;
            }
            Err(ClientError::ServerRejected { code, .. }) if code == "NOT_FOUND" && may_upload => {
                if let Some(avatar) = &self.avatar {
                    let blobs = conn.session.blob_transport();
                    let (host, port) = (conn.host.clone(), conn.port);
                    let (hash, png) = (avatar.hash, avatar.png.clone());
                    let tx = self.avatar_tx.clone();
                    debug!(server = %conn.session.server_name(), %hash, "uploading our avatar");
                    tokio::spawn(async move {
                        let result = blobs
                            .upload(hash, png.len() as u64, Cursor::new(png), |_| {})
                            .await
                            .map(|_| ())
                            .map_err(|e| e.to_string());
                        let _ = tx
                            .send(AvatarEvent::Uploaded {
                                host,
                                port,
                                hash,
                                interactive,
                                result,
                            })
                            .await;
                    });
                }
                return;
            }
            Err(e) => e.to_string(),
        };
        let server = conn.session.server_name().to_string();
        self.avatar_failed(&server, interactive, error).await;
    }

    /// Logs that our avatar could not be set on `server`, and tells the user if they are
    /// waiting for it.
    async fn avatar_failed(&self, server: &str, interactive: bool, error: String) {
        warn!(%server, %error, "failed to set our avatar on the server");
        if interactive {
            self.update_tx
                .emit(ClientUpdate::Error(format!(
                    "Could not set your avatar on {server}: {error}"
                )))
                .await;
        }
    }

    async fn handle_avatar_event(&mut self, event: AvatarEvent) {
        match event {
            AvatarEvent::Made { request, result } => {
                if request != self.avatar_request {
                    debug!(request, "dropped an avatar picked before the latest one");
                    return;
                }
                match result {
                    Ok(avatar) => self.replace_avatar(Some(avatar)).await,
                    Err(e) => {
                        warn!(error = %e, "failed to make an avatar of the picked image");
                        self.update_tx
                            .emit(ClientUpdate::Error(format!(
                                "Could not use that image as your avatar: {e}"
                            )))
                            .await;
                    }
                }
            }
            AvatarEvent::Uploaded {
                host,
                port,
                hash,
                interactive,
                result,
            } => {
                // Our avatar changed meanwhile, and is being set separately.
                if self.avatar.as_ref().map(|a| a.hash) != Some(hash) {
                    return;
                }
                let slot = [Slot::Viewed, Slot::Background].into_iter().find(|&slot| {
                    self.servers
                        .get_mut(slot)
                        .is_some_and(|conn| conn.host == host && conn.port == port)
                });
                let Some(slot) = slot else {
                    return;
                };
                match result {
                    Ok(()) => self.sync_avatar(slot, interactive, false).await,
                    Err(error) => {
                        let server = self
                            .servers
                            .get_mut(slot)
                            .map(|conn| conn.session.server_name().to_string())
                            .unwrap_or(host);
                        self.avatar_failed(&server, interactive, error).await;
                    }
                }
            }
        }
    }

    /// Applies a new channel list for the server in `slot`, leaving voice first if our voice
    /// channel is no longer in it (the server removes everyone from a deleted channel's room).
    async fn apply_channels_updated(&mut self, slot: Slot, channels: Vec<ChannelInfo>) {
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
                voice.shutdown();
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

    async fn handle_voice_room_event(
        &mut self,
        slot: Slot,
        ev: entmoot_proto::wire::VoiceRoomEvent,
    ) {
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        let self_user_id = conn.session.self_user().id.clone();
        if let Some(voice_room_event::Event::Kicked(kicked)) = ev.event {
            if let Some(voice) = conn.voice.take_if(|v| v.channel_id == ev.channel_id) {
                voice.shutdown();
                info!(channel_id = %ev.channel_id, by_user_id = %kicked.by_user_id, "removed from voice by an admin");
                self.play_sound(SoundEffect::VoiceLeave);
                // Before `VoiceLeft`, while the UI still knows the server we were in voice on.
                self.update_tx
                    .emit(ClientUpdate::KickedFromVoice {
                        channel_id: ev.channel_id,
                        by_user_id: kicked.by_user_id,
                    })
                    .await;
                self.update_tx.emit(ClientUpdate::VoiceLeft).await;
            }
            return;
        }
        if let Some(voice_room_event::Event::Moved(moved)) = ev.event {
            let still_in_from = conn
                .voice
                .as_ref()
                .is_some_and(|v| v.channel_id == ev.channel_id);
            if still_in_from && moved.target_channel_id != ev.channel_id {
                info!(
                    from_channel_id = %ev.channel_id,
                    target_channel_id = %moved.target_channel_id,
                    by_user_id = %moved.by_user_id,
                    "moved to another voice channel by an admin"
                );
                if self.join_voice(slot, moved.target_channel_id.clone()).await {
                    self.play_sound(SoundEffect::VoiceJoin);
                    self.update_tx
                        .emit(ClientUpdate::MovedInVoice {
                            channel_id: moved.target_channel_id,
                            by_user_id: moved.by_user_id,
                        })
                        .await;
                }
            }
            return;
        }
        let Some(voice) = conn.voice.as_mut() else {
            return;
        };
        if voice.channel_id != ev.channel_id {
            return;
        }

        let mut cue: Option<SoundEffect> = None;

        match ev.event {
            Some(voice_room_event::Event::Joined(peer)) => {
                let is_new_remote = peer.user_id != self_user_id
                    && !voice.participants.iter().any(|p| p.user_id == peer.user_id);
                voice.participants.retain(|p| p.user_id != peer.user_id);
                voice.participants.push(peer);
                voice
                    .participants
                    .sort_by(|a, b| a.display_name.cmp(&b.display_name));
                if is_new_remote && !self.self_deafened {
                    cue = Some(SoundEffect::PeerJoin);
                }
                self.update_tx
                    .emit(ClientUpdate::VoiceParticipantsUpdated(
                        voice.participants.clone(),
                    ))
                    .await;
            }
            Some(voice_room_event::Event::LeftUserId(uid)) => {
                let was_remote_member =
                    uid != self_user_id && voice.participants.iter().any(|p| p.user_id == uid);
                if let Some(leaving) = voice.participants.iter().find(|p| p.user_id == uid) {
                    let track_id = leaving.voice_track_id;
                    voice.track_volumes.remove(&track_id);
                    voice.track_mutes.remove(&track_id);
                    voice.engine.control().remove_track(track_id);
                }
                voice.participants.retain(|p| p.user_id != uid);
                if was_remote_member && !self.self_deafened {
                    cue = Some(SoundEffect::PeerLeave);
                }
                self.update_tx
                    .emit(ClientUpdate::VoiceParticipantsUpdated(
                        voice.participants.clone(),
                    ))
                    .await;
            }
            Some(voice_room_event::Event::StateUpdated(peer)) => {
                if let Some(existing) = voice
                    .participants
                    .iter_mut()
                    .find(|p| p.user_id == peer.user_id)
                {
                    *existing = peer;
                }
                self.update_tx
                    .emit(ClientUpdate::VoiceParticipantsUpdated(
                        voice.participants.clone(),
                    ))
                    .await;
            }
            Some(voice_room_event::Event::StreamStarted(info)) => {
                let is_new_remote = info.owner_user_id != self_user_id
                    && !voice
                        .active_streams
                        .iter()
                        .any(|s| s.video_track_id == info.video_track_id);
                voice
                    .active_streams
                    .retain(|s| s.video_track_id != info.video_track_id);
                voice.active_streams.push(info);
                if is_new_remote && !self.self_deafened {
                    cue = Some(SoundEffect::StreamStart);
                }
                self.update_tx
                    .emit(ClientUpdate::VideoStreamsUpdated(
                        voice.active_streams.clone(),
                    ))
                    .await;
            }
            Some(voice_room_event::Event::StreamStoppedTrackId(track_id)) => {
                let was_remote = voice
                    .active_streams
                    .iter()
                    .any(|s| s.video_track_id == track_id && s.owner_user_id != self_user_id);
                voice
                    .active_streams
                    .retain(|s| s.video_track_id != track_id);

                let mut unwatched = false;
                if voice.video_viewers.is_watching(track_id) {
                    voice.video_viewers.unwatch_track(track_id);
                    unwatched = true;
                }
                if let Some(audio_track_id) = voice.watched_audio_tracks.remove(&track_id) {
                    voice.engine.control().remove_track(audio_track_id);
                }

                let stopped_own = voice.stop_own_publisher(track_id);
                if (was_remote || stopped_own.is_some()) && !self.self_deafened {
                    cue = Some(SoundEffect::StreamStop);
                }

                let streams = voice.active_streams.clone();
                if unwatched {
                    self.update_tx
                        .emit(ClientUpdate::VideoStreamUnwatched { track_id })
                        .await;
                }
                if let Some(stream) = stopped_own {
                    self.update_tx.emit(stream.stopped()).await;
                }
                self.update_tx
                    .emit(ClientUpdate::VideoStreamsUpdated(streams))
                    .await;
            }
            Some(voice_room_event::Event::ActiveSpeakers(speakers)) => {
                self.update_tx
                    .emit(ClientUpdate::ActiveSpeakersUpdated(speakers.user_ids))
                    .await;
            }
            Some(voice_room_event::Event::KeyframeRequestedTrackId(track_id)) => {
                if let Some(publisher) = voice.own_publisher(track_id) {
                    publisher.control().request_keyframe();
                }
            }
            Some(voice_room_event::Event::StreamViewers(viewers)) => {
                self.update_tx
                    .emit(ClientUpdate::StreamViewersUpdated {
                        track_id: viewers.video_track_id,
                        user_ids: viewers.user_ids,
                    })
                    .await;
            }
            // Handled before the room's state is borrowed.
            Some(voice_room_event::Event::Kicked(_) | voice_room_event::Event::Moved(_)) | None => {
            }
        }

        if let Some(effect) = cue {
            self.play_sound(effect);
        }
    }
}

fn update_local_participant(
    voice: &mut ActiveVoice,
    self_user_id: &str,
    self_muted: bool,
    self_deafened: bool,
) {
    if let Some(p) = voice
        .participants
        .iter_mut()
        .find(|p| p.user_id == self_user_id)
    {
        p.self_muted = self_muted;
        p.self_deafened = self_deafened;
    }
}

/// The AFK channel among `channels` to move to from voice channel `current` after `idle`
/// without speaking, once that reaches its timeout; `None` if there is none or we are in it.
fn afk_move_due<'a>(
    channels: &'a [ChannelInfo],
    current: &str,
    idle: Duration,
) -> Option<&'a ChannelInfo> {
    channels
        .iter()
        .find(|c| c.afk_timeout_secs > 0 && c.kind == ChannelKind::ChannelVoice as i32)
        .filter(|afk| {
            afk.id != current && idle >= Duration::from_secs(u64::from(afk.afk_timeout_secs))
        })
}

/// Opus bitrate to send voice at: `preferred_kbps`, lowered to a channel's `cap_kbps` (`0` =
/// no cap).
fn capped_voice_bitrate_kbps(preferred_kbps: u32, cap_kbps: u32) -> u32 {
    if cap_kbps == 0 {
        preferred_kbps
    } else {
        preferred_kbps.min(cap_kbps)
    }
}

/// Host and port to put in an invite: the server's configured public address, unless it is
/// unset or loopback (the default `public_host`), in which case the address this client used.
///
/// A server owner usually connects through `127.0.0.1`, which is useless to anyone else, while
/// a member connecting from outside knows a working address even if the owner never set one.
fn invite_address(
    public_host: &str,
    public_port: u32,
    connected_host: &str,
    connected_port: u16,
) -> (String, u16) {
    let host = public_host.trim();
    let unusable = host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified());
    match u16::try_from(public_port) {
        Ok(port) if port != 0 && !unusable => (host.to_string(), port),
        _ => (connected_host.to_string(), connected_port),
    }
}

/// Replaces generic Windows WASAPI fallback labels (`"Process <pid>"` or `@...` resource paths)
/// with the matching window title from `capture_targets` when available.
fn enrich_app_audio_names(sources: &mut [AudioAppSource], capture_targets: &[CaptureTargetInfo]) {
    for src in sources.iter_mut() {
        let Some(pid) = src.process_id else {
            continue;
        };
        let is_fallback = src.name.trim().is_empty()
            || src.name.starts_with('@')
            || src.name == format!("Process {pid}");
        if !is_fallback {
            continue;
        }
        if let Some(target) = capture_targets
            .iter()
            .find(|t| t.process_id == Some(pid) && !t.name.trim().is_empty())
        {
            src.name = target.name.clone();
        }
    }
    let split = sources
        .first()
        .is_some_and(|s| s.id == entmoot_audio::SYSTEM_AUDIO_SOURCE_ID)
        .into();
    sources[split..].sort_by_key(|a| a.name.to_lowercase());
}

#[cfg(test)]
mod tests {
    use entmoot_audio::{AudioAppSource, SYSTEM_AUDIO_SOURCE_ID};
    use entmoot_video::{CaptureSourceKind, CaptureTargetInfo};

    use super::{afk_move_due, capped_voice_bitrate_kbps, enrich_app_audio_names, invite_address};

    #[test]
    fn idle_members_move_to_the_afk_channel_once_its_timeout_passes() {
        use std::time::Duration;

        use entmoot_proto::wire::{ChannelInfo, ChannelKind};

        let voice = |id: &str, afk_timeout_secs| ChannelInfo {
            id: id.into(),
            name: id.into(),
            kind: ChannelKind::ChannelVoice as i32,
            afk_timeout_secs,
            ..ChannelInfo::default()
        };
        let minutes = |m: u64| Duration::from_secs(m * 60);
        let channels = [voice("lounge", 0), voice("afk", 300)];
        let due = |current, idle| afk_move_due(&channels, current, idle).map(|c| c.id.as_str());

        assert_eq!(due("lounge", minutes(4)), None);
        assert_eq!(due("lounge", minutes(5)), Some("afk"));
        assert_eq!(due("afk", minutes(60)), None, "already there");
        // No AFK channel, or only a text channel claiming it: nowhere to go.
        assert_eq!(afk_move_due(&channels[..1], "lounge", minutes(60)), None);
        let text = ChannelInfo {
            kind: ChannelKind::ChannelText as i32,
            ..voice("chat", 60)
        };
        assert_eq!(afk_move_due(&[text], "lounge", minutes(60)), None);
    }

    #[test]
    fn app_audio_fallback_names_use_matching_window_titles() {
        let targets = vec![CaptureTargetInfo {
            id: "window:1".into(),
            name: "Firefox — Entmoot".into(),
            kind: CaptureSourceKind::Window,
            width: 1920,
            height: 1080,
            process_id: Some(4242),
        }];
        let mut sources = vec![
            AudioAppSource {
                id: SYSTEM_AUDIO_SOURCE_ID.into(),
                name: "System Audio (excluding Entmoot)".into(),
                process_id: None,
            },
            AudioAppSource {
                id: "pid:9000".into(),
                name: "Spotify".into(),
                process_id: Some(9000),
            },
            AudioAppSource {
                id: "pid:4242".into(),
                name: "Process 4242".into(),
                process_id: Some(4242),
            },
        ];
        enrich_app_audio_names(&mut sources, &targets);
        assert_eq!(sources[0].id, SYSTEM_AUDIO_SOURCE_ID);
        assert_eq!(sources[1].name, "Firefox — Entmoot");
        assert_eq!(sources[2].name, "Spotify");
    }

    #[test]
    fn voice_bitrate_is_lowered_to_the_channel_cap() {
        assert_eq!(capped_voice_bitrate_kbps(192, 96), 96);
        assert_eq!(capped_voice_bitrate_kbps(64, 96), 64);
        // Text channels and channels from before caps existed have none.
        assert_eq!(capped_voice_bitrate_kbps(320, 0), 320);
    }

    #[test]
    fn invite_address_prefers_configured_public_host() {
        assert_eq!(
            invite_address("voice.example.org", 4433, "127.0.0.1", 4433),
            ("voice.example.org".to_string(), 4433)
        );
        assert_eq!(
            invite_address("203.0.113.7", 5000, "127.0.0.1", 4433),
            ("203.0.113.7".to_string(), 5000)
        );
    }

    #[test]
    fn invite_address_falls_back_to_connected_address_when_unconfigured() {
        for host in ["", "127.0.0.1", "localhost", "::1", "[::1]", "0.0.0.0"] {
            assert_eq!(
                invite_address(host, 4433, "198.51.100.2", 4433),
                ("198.51.100.2".to_string(), 4433),
                "public_host {host:?}"
            );
        }
        // Servers that predate the fields send no port.
        assert_eq!(
            invite_address("voice.example.org", 0, "198.51.100.2", 4433),
            ("198.51.100.2".to_string(), 4433)
        );
    }
}
