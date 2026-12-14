//! Audiophile voice & screen-audio engine for Entmoot.
//!
//! Provides:
//! - 48 kHz fullband Opus encoding & decoding (`libopus` via `opusic-sys`) with in-band FEC, PLC, and DTX
//! - Per-track adaptive jitter buffering with 32-bit sequence unwrapping and FEC lookahead
//! - Zero-allocation stereo mixing with per-user volume (`0%..=200%`), mute, automatic stream
//!   ducking, speaking-activity telemetry, and a transparent `-1 dBFS` soft limiter
//! - Lock-free SPSC ring-buffer OS audio backends (Linux PipeWire, Windows WASAPI)

pub mod backend;
pub mod clip;
pub mod codec;
pub mod dsp;
pub mod io;
pub mod jitter;
pub mod mic_test;
pub mod mixer;
pub mod sounds;
pub mod vad;

pub use backend::{NativeAudioBackend, default_backend};
pub use clip::{ClipDecodeError, DecodedAudioClip, SUPPORTED_CLIP_EXTENSIONS, decode_audio_clip};
pub use codec::{
    AudioError, AudioProfile, AudioTrackCodecInfo, EncodedFrameInfo, FrameDurationMode,
    MAX_OPUS_PACKET_BYTES, OpusBandwidth, OpusMode, OpusVoiceDecoder, OpusVoiceEncoder,
    SAMPLE_RATE, inspect_audio_packet,
};
pub use dsp::{
    DSP_SUBFRAME_SAMPLES, DspFrameMetrics, NoiseSuppressionMode, VoiceDspChain, VoiceDspConfig,
};
pub use io::{
    AudioAppSource, AudioBackend, AudioDeviceInfo, AudioDeviceKind, AudioIoError, CaptureStream,
    DEFAULT_RING_CAPACITY_FRAMES, PlaybackStream, SYSTEM_AUDIO_SOURCE_ID, StopHandle, StreamConfig,
    StreamTelemetry,
};
pub use jitter::{JitterBuffer, JitterBufferConfig, JitterStats, PopResult};
pub use mic_test::{LocalMicTest, LocalMicTestHandle, MicTestError, MicTestSnapshot};
pub use mixer::{
    AudioMixer, MAX_TRACK_VOLUME, SPEAKING_RMS_THRESHOLD, SoftLimiter, TrackActivity, TrackControl,
};
pub use sounds::{SoundEffect, SoundPlayer};
pub use vad::{GateDecision, InputMode, VoiceActivityGate};
