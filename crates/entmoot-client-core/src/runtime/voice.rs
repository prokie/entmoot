//! Voice call lifecycle, audio device/DSP settings, Push-to-Talk, mic test, and telemetry.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use entmoot_audio::{
    AudioBackend, AudioProfile, FrameDurationMode, InputMode, LocalMicTest, MicTestSnapshot,
    SoundEffect, VoiceDspConfig, default_backend,
};
use entmoot_proto::wire::{
    ChannelInfo, ChannelKind, VideoStreamInfo, VoiceParticipant, VoiceRoomEvent, voice_room_event,
};
use tracing::{debug, info, warn};

use crate::ptt::{GlobalPttListener, PttKey, PttStatus};
use crate::storage::SavedInputMode;
use crate::video::{VideoPublishEngine, VideoTelemetrySnapshot, VideoViewerManager};
use crate::voice::{VoiceCallEngine, VoiceEngineConfig};

use super::connection::Slot;
use super::video::LocalStream;
use super::{ActorState, ClientUpdate};

pub(super) struct ActiveVoice {
    pub(super) channel_id: String,
    pub(super) assigned_track_id: u32,
    /// Opus bitrate the voice engine sends at.
    pub(super) bitrate_kbps: u32,
    pub(super) participants: Vec<VoiceParticipant>,
    pub(super) active_streams: Vec<VideoStreamInfo>,
    pub(super) track_volumes: HashMap<u32, f32>,
    pub(super) track_mutes: HashMap<u32, bool>,
    /// Maps watched `video_track_id` -> paired `audio_track_id`, for streams with audio. Muted
    /// ones stay in here while the server doesn't send their audio.
    pub(super) watched_audio_tracks: HashMap<u32, u32>,
    pub(super) engine: VoiceCallEngine,
    pub(super) screen_publisher: Option<(VideoStreamInfo, VideoPublishEngine)>,
    pub(super) webcam_publisher: Option<(VideoStreamInfo, VideoPublishEngine)>,
    pub(super) video_viewers: VideoViewerManager,
    /// The engine's speech frame count when we last looked (see
    /// [`ActorState::move_to_afk_if_idle`]).
    pub(super) speech_frames_seen: u64,
    /// When we last spoke, or joined this channel.
    pub(super) last_spoke: Instant,
}

impl ActiveVoice {
    pub(super) async fn shutdown(mut self) {
        let _ = tokio::task::spawn_blocking(move || {
            for stream in LocalStream::ALL {
                if let Some((_, publisher)) = self.publisher_mut(stream).take() {
                    publisher.stop();
                }
            }
            self.video_viewers.stop();
            self.engine.stop();
        })
        .await;
    }

    /// Our publisher for `stream` and its SFU descriptor, while it is live.
    pub(super) fn publisher_mut(
        &mut self,
        stream: LocalStream,
    ) -> &mut Option<(VideoStreamInfo, VideoPublishEngine)> {
        match stream {
            LocalStream::Screen => &mut self.screen_publisher,
            LocalStream::Webcam => &mut self.webcam_publisher,
        }
    }

    /// Our publisher whose SFU stream is `track_id`, if any.
    pub(super) fn own_publisher(&self, track_id: u32) -> Option<&VideoPublishEngine> {
        [&self.screen_publisher, &self.webcam_publisher]
            .into_iter()
            .flatten()
            .find(|(info, _)| info.video_track_id == track_id)
            .map(|(_, publisher)| publisher)
    }

    /// Stops and removes our publisher whose SFU stream is `track_id`, returning which one.
    pub(super) async fn stop_own_publisher(&mut self, track_id: u32) -> Option<LocalStream> {
        for stream in LocalStream::ALL {
            let slot = self.publisher_mut(stream);
            if slot
                .as_ref()
                .is_some_and(|(info, _)| info.video_track_id == track_id)
                && let Some((_, publisher)) = slot.take()
            {
                let _ = tokio::task::spawn_blocking(move || publisher.stop()).await;
                return Some(stream);
            }
        }
        None
    }
}

impl ActorState {
    pub(super) fn play_sound(&self, effect: SoundEffect) {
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
    pub(super) async fn sync_voice_bitrate(&mut self) {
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
            frame_mode: FrameDurationMode::Ms10,
            input_mode: self.config.effective_input_mode(),
            dsp: self.config.dsp,
            capture_device_id: self.config.capture_device_id.clone(),
            playback_device_id: self.config.playback_device_id.clone(),
            stream_ducking_enabled: self.stream_ducking_enabled,
            stream_ducking_gain: self.stream_ducking_gain,
            ..VoiceEngineConfig::default()
        }
    }

    pub(super) async fn emit_device_list(&self) {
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

    pub(super) async fn rebind_global_ptt(&mut self) {
        if let Some(prev) = self.ptt_listener.take() {
            let _ = tokio::task::spawn_blocking(move || drop(prev)).await;
        }
        if self.config.input_mode != SavedInputMode::PushToTalk {
            self.update_tx
                .emit(ClientUpdate::PttStatusChanged(PttStatus::Inactive))
                .await;
            return;
        }

        let tx = self.channels.ptt_event_tx.clone();
        let on_state: Arc<dyn Fn(bool) + Send + Sync> = Arc::new(move |pressed| {
            tx.send_replace(pressed);
        });
        let (listener, status) = GlobalPttListener::start(self.config.ptt_key, on_state).await;
        self.ptt_listener = listener;
        self.update_tx
            .emit(ClientUpdate::PttStatusChanged(status))
            .await;
    }

    pub(super) async fn apply_ptt_pressed(&self, pressed: bool) {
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

    pub(super) async fn stop_mic_test(&mut self) {
        if let Some(test) = self.mic_test.take() {
            let _ = tokio::task::spawn_blocking(move || test.stop()).await;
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
            let prev_engine = prev_voice.engine;
            let _ = tokio::task::spawn_blocking(move || prev_engine.stop()).await;

            let transport = conn.session.datagram_transport();
            let self_muted = self.self_muted;
            let self_deafened = self.self_deafened;
            let started = tokio::task::spawn_blocking(move || {
                VoiceCallEngine::start(
                    Arc::new(default_backend()),
                    transport,
                    assigned_track_id,
                    self_muted,
                    self_deafened,
                    voice_cfg,
                )
            })
            .await
            .map_err(|e| format!("voice engine startup task failed: {e}"))
            .and_then(|res| res.map_err(|e| e.to_string()));
            match started {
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
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Some((_, publisher)) = screen_publisher {
                            publisher.stop();
                        }
                        if let Some((_, publisher)) = webcam_publisher {
                            publisher.stop();
                        }
                        video_viewers.stop();
                    })
                    .await;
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

    pub(super) async fn start_mic_test(&mut self) {
        if self.servers.voice().is_some() {
            self.update_tx
                .emit(ClientUpdate::Error(
                    "Leave the active voice channel before running Mic Test".into(),
                ))
                .await;
            return;
        }

        self.stop_mic_test().await;
        let capture_device_id = self.config.capture_device_id.clone();
        let playback_device_id = self.config.playback_device_id.clone();
        let profile = self.voice_profile(self.config.audio_bitrate_kbps);
        let dsp = self.config.dsp;
        let input_mode = self.config.effective_input_mode();
        let started = tokio::task::spawn_blocking(move || {
            let backend = default_backend();
            LocalMicTest::start(
                &backend,
                capture_device_id,
                playback_device_id,
                profile,
                dsp,
                input_mode,
            )
        })
        .await
        .map_err(|e| format!("mic test startup task failed: {e}"))
        .and_then(|res| res.map_err(|e| e.to_string()));
        match started {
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

    pub(super) async fn join_viewed_voice(&mut self, channel_id: String) {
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

    pub(super) async fn leave_voice(&mut self) {
        let mut had_voice = false;
        if let Some(conn) = self.servers.voice_server_mut() {
            if let Some(voice) = conn.voice.take() {
                voice.shutdown().await;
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
            self.sound_player.stop_soundboard();
            self.play_sound(SoundEffect::VoiceLeave);
        }
        self.update_tx.emit(ClientUpdate::VoiceLeft).await;
    }

    pub(super) async fn set_self_muted(&mut self, muted: bool) {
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

    pub(super) async fn set_self_deafened(&mut self, deafened: bool) {
        let changed = self.self_deafened != deafened;
        self.self_deafened = deafened;
        if self.self_deafened {
            self.self_muted = true;
            self.sound_player.stop_soundboard();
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

    pub(super) async fn set_saved_input_mode(&mut self, mode: SavedInputMode) {
        self.config.input_mode = mode;
        let _ = self.save_config().await;
        self.sync_input_mode_live();
        self.rebind_global_ptt().await;
    }

    pub(super) async fn set_vad_threshold_dbfs(&mut self, threshold: f32) {
        self.config.vad_threshold_dbfs = threshold.clamp(-65.0, -10.0);
        let _ = self.save_config().await;
        self.sync_input_mode_live();
    }

    pub(super) async fn set_ptt_key(&mut self, key: PttKey) {
        self.config.ptt_key = key;
        let _ = self.save_config().await;
        if self.config.input_mode == SavedInputMode::PushToTalk {
            self.rebind_global_ptt().await;
        }
    }

    pub(super) async fn set_bitrate_kbps(&mut self, kbps: u32) {
        self.config.audio_bitrate_kbps = kbps.clamp(16, 510);
        let _ = self.save_config().await;
        self.sync_voice_bitrate().await;
        if let Some(test) = self.mic_test.as_ref() {
            test.handle()
                .set_bitrate_kbps(self.config.audio_bitrate_kbps);
        }
    }

    pub(super) async fn set_dsp_config(&mut self, dsp_cfg: VoiceDspConfig) {
        self.config.dsp = dsp_cfg;
        let _ = self.save_config().await;
        if let Some(voice) = self.servers.voice() {
            voice.engine.control().set_dsp_config(dsp_cfg);
        }
        if let Some(test) = self.mic_test.as_ref() {
            test.handle().set_dsp_config(dsp_cfg);
        }
    }

    pub(super) async fn set_capture_device(&mut self, device_id: Option<String>) {
        self.config.capture_device_id = device_id;
        let _ = self.save_config().await;
        self.restart_active_audio_streams().await;
    }

    pub(super) async fn set_playback_device(&mut self, device_id: Option<String>) {
        self.config.playback_device_id = device_id;
        let _ = self.save_config().await;
        self.sound_player
            .set_device(self.config.playback_device_id.clone());
        self.restart_active_audio_streams().await;
    }

    pub(super) async fn set_sounds_enabled(&mut self, enabled: bool) {
        self.config.sounds_enabled = enabled;
        if let Err(e) = self.save_config().await {
            warn!(error = %e, "failed to persist client config");
        }
        info!(enabled, "saved notification sounds setting");
    }

    pub(super) async fn set_sound_volume(&mut self, volume: f32) {
        self.config.sound_volume = volume.clamp(0.0, 1.0);
        if let Err(e) = self.save_config().await {
            warn!(error = %e, "failed to persist client config");
        }
        debug!(
            volume = self.config.sound_volume,
            "saved notification sound volume"
        );
    }

    pub(super) fn preview_sound(&self, effect: SoundEffect) {
        self.sound_player.play(effect, self.config.sound_volume);
    }

    pub(super) fn set_track_volume(&mut self, track_id: u32, volume: f32) {
        if let Some(voice) = self.servers.voice_mut() {
            voice.track_volumes.insert(track_id, volume);
            voice.engine.control().set_track_volume(track_id, volume);
        }
    }

    /// Mutes or unmutes a participant or a watched stream for us. A stream's audio isn't
    /// downloaded while it is muted.
    pub(super) async fn set_track_muted(&mut self, track_id: u32, muted: bool) {
        let Some(conn) = self.servers.voice_server_mut() else {
            return;
        };
        let Some(voice) = conn.voice.as_mut() else {
            return;
        };
        let was_muted = voice.track_mutes.insert(track_id, muted).unwrap_or(false);
        voice.engine.control().set_track_muted(track_id, muted);

        let Some(video_track_id) = voice
            .watched_audio_tracks
            .iter()
            .find_map(|(&video, &audio)| (audio == track_id).then_some(video))
        else {
            return;
        };
        if muted == was_muted {
            return;
        }
        match conn.session.subscribe_video(video_track_id, !muted).await {
            Ok(_) => debug!(video_track_id, muted, "switched a watched stream's audio"),
            Err(e) => {
                warn!(video_track_id, muted, error = %e, "failed to switch a watched stream's audio");
                // A failed mute is still silent; a failed unmute would leave us without sound.
                if !muted {
                    self.update_tx
                        .emit(ClientUpdate::Error(format!("Unmute stream failed: {e}")))
                        .await;
                }
            }
        }
    }

    pub(super) fn set_stream_ducking(&mut self, enabled: bool, gain: f32) {
        self.stream_ducking_enabled = enabled;
        self.stream_ducking_gain = gain.clamp(0.05, 1.0);
        if let Some(voice) = self.servers.voice() {
            voice
                .engine
                .control()
                .set_stream_ducking(self.stream_ducking_enabled, self.stream_ducking_gain);
        }
    }

    /// Polls server-side downlink packet counters via a fire-and-forget `Ping` while in voice.
    pub(super) async fn handle_downlink_ping_tick(&mut self) {
        if let Some(conn) = self.servers.voice_server_mut()
            && let Err(e) = conn.session.send_ping().await
        {
            debug!(error = %e, "failed to send downlink stats ping");
        }
    }

    /// Emits 20 Hz voice, video, and mic-test telemetry snapshots and checks AFK idle timeout.
    pub(super) async fn handle_telemetry_tick(&mut self) {
        self.move_to_afk_if_idle().await;
        self.stop_ended_streams().await;
        if let Some(conn) = self.servers.voice_server()
            && let Some(voice) = conn.voice.as_ref()
        {
            let mut snap = voice.engine.control().telemetry_snapshot();
            snap.path = conn.session.path_telemetry();
            let reconnecting = snap.capture_reconnecting || snap.playback_reconnecting;
            self.update_tx.try_emit(ClientUpdate::VoiceTelemetry(snap));
            if reconnecting != self.audio_reconnecting {
                // A device went away or came back: show the current list in Settings.
                self.audio_reconnecting = reconnecting;
                self.emit_device_list().await;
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
                self.update_tx
                    .try_emit(ClientUpdate::VideoTelemetry(video_snap));
            }
        }
        if let Some(test) = self.mic_test.as_ref() {
            let snap = test.handle().snapshot();
            self.update_tx.try_emit(ClientUpdate::MicTestUpdate {
                running: true,
                snapshot: snap,
            });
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
    pub(super) async fn join_voice(&mut self, slot: Slot, channel_id: String) -> bool {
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
        let (had_prev_voice, had_screen_share, had_webcam) =
            if let Some(prev_voice) = conn.voice.take() {
                let had_screen = prev_voice.screen_publisher.is_some();
                let had_webcam = prev_voice.webcam_publisher.is_some();
                prev_voice.shutdown().await;
                self.sound_player.stop_soundboard();
                (true, had_screen, had_webcam)
            } else {
                (false, false, false)
            };

        let resp = match conn
            .session
            .join_voice(&channel_id, self.self_muted, self.self_deafened)
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                if had_prev_voice {
                    let _ = conn.session.leave_voice().await;
                    if had_screen_share {
                        self.update_tx.emit(ClientUpdate::ScreenShareStopped).await;
                    }
                    if had_webcam {
                        self.update_tx.emit(ClientUpdate::WebcamStopped).await;
                    }
                    self.update_tx.emit(ClientUpdate::VoiceLeft).await;
                }
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Join voice failed: {e}")))
                    .await;
                return false;
            }
        };
        let transport = conn.session.datagram_transport();
        let assigned_track_id = resp.assigned_voice_track_id;
        let self_muted = self.self_muted;
        let self_deafened = self.self_deafened;
        let started = tokio::task::spawn_blocking(move || {
            VoiceCallEngine::start(
                Arc::new(default_backend()),
                transport,
                assigned_track_id,
                self_muted,
                self_deafened,
                voice_cfg,
            )
        })
        .await
        .map_err(|e| format!("voice engine startup task failed: {e}"))
        .and_then(|res| res.map_err(|e| e.to_string()));
        let engine = match started {
            Ok(engine) => engine,
            Err(e) => {
                warn!(error = %e, "failed to open OS audio streams; leaving voice");
                let _ = conn.session.leave_voice().await;
                if had_prev_voice {
                    if had_screen_share {
                        self.update_tx.emit(ClientUpdate::ScreenShareStopped).await;
                    }
                    if had_webcam {
                        self.update_tx.emit(ClientUpdate::WebcamStopped).await;
                    }
                    self.update_tx.emit(ClientUpdate::VoiceLeft).await;
                }
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Audio device error: {e}")))
                    .await;
                return false;
            }
        };
        info!(channel_id = %resp.channel_id, track_id = resp.assigned_voice_track_id, bitrate_kbps, "joined voice channel with live audio");
        // Others' streams are watched from the start; the user stops watching the ones they
        // don't want.
        let self_user_id = &conn.session.self_user().id;
        let remote_streams: Vec<u32> = resp
            .active_streams
            .iter()
            .filter(|s| s.owner_user_id != *self_user_id)
            .map(|s| s.video_track_id)
            .collect();
        let video_viewers = VideoViewerManager::new(
            conn.session.video_transport(),
            self.channels.video_pli_tx.clone(),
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
        for track_id in remote_streams {
            info!(
                track_id,
                "watching a stream that was live when we joined voice"
            );
            self.watch_video_stream(track_id, true).await;
        }
        true
    }

    pub(super) async fn handle_voice_room_event(&mut self, slot: Slot, ev: VoiceRoomEvent) {
        let Some(conn) = self.servers.get_mut(slot) else {
            return;
        };
        let self_user_id = conn.session.self_user().id.clone();
        if let Some(voice_room_event::Event::Kicked(kicked)) = ev.event {
            if let Some(voice) = conn.voice.take_if(|v| v.channel_id == ev.channel_id) {
                voice.shutdown().await;
                self.sound_player.stop_soundboard();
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
        // A stream someone else started, which we watch until the user stops watching it.
        let mut auto_watch: Option<u32> = None;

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
                if is_new_remote {
                    auto_watch = Some(info.video_track_id);
                }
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
                // A mute or volume set for the stream's sound ends with it.
                if let Some(stopped) = voice
                    .active_streams
                    .iter()
                    .find(|s| s.video_track_id == track_id)
                {
                    voice.track_mutes.remove(&stopped.audio_track_id);
                    voice.track_volumes.remove(&stopped.audio_track_id);
                }
                voice
                    .active_streams
                    .retain(|s| s.video_track_id != track_id);

                let mut unwatched = false;
                if let Some(handle) = voice.video_viewers.take_track(track_id) {
                    let _ = tokio::task::spawn_blocking(move || handle.stop()).await;
                    info!(track_id, "stopped video stream viewer decoder");
                    unwatched = true;
                }
                if let Some(audio_track_id) = voice.watched_audio_tracks.remove(&track_id) {
                    voice.engine.control().remove_track(audio_track_id);
                }

                let stopped_own = voice.stop_own_publisher(track_id).await;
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
            Some(voice_room_event::Event::SoundboardPlayed(played)) => {
                self.handle_soundboard_played(slot, played.sound_id, played.triggered_by_user_id)
                    .await;
                return;
            }
            // Handled before the room's state is borrowed.
            Some(voice_room_event::Event::Kicked(_) | voice_room_event::Event::Moved(_)) | None => {
            }
        }

        if let Some(effect) = cue {
            self.play_sound(effect);
        }
        if let Some(track_id) = auto_watch {
            info!(
                track_id,
                "watching a stream that started in our voice channel"
            );
            self.watch_video_stream(track_id, true).await;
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
pub(super) fn capped_voice_bitrate_kbps(preferred_kbps: u32, cap_kbps: u32) -> u32 {
    if cap_kbps == 0 {
        preferred_kbps
    } else {
        preferred_kbps.min(cap_kbps)
    }
}

#[cfg(test)]
mod tests {
    use super::{afk_move_due, capped_voice_bitrate_kbps};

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
    fn voice_bitrate_is_lowered_to_the_channel_cap() {
        assert_eq!(capped_voice_bitrate_kbps(192, 96), 96);
        assert_eq!(capped_voice_bitrate_kbps(64, 96), 64);
        // Text channels and channels from before caps existed have none.
        assert_eq!(capped_voice_bitrate_kbps(320, 0), 320);
    }
}
