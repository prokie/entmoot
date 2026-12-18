//! Headless Entmoot client engine.
//!
//! Owns Ed25519 client identity management, persistent server profiles, TOFU-pinned QUIC
//! connections, authenticated control-stream RPCs, global Push-to-Talk hotkeys, and the
//! full-duplex voice-call engine, completely decoupled from any UI framework.

pub mod attachments;
pub mod avatar;
pub mod blobs;
pub mod client;
pub mod identity;
pub mod mention;
pub mod ptt;
pub mod runtime;
pub mod storage;
#[cfg(feature = "self-update")]
pub use entmoot_updater as update;
pub mod video;
pub mod voice;

pub use attachments::{
    DecodedImage, ImageFrame, UploadId, load_image, save_blob, server_cache_dir,
};
pub use blobs::{BlobTransport, BlobUploadOutcome, UploadedBlob};
pub use client::{
    ChannelChanges, ClientError, ClientSession, MessagePage, PathTelemetry, PendingGopStream,
    ServerEvent, VideoGopReceiver, VideoGopSender, VideoStreamTransport, VoiceDatagramTransport,
};
pub use entmoot_audio::{
    AudioAppSource, AudioDeviceInfo, AudioDeviceKind, AudioTrackCodecInfo, JitterStats,
    MicTestSnapshot, NoiseSuppressionMode, OpusBandwidth, OpusMode, SUPPORTED_CLIP_EXTENSIONS,
    SYSTEM_AUDIO_SOURCE_ID, SoundEffect, TrackActivity, VoiceDspConfig,
};
pub use entmoot_video::{CaptureSourceKind, CaptureTargetInfo, CaptureThumbnail, WebcamDeviceInfo};
pub use identity::{ClientIdentity, IdentityError};
pub use ptt::{GlobalPttListener, PttKey, PttStatus};
pub use runtime::{ClientCommand, ClientUpdate, Departure, ListedInvite, run_client_actor};
pub use storage::{ClientConfig, ClientProfileStore, SavedInputMode, SavedServer, StorageError};
#[cfg(feature = "self-update")]
pub use update::{AvailableUpdate, CURRENT_VERSION, UpdateStatus};
pub use video::{
    AttachedStreamAudio, DecodedVideoFrame, ScreenShareConfig, StreamQuality, VideoEngineError,
    VideoFrameSlot, VideoPublishControl, VideoPublishEngine, VideoPublishStartParams,
    VideoPublishTelemetry, VideoTelemetrySnapshot, VideoViewerManager, VideoViewerTelemetry,
    WebcamShareConfig, capabilities_to_proto, compute_encode_dimensions,
    negotiate_codec_for_participants, participant_decoder_codecs, proto_codec_from_video,
    video_codec_from_proto,
};
pub use voice::{
    RemoteTrackTelemetry, VoiceCallEngine, VoiceControlHandle, VoiceEngineConfig, VoiceEngineError,
    VoiceTelemetrySnapshot,
};
