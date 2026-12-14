mod common;

use std::f32::consts::TAU;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{TestServer, first_channel};
use entmoot_audio::{
    AudioBackend, AudioIoError, AudioProfile, CaptureStream, FrameDurationMode, InputMode,
    JitterBufferConfig, PlaybackStream, SAMPLE_RATE, StopHandle, StreamConfig, StreamTelemetry,
    VoiceDspConfig,
};
use entmoot_client_core::{VoiceCallEngine, VoiceEngineConfig};
use entmoot_proto::wire::ChannelKind;

struct NoopStop;
impl StopHandle for NoopStop {}

struct MockAudioBackend {
    capacity_samples: usize,
    capture_rx: Mutex<Option<rtrb::Consumer<f32>>>,
    playback_tx: Mutex<Option<rtrb::Producer<f32>>>,
    /// Test-side ends of streams opened after the first ones, as when a device is plugged in.
    reopened_mics: Mutex<Vec<rtrb::Producer<f32>>>,
    reopened_speakers: Mutex<Vec<rtrb::Consumer<f32>>>,
}

struct MockAudioEndpoints {
    backend: Arc<MockAudioBackend>,
    mic_tx: rtrb::Producer<f32>,
    speaker_rx: rtrb::Consumer<f32>,
}

impl MockAudioEndpoints {
    fn new(capacity_samples: usize) -> Self {
        let (mic_tx, capture_rx) = rtrb::RingBuffer::<f32>::new(capacity_samples);
        let (playback_tx, speaker_rx) = rtrb::RingBuffer::<f32>::new(capacity_samples);
        Self {
            backend: Arc::new(MockAudioBackend {
                capacity_samples,
                capture_rx: Mutex::new(Some(capture_rx)),
                playback_tx: Mutex::new(Some(playback_tx)),
                reopened_mics: Mutex::new(Vec::new()),
                reopened_speakers: Mutex::new(Vec::new()),
            }),
            mic_tx,
            speaker_rx,
        }
    }

    /// Unplugs the microphone and waits until the engine has opened a new one.
    async fn replug_mic(&mut self) {
        let (dummy, _) = rtrb::RingBuffer::new(1);
        drop(std::mem::replace(&mut self.mic_tx, dummy));
        self.mic_tx = wait_for(&self.backend.reopened_mics, "a reopened microphone").await;
    }

    /// Unplugs the speakers and waits until the engine has opened new ones.
    async fn replug_speakers(&mut self) {
        let (_, dummy) = rtrb::RingBuffer::new(1);
        drop(std::mem::replace(&mut self.speaker_rx, dummy));
        self.speaker_rx = wait_for(&self.backend.reopened_speakers, "reopened speakers").await;
    }
}

async fn wait_for<T>(slot: &Mutex<Vec<T>>, what: &str) -> T {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(end) = slot.lock().unwrap().pop() {
            return end;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

impl AudioBackend for MockAudioBackend {
    fn open_capture(&self, cfg: StreamConfig) -> Result<CaptureStream, AudioIoError> {
        let consumer = self.capture_rx.lock().unwrap().take().unwrap_or_else(|| {
            let (mic, consumer) = rtrb::RingBuffer::new(self.capacity_samples);
            self.reopened_mics.lock().unwrap().push(mic);
            consumer
        });
        Ok(CaptureStream::new(
            consumer,
            cfg.channels,
            Arc::new(StreamTelemetry::default()),
            Box::new(NoopStop),
        ))
    }

    fn open_playback(&self, cfg: StreamConfig) -> Result<PlaybackStream, AudioIoError> {
        let producer = self.playback_tx.lock().unwrap().take().unwrap_or_else(|| {
            let (producer, speaker) = rtrb::RingBuffer::new(self.capacity_samples);
            self.reopened_speakers.lock().unwrap().push(speaker);
            producer
        });
        Ok(PlaybackStream::new(
            producer,
            cfg.channels,
            Arc::new(StreamTelemetry::default()),
            Box::new(NoopStop),
        ))
    }
}

fn stereo_sine_frame(freq_hz: f32, frame_idx: usize, samples_per_ch: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(samples_per_ch * 2);
    let offset = frame_idx * samples_per_ch;
    for i in 0..samples_per_ch {
        let t = (offset + i) as f32 / SAMPLE_RATE as f32;
        let s = (TAU * freq_hz * t).sin() * 0.5;
        out.push(s);
        out.push(-s);
    }
    out
}

fn push_all(producer: &mut rtrb::Producer<f32>, samples: &[f32]) {
    for &s in samples {
        producer.push(s).expect("mock mic ring should have space");
    }
}

async fn read_stereo_frame(
    consumer: &mut rtrb::Consumer<f32>,
    stereo_len: usize,
    timeout: Duration,
) -> Vec<f32> {
    let deadline = Instant::now() + timeout;
    let mut frame = vec![0.0f32; stereo_len];
    loop {
        if consumer.slots() >= stereo_len {
            for slot in &mut frame {
                *slot = consumer.pop().unwrap();
            }
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {stereo_len} playback samples (had {})",
            consumer.slots()
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn rms(samples: &[f32]) -> f32 {
    let sum_sq: f32 = samples.iter().map(|&s| s * s).sum();
    (sum_sq / samples.len() as f32).sqrt()
}

#[tokio::test]
async fn two_clients_stream_real_48khz_stereo_opus_over_quic() {
    let server = TestServer::start("OpusCallTest").await;
    let mut alice = server.connect_owner("Alice").await;
    let mut bob = server.connect_member(&mut alice, "Bob").await;

    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);

    let alice_join = alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let bob_join = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    let samples_per_ch = FrameDurationMode::Ms10.samples_per_channel();
    let stereo_frame_len = samples_per_ch * 2;
    let mut alice_io = MockAudioEndpoints::new(stereo_frame_len * 32);
    let mut bob_io = MockAudioEndpoints::new(stereo_frame_len * 32);

    let voice_cfg = VoiceEngineConfig {
        profile: AudioProfile::DEFAULT_VOICE_STEREO,
        frame_mode: FrameDurationMode::Ms10,
        input_mode: InputMode::default(),
        dsp: VoiceDspConfig::BYPASS,
        jitter_config: JitterBufferConfig {
            initial_depth_frames: 2,
            ..JitterBufferConfig::default()
        },
        ..VoiceEngineConfig::default()
    };

    let alice_engine = VoiceCallEngine::start(
        alice_io.backend.clone(),
        alice.datagram_transport(),
        alice_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg.clone(),
    )
    .unwrap();
    let bob_engine = VoiceCallEngine::start(
        bob_io.backend.clone(),
        bob.datagram_transport(),
        bob_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg,
    )
    .unwrap();

    let alice_ctl = alice_engine.control();
    let bob_ctl = bob_engine.control();

    // 1. Feed 10 frames (100 ms) of 440 Hz stereo audio into Alice's mic.
    for f in 0..10 {
        let pcm = stereo_sine_frame(440.0, f, samples_per_ch);
        push_all(&mut alice_io.mic_tx, &pcm);
    }

    // Wait until Bob's QUIC ingress has received at least 8 Opus packets from Alice via SFU.
    let deadline = Instant::now() + Duration::from_secs(3);
    while bob_ctl.telemetry_snapshot().packets_received < 8 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Opus packets at Bob (sent={}, recv={})",
            alice_ctl.telemetry_snapshot().packets_sent,
            bob_ctl.telemetry_snapshot().packets_received
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Drain frames from Bob's speaker ring buffer until we observe strong decoded 440 Hz energy.
    let mut peak_rms = 0.0f32;
    for _ in 0..10 {
        let frame = read_stereo_frame(
            &mut bob_io.speaker_rx,
            stereo_frame_len,
            Duration::from_secs(2),
        )
        .await;
        peak_rms = peak_rms.max(rms(&frame));
    }
    assert!(
        peak_rms > 0.2,
        "expected strong decoded 440 Hz Opus signal at Bob's speaker (peak_rms={peak_rms})"
    );

    let bob_snap = bob_ctl.telemetry_snapshot();
    let alice_track = bob_snap
        .remote_tracks
        .get(&alice_join.assigned_voice_track_id)
        .expect("Bob's mixer telemetry must track Alice's voice_track_id");
    assert!(
        alice_track.activity.speaking,
        "Alice should be marked speaking in Bob's telemetry"
    );

    // 2. Bob locally mutes Alice -> subsequent mixed playback frames drop to complete silence.
    bob_ctl.set_track_muted(alice_join.assigned_voice_track_id, true);
    let rx_before_mute = bob_ctl.telemetry_snapshot().packets_received;
    for f in 10..16 {
        let pcm = stereo_sine_frame(440.0, f, samples_per_ch);
        push_all(&mut alice_io.mic_tx, &pcm);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while bob_ctl.telemetry_snapshot().packets_received < rx_before_mute + 5 {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Drain any 2 pre-buffered unmuted frames, then verify newly mixed frames are exact 0.0.
    let mut last_rms = 1.0f32;
    for _ in 0..6 {
        let frame = read_stereo_frame(
            &mut bob_io.speaker_rx,
            stereo_frame_len,
            Duration::from_secs(2),
        )
        .await;
        last_rms = rms(&frame);
    }
    assert_eq!(
        last_rms, 0.0,
        "locally muted remote track must produce exact silence"
    );

    // 3. Alice self-mutes -> stops transmitting Opus datagrams even with loud mic input.
    alice_ctl.set_self_muted(true);
    tokio::time::sleep(Duration::from_millis(15)).await;
    let sent_before_self_mute = alice_ctl.telemetry_snapshot().packets_sent;
    for f in 16..20 {
        let pcm = stereo_sine_frame(440.0, f, samples_per_ch);
        push_all(&mut alice_io.mic_tx, &pcm);
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    let alice_snap = alice_ctl.telemetry_snapshot();
    assert_eq!(alice_snap.packets_sent, sent_before_self_mute);
    assert!(!alice_snap.local_speaking);

    alice_engine.stop();
    bob_engine.stop();
    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}

fn stereo_broadband_frame(seed: &mut u64, samples_per_ch: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(samples_per_ch * 2);
    for _ in 0..(samples_per_ch * 2) {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let unit = ((*seed >> 33) as f32 / (u32::MAX as f32)) * 2.0 - 1.0;
        out.push(unit * 0.75);
    }
    out
}

#[tokio::test]
async fn high_bitrate_510kbps_fits_quic_mtu_and_ptt_pauses_avoid_plc() {
    let server = TestServer::start("MtuAndDtxTest").await;
    let mut alice = server.connect_owner("Alice").await;
    let mut bob = server.connect_member(&mut alice, "Bob").await;

    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);

    let alice_join = alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let bob_join = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    let stereo_frame_len = FrameDurationMode::Ms20.samples_per_channel() * 2;
    let mut alice_io = MockAudioEndpoints::new(stereo_frame_len * 64);
    let mut bob_io = MockAudioEndpoints::new(stereo_frame_len * 64);

    // 510 kbps stereo Opus with Push-to-Talk: exercises both QUIC MTU payload capping
    // (1275B ideal Opus payload > initial 1200B QUIC MTU) and DTX end-of-speech markers.
    let voice_cfg = VoiceEngineConfig {
        profile: AudioProfile::VoiceStereo { bitrate_kbps: 510 },
        frame_mode: FrameDurationMode::Ms20,
        input_mode: InputMode::PushToTalk {
            release_tail_frames: 0,
        },
        dsp: VoiceDspConfig::BYPASS,
        jitter_config: JitterBufferConfig {
            initial_depth_frames: 2,
            ..JitterBufferConfig::default()
        },
        ..VoiceEngineConfig::default()
    };

    let alice_engine = VoiceCallEngine::start(
        alice_io.backend.clone(),
        alice.datagram_transport(),
        alice_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg.clone(),
    )
    .unwrap();
    let bob_engine = VoiceCallEngine::start(
        bob_io.backend.clone(),
        bob.datagram_transport(),
        bob_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg,
    )
    .unwrap();

    let alice_ctl = alice_engine.control();
    let bob_ctl = bob_engine.control();

    // Send 3 talkspurts of high-entropy 510 kbps broadband stereo audio separated by PTT releases.
    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let mut expected_min_packets = 0u64;
    for _burst in 0..3 {
        alice_ctl.set_ptt_pressed(true);
        for _ in 0..6 {
            let pcm = stereo_broadband_frame(&mut rng, 960);
            push_all(&mut alice_io.mic_tx, &pcm);
        }
        expected_min_packets += 6;
        let deadline = Instant::now() + Duration::from_secs(3);
        while alice_ctl.telemetry_snapshot().packets_sent < expected_min_packets {
            assert!(
                Instant::now() < deadline,
                "510 kbps frames must fit QUIC MTU without dropping (sent={})",
                alice_ctl.telemetry_snapshot().packets_sent
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Release PTT and feed 6 silent mic frames (triggers 2 redundant DTX markers + 4 quiet frames).
        alice_ctl.set_ptt_pressed(false);
        let silence = vec![0.0f32; stereo_frame_len];
        for _ in 0..6 {
            push_all(&mut alice_io.mic_tx, &silence);
        }
        expected_min_packets += 2;
        let deadline = Instant::now() + Duration::from_secs(3);
        while bob_ctl.telemetry_snapshot().packets_received < expected_min_packets {
            assert!(
                Instant::now() < deadline,
                "Bob must receive all 510 kbps speech + DTX packets (recv={})",
                bob_ctl.telemetry_snapshot().packets_received
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Drain 10 playback frames so Bob's RX thread plays through the burst and DTX pause.
        for _ in 0..10 {
            let _ = read_stereo_frame(
                &mut bob_io.speaker_rx,
                stereo_frame_len,
                Duration::from_secs(2),
            )
            .await;
        }
    }

    let bob_snap = bob_ctl.telemetry_snapshot();
    let alice_track = bob_snap
        .remote_tracks
        .get(&alice_join.assigned_voice_track_id)
        .expect("Bob must have telemetry for Alice's 510 kbps track");
    assert_eq!(
        alice_track.jitter.packets_concealed, 0,
        "PTT pauses with DTX markers must not trigger PLC concealment"
    );
    assert_eq!(
        alice_track.jitter.target_depth_frames, 2,
        "PTT pauses must not inflate jitter buffer depth"
    );

    alice_engine.stop();
    bob_engine.stop();
    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}

/// Feeds `frames` 10 ms frames of a 440 Hz tone into `mic` and waits until `listener` received
/// at least `frames - 2` more packets.
async fn send_tone(
    mic: &mut rtrb::Producer<f32>,
    first_frame: usize,
    frames: usize,
    listener: &entmoot_client_core::VoiceControlHandle,
) {
    let samples_per_ch = FrameDurationMode::Ms10.samples_per_channel();
    let received_before = listener.telemetry_snapshot().packets_received;
    for f in first_frame..first_frame + frames {
        push_all(mic, &stereo_sine_frame(440.0, f, samples_per_ch));
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while listener.telemetry_snapshot().packets_received < received_before + frames as u64 - 2 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Opus packets"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn unplugged_microphone_and_speakers_are_reopened_mid_call() {
    let server = TestServer::start("HotplugTest").await;
    let mut alice = server.connect_owner("Alice").await;
    let mut bob = server.connect_member(&mut alice, "Bob").await;
    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);
    let alice_join = alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let bob_join = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    let stereo_frame_len = FrameDurationMode::Ms10.samples_per_channel() * 2;
    let mut alice_io = MockAudioEndpoints::new(stereo_frame_len * 32);
    let mut bob_io = MockAudioEndpoints::new(stereo_frame_len * 32);
    let voice_cfg = VoiceEngineConfig {
        dsp: VoiceDspConfig::BYPASS,
        jitter_config: JitterBufferConfig {
            initial_depth_frames: 2,
            ..JitterBufferConfig::default()
        },
        ..VoiceEngineConfig::default()
    };
    let alice_engine = VoiceCallEngine::start(
        alice_io.backend.clone(),
        alice.datagram_transport(),
        alice_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg.clone(),
    )
    .unwrap();
    let bob_engine = VoiceCallEngine::start(
        bob_io.backend.clone(),
        bob.datagram_transport(),
        bob_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg,
    )
    .unwrap();
    let alice_ctl = alice_engine.control();
    let bob_ctl = bob_engine.control();

    send_tone(&mut alice_io.mic_tx, 0, 10, &bob_ctl).await;

    // Alice's microphone is unplugged and plugged back in: her voice gets through again.
    alice_io.replug_mic().await;
    send_tone(&mut alice_io.mic_tx, 10, 10, &bob_ctl).await;
    assert!(!alice_ctl.telemetry_snapshot().capture_reconnecting);

    // Bob's speakers are unplugged and plugged back in: he hears Alice on the new ones.
    bob_io.replug_speakers().await;
    send_tone(&mut alice_io.mic_tx, 20, 10, &bob_ctl).await;
    let mut peak_rms = 0.0f32;
    for _ in 0..10 {
        let frame = read_stereo_frame(
            &mut bob_io.speaker_rx,
            stereo_frame_len,
            Duration::from_secs(2),
        )
        .await;
        peak_rms = peak_rms.max(rms(&frame));
    }
    assert!(
        peak_rms > 0.2,
        "Bob's new speakers should play Alice's tone (peak_rms={peak_rms})"
    );
    assert!(!bob_ctl.telemetry_snapshot().playback_reconnecting);

    alice_engine.stop();
    bob_engine.stop();
    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn voice_diagnostics_report_downlink_counters_and_track_codec_bitrate() {
    use entmoot_audio::OpusBandwidth;
    use entmoot_proto::media::AudioCodecId;

    let server = TestServer::start("VoiceDiagnostics").await;
    let mut alice = server.connect_owner("Alice").await;
    let mut bob = server.connect_member(&mut alice, "Bob").await;
    let channels = alice.list_channels().await.unwrap();
    let voice_channel = first_channel(&channels, ChannelKind::ChannelVoice);
    let alice_join = alice
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();
    let bob_join = bob
        .join_voice(&voice_channel.id, false, false)
        .await
        .unwrap();

    // 1. Server reports downlink packet counters via both `ping()` and fire-and-forget `send_ping()`.
    assert_eq!(bob.path_telemetry().downlink_sample_seq, 0);
    let _ = bob.ping().await.unwrap();
    let after_ping = bob.path_telemetry();
    assert_eq!(after_ping.downlink_sample_seq, 1);
    assert!(
        after_ping.downlink_sent_packets > 0,
        "server should report sent downlink packets in Pong"
    );

    bob.send_ping().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if bob.path_telemetry().downlink_sample_seq >= 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for async Pong downlink sample"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // 2. Live Opus voice call populates local TX and remote RX byte counts and codec settings.
    let stereo_frame_len = FrameDurationMode::Ms10.samples_per_channel() * 2;
    let mut alice_io = MockAudioEndpoints::new(stereo_frame_len * 32);
    let mut bob_io = MockAudioEndpoints::new(stereo_frame_len * 32);
    let voice_cfg = VoiceEngineConfig {
        profile: AudioProfile::VoiceStereo { bitrate_kbps: 192 },
        frame_mode: FrameDurationMode::Ms10,
        dsp: VoiceDspConfig::BYPASS,
        jitter_config: JitterBufferConfig {
            initial_depth_frames: 2,
            ..JitterBufferConfig::default()
        },
        ..VoiceEngineConfig::default()
    };
    let alice_engine = VoiceCallEngine::start(
        alice_io.backend.clone(),
        alice.datagram_transport(),
        alice_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg.clone(),
    )
    .unwrap();
    let bob_engine = VoiceCallEngine::start(
        bob_io.backend.clone(),
        bob.datagram_transport(),
        bob_join.assigned_voice_track_id,
        false,
        false,
        voice_cfg,
    )
    .unwrap();
    let alice_ctl = alice_engine.control();
    let bob_ctl = bob_engine.control();

    send_tone(&mut alice_io.mic_tx, 0, 12, &bob_ctl).await;
    // Drain Bob's speaker ring so `run_rx_loop` mixes frames and publishes `remote_tracks`.
    for _ in 0..8 {
        let _ = read_stereo_frame(
            &mut bob_io.speaker_rx,
            stereo_frame_len,
            Duration::from_secs(2),
        )
        .await;
    }

    let alice_snap = alice_ctl.telemetry_snapshot();
    assert!(alice_snap.bytes_sent > 0, "sender should count Opus bytes");
    let local_codec = alice_snap.local_codec.expect("local codec populated");
    assert_eq!(local_codec.codec, AudioCodecId::Opus);
    assert_eq!(local_codec.bandwidth, OpusBandwidth::Fullband);
    assert_eq!(local_codec.channels, 2);
    assert_eq!(local_codec.frame_duration_us, 10_000);
    assert_eq!(local_codec.target_bitrate_kbps, Some(192));
    assert_eq!(local_codec.inband_fec, Some(true));
    assert_eq!(local_codec.dtx, Some(true));

    let bob_snap = bob_ctl.telemetry_snapshot();
    let remote = bob_snap
        .remote_tracks
        .get(&alice_join.assigned_voice_track_id)
        .expect("receiver should track sender's remote voice telemetry");
    assert!(
        remote.jitter.bytes_received > 0,
        "receiver should count per-track Opus bytes"
    );
    let remote_codec = remote.codec.expect("receiver should inspect Opus TOC");
    assert_eq!(remote_codec.codec, AudioCodecId::Opus);
    assert_eq!(remote_codec.bandwidth, OpusBandwidth::Fullband);
    assert_eq!(remote_codec.channels, 2);
    assert_eq!(remote_codec.frame_duration_us, 10_000);
    assert!(remote_codec.opus_mode.is_some());

    // Downlink packet counter on the server advances after voice datagrams are forwarded to Bob.
    let _ = bob.ping().await.unwrap();
    let after_voice = bob.path_telemetry();
    assert!(
        after_voice.downlink_sent_packets > after_ping.downlink_sent_packets,
        "server downlink sent_packets should increase after relaying voice datagrams"
    );

    alice_engine.stop();
    bob_engine.stop();
    alice.close().await;
    bob.close().await;
    server.shutdown().await;
}
