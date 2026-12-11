//! Local microphone -> 48 kHz Opus -> JitterBuffer -> AudioMixer -> speaker loopback harness.
//!
//! Run with: `cargo run -p entmoot-audio --example voice_loopback`
//! Use headphones to avoid acoustic feedback until Phase 2 adds AEC3.

use std::time::{Duration, Instant};

use bytes::Bytes;
use entmoot_audio::{
    AudioBackend, AudioMixer, AudioProfile, FrameDurationMode, JitterBufferConfig,
    MAX_OPUS_PACKET_BYTES, OpusVoiceEncoder, StreamConfig, VoiceDspChain, VoiceDspConfig,
    default_backend,
};
use tracing::info;
use tracing_subscriber::EnvFilter;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let profile = AudioProfile::DEFAULT_VOICE_STEREO;
    let frame_mode = FrameDurationMode::Ms10;
    let backend = default_backend();

    let mut capture = backend.open_capture(StreamConfig::new(
        "Entmoot Voice Capture",
        profile.channels() as u16,
    ))?;
    let mut playback = backend.open_playback(StreamConfig::new("Entmoot Voice Playback", 2))?;

    let mut encoder = OpusVoiceEncoder::new(1, profile, frame_mode)?;
    let mut dsp = VoiceDspChain::new(profile.channels(), VoiceDspConfig::default())?;
    let mut mixer = AudioMixer::new(frame_mode, JitterBufferConfig::default());

    let mut mic_frame = vec![0.0f32; encoder.expected_pcm_len()];
    let mut opus_packet = [0u8; MAX_OPUS_PACKET_BYTES];
    let mut mix_frame = vec![0.0f32; mixer.expected_stereo_pcm_len()];

    info!(
        ?profile,
        frame_ms = frame_mode.duration_us() / 1_000,
        "voice loopback running (use headphones; press Ctrl-C to stop)"
    );

    let mut last_report = Instant::now();
    let mut frames_encoded: u64 = 0;
    let mut bytes_encoded: u64 = 0;

    loop {
        if capture.try_read_frame(&mut mic_frame) {
            dsp.process_capture_in_place(&mut mic_frame)?;
            let info = encoder.encode_frame(&mic_frame, &mut opus_packet)?;
            frames_encoded += 1;
            bytes_encoded += info.payload_len as u64;

            mixer.push_packet(
                info.header,
                Bytes::copy_from_slice(&opus_packet[..info.payload_len]),
            )?;
            mixer.mix_frame(&mut mix_frame)?;
            dsp.feed_render_reference(&mix_frame);
            playback.write_samples(&mix_frame);
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }

        if last_report.elapsed() >= Duration::from_secs(3) {
            let elapsed_s = last_report.elapsed().as_secs_f64();
            let kbps = (bytes_encoded as f64 * 8.0) / (elapsed_s * 1000.0);
            let activity = mixer.track_activity(1).unwrap_or_default();
            info!(
                frames_encoded,
                bitrate_kbps = format_args!("{kbps:.1}"),
                rms = format_args!("{:.3}", activity.rms_level),
                speaking = activity.speaking,
                capture_xruns = capture.telemetry().xruns(),
                playback_xruns = playback.telemetry().xruns(),
                "loopback telemetry"
            );
            bytes_encoded = 0;
            last_report = Instant::now();
        }
    }
}
