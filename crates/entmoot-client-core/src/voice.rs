//! Live voice-call audio engine bridging `entmoot-audio` (OS capture/playback, 48 kHz Opus,
//! VAD/PTT, jitter buffer, stereo mixer) to `entmoot-client-core`'s QUIC datagram transport.

mod devices;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::Bytes;
use entmoot_audio::{
    AudioBackend, AudioError, AudioIoError, AudioMixer, AudioProfile, AudioTrackCodecInfo,
    CaptureStream, DSP_SUBFRAME_SAMPLES, FrameDurationMode, InputMode, JitterBufferConfig,
    JitterStats, MAX_OPUS_PACKET_BYTES, OpusVoiceEncoder, PlaybackStream, SPEAKING_RMS_THRESHOLD,
    StreamConfig, StreamTelemetry, TrackActivity, VoiceActivityGate, VoiceDspChain, VoiceDspConfig,
};
use entmoot_proto::media::AudioPacketHeader;
use thiserror::Error;
use tokio::task::JoinHandle as TokioJoinHandle;
use tracing::{debug, info, warn};

use crate::client::{PathTelemetry, VoiceDatagramTransport};

/// Errors returned while starting a [`VoiceCallEngine`].
#[derive(Debug, Error)]
pub enum VoiceEngineError {
    /// Failed to initialize an Opus encoder or decoder.
    #[error("audio codec error: {0}")]
    Codec(#[from] AudioError),
    /// Failed to open OS capture or playback stream.
    #[error("audio I/O error: {0}")]
    Io(#[from] AudioIoError),
    /// Failed to spawn dedicated real-time audio worker threads.
    #[error("failed to spawn audio worker thread: {0}")]
    ThreadSpawn(#[from] std::io::Error),
}

/// Configuration for launching a [`VoiceCallEngine`].
#[derive(Debug, Clone)]
pub struct VoiceEngineConfig {
    /// Opus encoding profile (default: 192 kbps fullband 48 kHz stereo).
    pub profile: AudioProfile,
    /// Opus frame duration (default: 10 ms).
    pub frame_mode: FrameDurationMode,
    /// Sender transmission gating mode (VAD hysteresis, Push-to-Talk, or Open Mic).
    pub input_mode: InputMode,
    /// Sender voice DSP pipeline settings (HPF, AEC3 echo cancellation, noise suppression, AGC2).
    pub dsp: VoiceDspConfig,
    /// Adaptive per-track jitter buffer tuning.
    pub jitter_config: JitterBufferConfig,
    /// Optional OS capture device/node identifier (`None` = system default).
    pub capture_device_id: Option<String>,
    /// Optional OS playback device/node identifier (`None` = system default).
    pub playback_device_id: Option<String>,
    /// Whether to duck screen/game audio while friends are speaking.
    pub stream_ducking_enabled: bool,
    /// Linear attenuation applied to screen/game audio during voice activity (`0.05..=1.0`).
    pub stream_ducking_gain: f32,
}

impl Default for VoiceEngineConfig {
    fn default() -> Self {
        Self {
            profile: AudioProfile::DEFAULT_VOICE_STEREO,
            frame_mode: FrameDurationMode::Ms10,
            input_mode: InputMode::default(),
            dsp: VoiceDspConfig::default(),
            jitter_config: JitterBufferConfig::default(),
            capture_device_id: None,
            playback_device_id: None,
            stream_ducking_enabled: true,
            stream_ducking_gain: 0.35,
        }
    }
}

/// Per-track snapshot exposed to the UI for speaking rings and voice diagnostics.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemoteTrackTelemetry {
    /// Post-decode RMS amplitude and smoothed speaking flag.
    pub activity: TrackActivity,
    /// Live jitter buffer depth, received byte/packet counts, and FEC/PLC recovery counters.
    pub jitter: JitterStats,
    /// Codec settings observed on incoming packets for this track, once audio arrives.
    pub codec: Option<AudioTrackCodecInfo>,
}

/// Read-only snapshot of live voice engine state for UI rendering and diagnostics HUD.
#[derive(Debug, Clone, Default)]
pub struct VoiceTelemetrySnapshot {
    /// Instantaneous local microphone linear RMS amplitude (`0.0..=1.0+`).
    pub local_mic_rms: f32,
    /// True if the local user is actively transmitting voice audio.
    pub local_speaking: bool,
    /// Estimated AEC3 echo return loss enhancement (dB) when echo cancellation is active.
    pub echo_return_loss_enhancement_db: Option<f64>,
    /// Total Opus audio datagrams transmitted to the SFU.
    pub packets_sent: u64,
    /// Total encoded Opus audio payload bytes transmitted to the SFU.
    pub bytes_sent: u64,
    /// Configured codec settings of the local outgoing voice encoder.
    pub local_codec: Option<AudioTrackCodecInfo>,
    /// Total Opus audio datagrams received from the SFU.
    pub packets_received: u64,
    /// Cumulative OS capture ring-buffer overruns.
    pub capture_xruns: u64,
    /// Cumulative OS playback ring-buffer underruns.
    pub playback_xruns: u64,
    /// The microphone stream ended (device unplugged, audio server restarted) and is being
    /// reopened.
    pub capture_reconnecting: bool,
    /// The speaker stream ended and is being reopened.
    pub playback_reconnecting: bool,
    /// Live speaking activity and jitter telemetry per remote `track_id`.
    pub remote_tracks: HashMap<u32, RemoteTrackTelemetry>,
    /// QUIC path to the server. Filled in by the client actor; the engine leaves it default.
    pub path: PathTelemetry,
}

enum TxCommand {
    BitrateKbps(u32),
    InputMode(InputMode),
    DspConfig(VoiceDspConfig),
    /// A reopened microphone stream from the [`devices::DeviceSupervisor`].
    ReplaceCapture(CaptureStream),
}

enum RxCommand {
    SetTrackVolume {
        track_id: u32,
        volume: f32,
    },
    SetTrackMuted {
        track_id: u32,
        muted: bool,
    },
    RemoveTrack(u32),
    SetStreamDucking {
        enabled: bool,
        gain: f32,
    },
    /// A reopened speaker stream from the [`devices::DeviceSupervisor`].
    ReplacePlayback(PlaybackStream),
}

struct SharedVoiceState {
    stop_flag: AtomicBool,
    self_muted: AtomicBool,
    self_deafened: AtomicBool,
    ptt_pressed: AtomicBool,
    packets_sent: AtomicU64,
    bytes_sent: AtomicU64,
    local_codec: RwLock<AudioTrackCodecInfo>,
    packets_received: AtomicU64,
    /// Set by the TX thread when the microphone stream ended, cleared when it installs a new one.
    capture_lost: AtomicBool,
    /// Set by the RX thread when the speaker stream ended, cleared when it installs a new one.
    playback_lost: AtomicBool,
    /// Telemetry of the current streams, replaced along with them.
    capture_telemetry: RwLock<Arc<StreamTelemetry>>,
    playback_telemetry: RwLock<Arc<StreamTelemetry>>,
    local_state: RwLock<(f32, bool, Option<f64>)>,
    remote_tracks: RwLock<HashMap<u32, RemoteTrackTelemetry>>,
    /// Voice frames sent flagged as speech, so the client can tell when we last spoke.
    speech_frames: AtomicU64,
}

impl SharedVoiceState {
    fn new(
        initial_muted: bool,
        initial_deafened: bool,
        initial_codec: AudioTrackCodecInfo,
        capture_telemetry: Arc<StreamTelemetry>,
        playback_telemetry: Arc<StreamTelemetry>,
    ) -> Self {
        Self {
            stop_flag: AtomicBool::new(false),
            self_muted: AtomicBool::new(initial_muted),
            self_deafened: AtomicBool::new(initial_deafened),
            ptt_pressed: AtomicBool::new(false),
            packets_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            local_codec: RwLock::new(initial_codec),
            packets_received: AtomicU64::new(0),
            capture_lost: AtomicBool::new(false),
            playback_lost: AtomicBool::new(false),
            capture_telemetry: RwLock::new(capture_telemetry),
            playback_telemetry: RwLock::new(playback_telemetry),
            local_state: RwLock::new((0.0, false, None)),
            remote_tracks: RwLock::new(HashMap::new()),
            speech_frames: AtomicU64::new(0),
        }
    }
}

/// Cloneable, thread-safe control handle for adjusting voice settings from the UI or hotkey thread.
#[derive(Clone)]
pub struct VoiceControlHandle {
    shared: Arc<SharedVoiceState>,
    tx_cmd: mpsc::Sender<TxCommand>,
    rx_cmd: mpsc::Sender<RxCommand>,
}

impl VoiceControlHandle {
    /// Sets local microphone mute (immediately stops Opus encoding & datagram transmission).
    pub fn set_self_muted(&self, muted: bool) {
        self.shared.self_muted.store(muted, Ordering::Relaxed);
    }

    /// Sets local deafen state (silences playback and discards incoming remote audio datagrams).
    pub fn set_self_deafened(&self, deafened: bool) {
        self.shared.self_deafened.store(deafened, Ordering::Relaxed);
    }

    /// Updates live Push-to-Talk key state (callable directly from OS hotkey callbacks).
    pub fn set_ptt_pressed(&self, pressed: bool) {
        self.shared.ptt_pressed.store(pressed, Ordering::Relaxed);
    }

    /// Switches sender voice gating mode (`VoiceActivity`, `PushToTalk`, or `OpenMic`).
    pub fn set_input_mode(&self, mode: InputMode) {
        let _ = self.tx_cmd.send(TxCommand::InputMode(mode));
    }

    /// Updates live sender DSP toggles (HPF, AEC3, noise suppression mode, AGC2).
    pub fn set_dsp_config(&self, config: VoiceDspConfig) {
        let _ = self.tx_cmd.send(TxCommand::DspConfig(config));
    }

    /// Updates target Opus encoder bitrate at runtime (`16..=510` kbps).
    pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) {
        let _ = self.tx_cmd.send(TxCommand::BitrateKbps(bitrate_kbps));
    }

    /// Sets a remote track's linear playback volume (`0.0..=2.0`, i.e. `0%..=200%`).
    pub fn set_track_volume(&self, track_id: u32, volume: f32) {
        let _ = self
            .rx_cmd
            .send(RxCommand::SetTrackVolume { track_id, volume });
    }

    /// Mutes or unmutes a specific remote participant locally.
    pub fn set_track_muted(&self, track_id: u32, muted: bool) {
        let _ = self
            .rx_cmd
            .send(RxCommand::SetTrackMuted { track_id, muted });
    }

    /// Removes a remote track from the mixer when a peer leaves the voice channel.
    pub fn remove_track(&self, track_id: u32) {
        let _ = self.rx_cmd.send(RxCommand::RemoveTrack(track_id));
    }

    /// Configures automatic ducking of screen/game audio while friends speak.
    pub fn set_stream_ducking(&self, enabled: bool, ducked_gain: f32) {
        let _ = self.rx_cmd.send(RxCommand::SetStreamDucking {
            enabled,
            gain: ducked_gain,
        });
    }

    /// How many voice frames have gone out flagged as speech since the call started. It stays
    /// put while we are silent, muted or holding no Push-to-Talk key.
    pub fn speech_frames(&self) -> u64 {
        self.shared.speech_frames.load(Ordering::Relaxed)
    }

    /// Returns a point-in-time telemetry snapshot for UI speaking rings and diagnostics.
    pub fn telemetry_snapshot(&self) -> VoiceTelemetrySnapshot {
        let (local_mic_rms, local_speaking, echo_return_loss_enhancement_db) = self
            .shared
            .local_state
            .read()
            .map(|guard| *guard)
            .unwrap_or((0.0, false, None));
        let remote_tracks = self
            .shared
            .remote_tracks
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default();

        let local_codec = self.shared.local_codec.read().ok().map(|guard| *guard);

        VoiceTelemetrySnapshot {
            local_mic_rms,
            local_speaking,
            echo_return_loss_enhancement_db,
            packets_sent: self.shared.packets_sent.load(Ordering::Relaxed),
            bytes_sent: self.shared.bytes_sent.load(Ordering::Relaxed),
            local_codec,
            packets_received: self.shared.packets_received.load(Ordering::Relaxed),
            capture_xruns: self
                .shared
                .capture_telemetry
                .read()
                .map_or(0, |t| t.xruns()),
            playback_xruns: self
                .shared
                .playback_telemetry
                .read()
                .map_or(0, |t| t.xruns()),
            capture_reconnecting: self.shared.capture_lost.load(Ordering::Relaxed),
            playback_reconnecting: self.shared.playback_lost.load(Ordering::Relaxed),
            remote_tracks,
            path: PathTelemetry::default(),
        }
    }
}

/// Active full-duplex voice call engine owning dedicated capture/encode and decode/mix threads
/// plus an async QUIC datagram ingress bridge.
///
/// Dropping [`VoiceCallEngine`] stops all background workers and closes OS audio streams cleanly.
pub struct VoiceCallEngine {
    control: VoiceControlHandle,
    rx_net_task: TokioJoinHandle<()>,
    tx_thread: Option<JoinHandle<()>>,
    rx_thread: Option<JoinHandle<()>>,
    device_thread: Option<JoinHandle<()>>,
    stopped: bool,
}

impl VoiceCallEngine {
    /// Starts full-duplex voice capture, Opus encoding, QUIC datagram RX/TX, and stereo mixing
    /// for an active voice room using the SFU-assigned `assigned_voice_track_id`.
    ///
    /// The engine keeps `backend` to reopen the microphone or speakers when their stream ends,
    /// e.g. because the device was unplugged.
    pub fn start(
        backend: Arc<dyn AudioBackend>,
        transport: VoiceDatagramTransport,
        assigned_voice_track_id: u32,
        initial_muted: bool,
        initial_deafened: bool,
        config: VoiceEngineConfig,
    ) -> Result<Self, VoiceEngineError> {
        let mut capture_cfg =
            StreamConfig::new("Entmoot Voice Capture", config.profile.channels() as u16);
        capture_cfg.device_id = config.capture_device_id.clone();

        let mut playback_cfg = StreamConfig::new("Entmoot Voice Playback", 2);
        playback_cfg.device_id = config.playback_device_id.clone();

        let capture = backend.open_capture(capture_cfg.clone())?;
        let playback = backend.open_playback(playback_cfg.clone())?;

        let encoder =
            OpusVoiceEncoder::new(assigned_voice_track_id, config.profile, config.frame_mode)?;
        let dsp = VoiceDspChain::new(config.profile.channels(), config.dsp)?;
        let mut mixer = AudioMixer::new(config.frame_mode, config.jitter_config);
        mixer.set_stream_ducking(config.stream_ducking_enabled, config.stream_ducking_gain);

        let shared = Arc::new(SharedVoiceState::new(
            initial_muted,
            initial_deafened,
            encoder.codec_info(),
            Arc::clone(capture.telemetry()),
            Arc::clone(playback.telemetry()),
        ));

        let (tx_cmd_tx, tx_cmd_rx) = mpsc::channel::<TxCommand>();
        let (rx_cmd_tx, rx_cmd_rx) = mpsc::channel::<RxCommand>();
        let (pkt_tx, pkt_rx) = mpsc::sync_channel::<(AudioPacketHeader, Bytes)>(128);
        // Wait-free SPSC ring buffer carrying post-mix stereo playback audio to AEC3's render input.
        let (aec_ref_tx, aec_ref_rx) = rtrb::RingBuffer::<f32>::new(DSP_SUBFRAME_SAMPLES * 2 * 16);

        // 1. Async QUIC datagram receiver task -> bounded sync channel to RX audio thread.
        let net_shared = Arc::clone(&shared);
        let net_transport = transport.clone();
        let rx_net_task = tokio::spawn(async move {
            while !net_shared.stop_flag.load(Ordering::Relaxed) {
                match net_transport.recv_audio_datagram().await {
                    Ok((header, payload)) => {
                        net_shared.packets_received.fetch_add(1, Ordering::Relaxed);
                        if net_shared.self_deafened.load(Ordering::Relaxed) {
                            continue;
                        }
                        if pkt_tx.try_send((header, payload)).is_err() {
                            debug!("voice RX packet queue full; dropped incoming audio datagram");
                        }
                    }
                    Err(e) => {
                        if !net_shared.stop_flag.load(Ordering::Relaxed) {
                            debug!(error = %e, "voice datagram RX task ended");
                        }
                        break;
                    }
                }
            }
        });

        // Construct the engine before spawning OS threads so any spawn failure drops `engine`
        // and stops/joins everything already started.
        let mut engine = Self {
            control: VoiceControlHandle {
                shared: Arc::clone(&shared),
                tx_cmd: tx_cmd_tx.clone(),
                rx_cmd: rx_cmd_tx.clone(),
            },
            rx_net_task,
            tx_thread: None,
            rx_thread: None,
            device_thread: None,
            stopped: false,
        };

        // 2. Dedicated capture + AEC3/AGC2/noise suppression DSP + VAD/PTT + Opus TX thread.
        let tx_ctx = TxLoopContext {
            capture,
            dsp,
            aec_ref_rx,
            encoder,
            gate: VoiceActivityGate::new(config.input_mode),
            transport,
            cmd_rx: tx_cmd_rx,
            shared: Arc::clone(&shared),
        };
        engine.tx_thread = Some(
            thread::Builder::new()
                .name("entmoot-voice-tx".to_string())
                .spawn(move || {
                    run_tx_loop(tx_ctx);
                })?,
        );

        // 3. Dedicated DAC-clock-paced jitter/decode/mix playout thread.
        let rx_shared = Arc::clone(&shared);
        engine.rx_thread = Some(
            thread::Builder::new()
                .name("entmoot-voice-rx".to_string())
                .spawn(move || {
                    run_rx_loop(playback, aec_ref_tx, mixer, pkt_rx, rx_cmd_rx, rx_shared);
                })?,
        );

        // 4. Device supervisor: reopens the microphone or speakers when their stream ends.
        let supervisor = devices::DeviceSupervisor::new(
            backend,
            Arc::clone(&shared),
            tx_cmd_tx,
            rx_cmd_tx,
            capture_cfg,
            playback_cfg,
        );
        engine.device_thread = Some(
            thread::Builder::new()
                .name("entmoot-voice-devices".to_string())
                .spawn(move || supervisor.run())?,
        );

        info!(
            track_id = assigned_voice_track_id,
            profile = ?config.profile,
            frame_ms = config.frame_mode.duration_us() / 1_000,
            "started VoiceCallEngine"
        );

        Ok(engine)
    }

    /// Returns a cloneable [`VoiceControlHandle`] for live UI/hotkey controls and telemetry.
    pub fn control(&self) -> VoiceControlHandle {
        self.control.clone()
    }

    /// Stops all voice threads, aborts the QUIC datagram ingress task, and releases OS audio streams.
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.control.shared.stop_flag.store(true, Ordering::Relaxed);
        self.rx_net_task.abort();
        if let Some(handle) = self.tx_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.rx_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.device_thread.take() {
            handle.thread().unpark();
            let _ = handle.join();
        }
        info!("stopped VoiceCallEngine");
    }
}

impl Drop for VoiceCallEngine {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

struct TxLoopContext {
    capture: CaptureStream,
    dsp: VoiceDspChain,
    aec_ref_rx: rtrb::Consumer<f32>,
    encoder: OpusVoiceEncoder,
    gate: VoiceActivityGate,
    transport: VoiceDatagramTransport,
    cmd_rx: mpsc::Receiver<TxCommand>,
    shared: Arc<SharedVoiceState>,
}

fn run_tx_loop(mut ctx: TxLoopContext) {
    let mut mic_pcm = vec![0.0f32; ctx.encoder.expected_pcm_len()];
    let mut ref_chunk = [0.0f32; DSP_SUBFRAME_SAMPLES * 2];
    let mut opus_buf = [0u8; MAX_OPUS_PACKET_BYTES];
    // Remaining redundant end-of-speech DTX markers to send once the voice gate closes.
    let mut dtx_tail_remaining: u8 = 0;
    let mut last_reported_codec = ctx.encoder.codec_info();

    while !ctx.shared.stop_flag.load(Ordering::Relaxed) {
        while let Ok(cmd) = ctx.cmd_rx.try_recv() {
            match cmd {
                TxCommand::BitrateKbps(kbps) => {
                    if let Err(e) = ctx.encoder.set_bitrate_kbps(kbps) {
                        warn!(kbps, error = %e, "failed to update Opus bitrate");
                    } else {
                        let codec = ctx.encoder.codec_info();
                        if codec != last_reported_codec {
                            last_reported_codec = codec;
                            if let Ok(mut guard) = ctx.shared.local_codec.write() {
                                *guard = codec;
                            }
                        }
                    }
                }
                TxCommand::InputMode(mode) => ctx.gate.set_mode(mode),
                TxCommand::DspConfig(dsp_cfg) => ctx.dsp.update_config(dsp_cfg),
                TxCommand::ReplaceCapture(stream) => {
                    ctx.capture = stream;
                    ctx.shared.capture_lost.store(false, Ordering::Relaxed);
                }
            }
        }

        // Feed pending 10 ms stereo playback reference subframes into AEC3 before capture.
        while ctx.aec_ref_rx.slots() >= ref_chunk.len() {
            if let Ok(chunk) = ctx.aec_ref_rx.read_chunk(ref_chunk.len()) {
                let (first, second) = chunk.as_slices();
                let n1 = first.len();
                ref_chunk[..n1].copy_from_slice(first);
                if !second.is_empty() {
                    ref_chunk[n1..].copy_from_slice(second);
                }
                chunk.commit_all();
                ctx.dsp.feed_render_reference(&ref_chunk);
            } else {
                break;
            }
        }

        if !ctx.capture.try_read_frame(&mut mic_pcm) {
            if ctx.capture.is_disconnected()
                && !ctx.shared.capture_lost.swap(true, Ordering::Relaxed)
                && let Ok(mut guard) = ctx.shared.local_state.write()
            {
                // Nothing arrives until the device supervisor reopens it: show a silent mic.
                *guard = (0.0, false, None);
            }
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        if ctx.shared.self_muted.load(Ordering::Relaxed) {
            if let Ok(mut guard) = ctx.shared.local_state.write() {
                *guard = (0.0, false, None);
            }
            if dtx_tail_remaining > 0 {
                dtx_tail_remaining = 0;
                let hdr = ctx.encoder.emit_dtx_marker();
                let _ = ctx.transport.send_audio_datagram(hdr, &[]);
            } else {
                ctx.encoder.advance_silence_timestamp();
            }
            continue;
        }

        let dsp_metrics = match ctx.dsp.process_capture_in_place(&mut mic_pcm) {
            Ok(m) => m,
            Err(e) => {
                warn!(error = %e, "sender voice DSP failed");
                Default::default()
            }
        };

        let ptt = ctx.shared.ptt_pressed.load(Ordering::Relaxed);
        let decision = ctx.gate.process(&mic_pcm, ptt);

        if let Ok(mut guard) = ctx.shared.local_state.write() {
            *guard = (
                decision.rms_level,
                decision.should_transmit,
                dsp_metrics.echo_return_loss_enhancement_db,
            );
        }

        if !decision.should_transmit {
            if dtx_tail_remaining > 0 {
                dtx_tail_remaining -= 1;
                let hdr = ctx.encoder.emit_dtx_marker();
                if ctx.transport.send_audio_datagram(hdr, &[]).is_ok() {
                    ctx.shared.packets_sent.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                ctx.encoder.advance_silence_timestamp();
            }
            continue;
        }

        let max_payload = ctx
            .transport
            .max_audio_payload_bytes()
            .unwrap_or(MAX_OPUS_PACKET_BYTES)
            .min(MAX_OPUS_PACKET_BYTES);
        if max_payload == 0 {
            ctx.encoder.advance_silence_timestamp();
            continue;
        }

        match ctx
            .encoder
            .encode_frame(&mic_pcm, &mut opus_buf[..max_payload])
        {
            Ok(mut info) => {
                dtx_tail_remaining = if info.is_dtx { 0 } else { 2 };
                // Open Mic transmits continuously, so tell the SFU which frames hold speech.
                if !info.is_dtx && decision.rms_level >= SPEAKING_RMS_THRESHOLD {
                    info.header.flags |= AudioPacketHeader::FLAG_SPEECH;
                    ctx.shared.speech_frames.fetch_add(1, Ordering::Relaxed);
                }
                match ctx
                    .transport
                    .send_audio_datagram(info.header, &opus_buf[..info.payload_len])
                {
                    Ok(()) => {
                        ctx.shared.packets_sent.fetch_add(1, Ordering::Relaxed);
                        ctx.shared
                            .bytes_sent
                            .fetch_add(info.payload_len as u64, Ordering::Relaxed);
                        let codec = ctx.encoder.codec_info();
                        if codec != last_reported_codec {
                            last_reported_codec = codec;
                            if let Ok(mut guard) = ctx.shared.local_codec.write() {
                                *guard = codec;
                            }
                        }
                    }
                    Err(e) => {
                        debug!(
                            error = %e,
                            payload_len = info.payload_len,
                            max_payload,
                            "dropped outgoing audio datagram"
                        );
                    }
                }
            }
            Err(e) => {
                warn!(error = %e, "Opus frame encode failed");
            }
        }
    }
}

fn run_rx_loop(
    mut playback: PlaybackStream,
    mut aec_ref_tx: rtrb::Producer<f32>,
    mut mixer: AudioMixer,
    pkt_rx: mpsc::Receiver<(AudioPacketHeader, Bytes)>,
    cmd_rx: mpsc::Receiver<RxCommand>,
    shared: Arc<SharedVoiceState>,
) {
    let stereo_frame_len = mixer.expected_stereo_pcm_len();
    let mut mix_buf = vec![0.0f32; stereo_frame_len];
    let mut known_tracks: Vec<u32> = Vec::new();

    while !shared.stop_flag.load(Ordering::Relaxed) {
        drain_rx_commands(
            &cmd_rx,
            &mut mixer,
            &mut known_tracks,
            &mut playback,
            &shared,
        );
        drain_rx_packets(&pkt_rx, &mut mixer, &mut known_tracks, &shared);

        let target_queued = (stereo_frame_len * 2).min(playback.capacity_samples());
        let mut produced_any = false;
        while !shared.stop_flag.load(Ordering::Relaxed)
            && playback.queued_samples() < target_queued
            && playback.free_samples() >= stereo_frame_len
        {
            drain_rx_commands(
                &cmd_rx,
                &mut mixer,
                &mut known_tracks,
                &mut playback,
                &shared,
            );
            drain_rx_packets(&pkt_rx, &mut mixer, &mut known_tracks, &shared);

            if shared.self_deafened.load(Ordering::Relaxed) {
                mix_buf.fill(0.0);
                playback.write_samples(&mix_buf);
            } else {
                match mixer.mix_frame(&mut mix_buf) {
                    Ok(()) => {
                        push_aec_reference(&mut aec_ref_tx, &mix_buf);
                        playback.write_samples(&mix_buf);
                    }
                    Err(e) => {
                        warn!(error = %e, "audio mixer frame failed");
                        mix_buf.fill(0.0);
                        playback.write_samples(&mix_buf);
                    }
                }
            }
            produced_any = true;
        }

        if produced_any && let Ok(mut guard) = shared.remote_tracks.write() {
            guard.clear();
            for &track_id in &known_tracks {
                if let (Some(activity), Some(jitter)) =
                    (mixer.track_activity(track_id), mixer.track_stats(track_id))
                {
                    guard.insert(
                        track_id,
                        RemoteTrackTelemetry {
                            activity,
                            jitter,
                            codec: mixer.track_codec_info(track_id),
                        },
                    );
                }
            }
        }

        if !produced_any {
            if playback.is_disconnected() {
                // Nothing plays until the device supervisor reopens it.
                shared.playback_lost.store(true, Ordering::Relaxed);
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

fn push_aec_reference(ref_tx: &mut rtrb::Producer<f32>, stereo_pcm: &[f32]) {
    if ref_tx.slots() < stereo_pcm.len() {
        return;
    }
    if let Ok(mut chunk) = ref_tx.write_chunk_uninit(stereo_pcm.len()) {
        let (first, second) = chunk.as_mut_slices();
        let n1 = first.len();
        for (dst, &val) in first.iter_mut().zip(&stereo_pcm[..n1]) {
            dst.write(val);
        }
        for (dst, &val) in second.iter_mut().zip(&stereo_pcm[n1..]) {
            dst.write(val);
        }
        // SAFETY: Both `first` and `second` slices (`stereo_pcm.len()` total) were initialized.
        unsafe { chunk.commit_all() };
    }
}

fn drain_rx_commands(
    cmd_rx: &mpsc::Receiver<RxCommand>,
    mixer: &mut AudioMixer,
    known_tracks: &mut Vec<u32>,
    playback: &mut PlaybackStream,
    shared: &SharedVoiceState,
) {
    while let Ok(cmd) = cmd_rx.try_recv() {
        match cmd {
            RxCommand::SetTrackVolume { track_id, volume } => {
                mixer.set_track_volume(track_id, volume);
            }
            RxCommand::SetTrackMuted { track_id, muted } => {
                mixer.set_track_muted(track_id, muted);
            }
            RxCommand::RemoveTrack(track_id) => {
                mixer.remove_track(track_id);
                known_tracks.retain(|&id| id != track_id);
            }
            RxCommand::SetStreamDucking { enabled, gain } => {
                mixer.set_stream_ducking(enabled, gain);
            }
            RxCommand::ReplacePlayback(stream) => {
                *playback = stream;
                shared.playback_lost.store(false, Ordering::Relaxed);
            }
        }
    }
}

fn drain_rx_packets(
    pkt_rx: &mpsc::Receiver<(AudioPacketHeader, Bytes)>,
    mixer: &mut AudioMixer,
    known_tracks: &mut Vec<u32>,
    shared: &SharedVoiceState,
) {
    let deafened = shared.self_deafened.load(Ordering::Relaxed);
    while let Ok((header, payload)) = pkt_rx.try_recv() {
        if deafened {
            continue;
        }
        if !known_tracks.contains(&header.track_id) {
            known_tracks.push(header.track_id);
        }
        if let Err(e) = mixer.push_packet(header, payload) {
            warn!(track_id = header.track_id, error = %e, "failed to push audio packet to mixer");
        }
    }
}
