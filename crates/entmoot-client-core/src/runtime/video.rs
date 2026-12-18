//! Screen share and webcam publishing, remote stream viewing, PLI recovery, and source probing.

use entmoot_audio::{AudioAppSource, AudioBackend, SoundEffect, StreamConfig, default_backend};
use entmoot_proto::media::VideoCodecId;
use entmoot_proto::wire::{StartVideoStreamRequest, VideoStreamInfo, VideoStreamKind};
use entmoot_video::{
    CaptureConfig, CaptureError, CaptureTargetInfo, FfmpegVideoEncoder, VideoCaptureStream,
    VideoEncoder, VideoEncoderConfig, WebcamConfig, capture_target_thumbnails,
    list_capture_targets, list_webcam_devices, start_screen_capture, start_webcam_capture,
};
use tracing::{debug, info, warn};

use crate::video::{
    AttachedStreamAudio, ScreenShareConfig, StreamQuality, VideoFrameSlot, VideoPublishEngine,
    VideoPublishStartParams, WebcamShareConfig, compute_encode_dimensions,
    negotiate_codec_for_participants, participant_decoder_codecs, proto_codec_from_video,
};

use super::{ActorState, ClientUpdate};

/// One of our own outgoing video streams. A user publishes at most one of each at a time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalStream {
    Screen,
    Webcam,
}

impl LocalStream {
    pub(super) const ALL: [Self; 2] = [Self::Screen, Self::Webcam];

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

    pub(super) const fn stopped(self) -> ClientUpdate {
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
pub(super) struct PublishSettings {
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

/// A capture that finished starting in the background (or failed), ready to be published.
pub(super) struct PendingPublish {
    origin_channel_id: String,
    settings: PublishSettings,
    result: Result<VideoCaptureStream, CaptureError>,
}

impl ActorState {
    pub(super) async fn emit_video_sources(&self) -> Vec<CaptureTargetInfo> {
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

    pub(super) async fn emit_share_sources_with_thumbnails(&self) {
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

    pub(super) async fn start_screen_share(&mut self, config: ScreenShareConfig) {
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

    pub(super) fn set_screen_share_bitrate_kbps(&self, kbps: u32) {
        if let Some(voice) = self.servers.voice()
            && let Some((_, publisher)) = voice.screen_publisher.as_ref()
        {
            publisher.control().set_bitrate_kbps(kbps);
        }
    }

    pub(super) async fn set_stream_quality(
        &mut self,
        kind: VideoStreamKind,
        quality: StreamQuality,
    ) {
        let quality = quality.sanitized(kind);
        match kind {
            VideoStreamKind::VideoStreamScreen => self.config.screen_share_quality = quality,
            VideoStreamKind::VideoStreamWebcam => self.config.webcam_quality = quality,
        }
        if let Err(e) = self.save_config().await {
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

    pub(super) async fn set_webcam_device(&mut self, device_id: Option<String>) {
        self.config.webcam_device_id = device_id.clone();
        let _ = self.save_config().await;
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

    pub(super) async fn watch_video_stream(&mut self, track_id: u32, include_audio: bool) {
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

        // Audio muted before we stopped watching stays muted, so don't download it.
        let audio_muted = voice
            .active_streams
            .iter()
            .find(|s| s.video_track_id == track_id)
            .and_then(|s| voice.track_mutes.get(&s.audio_track_id))
            .copied()
            .unwrap_or(false);
        match conn
            .session
            .subscribe_video(track_id, include_audio && !audio_muted)
            .await
        {
            Ok(info) => {
                if include_audio && info.audio_track_id > 0 {
                    let audio_track_id = info.audio_track_id;
                    voice.watched_audio_tracks.insert(track_id, audio_track_id);
                    // Stopping watching cleared the mixer's controls for the stream's sound;
                    // a mute or volume set before then still applies.
                    let ctl = voice.engine.control();
                    if let Some(&muted) = voice.track_mutes.get(&audio_track_id) {
                        ctl.set_track_muted(audio_track_id, muted);
                    }
                    if let Some(&volume) = voice.track_volumes.get(&audio_track_id) {
                        ctl.set_track_volume(audio_track_id, volume);
                    }
                } else if let Some(audio_track_id) = voice.watched_audio_tracks.remove(&track_id) {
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
                if let Some(handle) = voice.video_viewers.take_track(track_id) {
                    let _ = tokio::task::spawn_blocking(move || handle.stop()).await;
                    info!(track_id, "stopped video stream viewer decoder");
                }
                warn!(track_id, error = %e, "subscribe_video RPC failed");
                self.update_tx
                    .emit(ClientUpdate::Error(format!("Watch stream failed: {e}")))
                    .await;
            }
        }
    }

    pub(super) async fn stop_watching_video_stream(&mut self, track_id: u32) {
        let Some(conn) = self.servers.voice_server_mut() else {
            return;
        };
        let Some(voice) = conn.voice.as_mut() else {
            return;
        };
        if let Some(handle) = voice.video_viewers.take_track(track_id) {
            let _ = tokio::task::spawn_blocking(move || handle.stop()).await;
            info!(track_id, "stopped video stream viewer decoder");
        }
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

    pub(super) async fn handle_video_pli(&mut self, track_id: u32) {
        if let Some(conn) = self.servers.voice_server_mut()
            && conn
                .voice
                .as_ref()
                .is_some_and(|v| v.video_viewers.is_watching(track_id))
            && let Err(e) = conn.session.request_keyframe(track_id).await
        {
            warn!(track_id, error = %e, "failed to send recovery keyframe request");
        }
    }

    /// Stops our local `stream` if it is live, and tells the SFU and the UI.
    pub(super) async fn stop_local_stream(&mut self, stream: LocalStream) {
        let Some(conn) = self.servers.voice_server_mut() else {
            return;
        };
        let Some(voice) = conn.voice.as_mut() else {
            return;
        };
        let Some((info, publisher)) = voice.publisher_mut(stream).take() else {
            return;
        };
        let _ = tokio::task::spawn_blocking(move || publisher.stop()).await;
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

    /// Stops those of our streams whose capture source went away, so viewers aren't left with its
    /// last frame. Called on every telemetry tick while in voice.
    pub(super) async fn stop_ended_streams(&mut self) {
        for stream in LocalStream::ALL {
            let ended = self.servers.voice_mut().is_some_and(|voice| {
                voice
                    .publisher_mut(stream)
                    .as_ref()
                    .is_some_and(|(_, publisher)| publisher.has_ended())
            });
            if ended {
                info!(
                    stream = stream.noun(),
                    "capture source went away; stopping stream"
                );
                self.stop_local_stream(stream).await;
                self.update_tx
                    .emit(ClientUpdate::StreamSourceClosed(stream.wire_kind()))
                    .await;
            }
        }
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
        let tx = self.channels.publish_ready_tx.clone();
        // Capture startup can show an interactive picker (e.g. the ScreenCast portal), so it
        // runs in a task to keep mute, chat and voice responsive meanwhile.
        tokio::spawn(async move {
            struct PanicGuard(
                Option<(
                    tokio::sync::mpsc::Sender<PendingPublish>,
                    String,
                    PublishSettings,
                )>,
            );

            impl Drop for PanicGuard {
                fn drop(&mut self) {
                    if let Some((tx, origin_channel_id, settings)) = self.0.take() {
                        let _ = tx.try_send(PendingPublish {
                            origin_channel_id,
                            settings,
                            result: Err(CaptureError::Backend("capture task panicked".into())),
                        });
                    }
                }
            }

            let mut guard = PanicGuard(Some((tx, origin_channel_id, settings)));
            let result = capture.await;
            if let Some((tx, origin_channel_id, settings)) = guard.0.take() {
                let _ = tx
                    .send(PendingPublish {
                        origin_channel_id,
                        settings,
                        result,
                    })
                    .await;
            }
        });
        true
    }

    pub(super) async fn begin_start_webcam(&mut self, mut config: WebcamShareConfig) {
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
        if let Err(e) = self.save_config().await {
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
    pub(super) async fn finish_start_stream(&mut self, done: PendingPublish) {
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
            let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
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

        let gpu = capture.gpu_device().cloned();
        let encoder = match tokio::task::spawn_blocking(move || {
            FfmpegVideoEncoder::open_with_device(enc_cfg, gpu)
        })
        .await
        {
            Ok(Ok(enc)) => enc,
            Ok(Err(e)) => {
                warn!(stream = stream.noun(), ?chosen_codec, error = %e, "failed to open video encoder");
                let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
                self.update_tx
                    .emit(ClientUpdate::Error(format!(
                        "Video encoder for your {} failed to start: {e}",
                        stream.noun()
                    )))
                    .await;
                return;
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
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
            let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
            return;
        };
        if conn
            .voice
            .as_ref()
            .is_none_or(|v| v.channel_id != origin_channel_id)
        {
            let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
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
                let _ = tokio::task::spawn_blocking(move || capture.stop()).await;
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
        let params = VideoPublishStartParams {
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
        };
        let rt = tokio::runtime::Handle::current();
        let started = tokio::task::spawn_blocking(move || {
            let _enter = rt.enter();
            VideoPublishEngine::start(capture, Box::new(encoder), params)
        })
        .await
        .map_err(|e| format!("video publisher startup task failed: {e}"))
        .and_then(|res| res.map_err(|e| e.to_string()));
        match started {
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

    use super::enrich_app_audio_names;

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
}
