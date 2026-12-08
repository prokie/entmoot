//! Voice stage: call controls, participants, streams and video tiles.

use crate::stats::{Counter, format_bitrate};
use crate::video_tile::VideoTile;
use entmoot_audio::NoiseSuppressionMode;
use entmoot_client_core::SavedInputMode;
use entmoot_proto::wire::{VideoCodec, VideoStreamInfo, VideoStreamKind};
use iced::widget::{
    Column, Row, Space, button, column, container, mouse_area, row, shader, slider, stack, text,
};
use iced::{Alignment, Element, Length};

use crate::{
    ConnectedServerState, EntmootApp, LocalVideoState, Message, PREVIEW_TILE_HEIGHT,
    VIDEO_TILE_HEIGHT, theme,
};

impl EntmootApp {
    pub(super) fn view_voice_stage<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Element<'a, Message> {
        let ch_name = conn
            .active_voice_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str())
            .unwrap_or("Voice Channel");

        // Bitrate & gating controls strip
        let mut bitrate_row = Row::new()
            .spacing(6)
            .align_y(Alignment::Center)
            .push(text("Opus Bitrate:").size(12).color(theme::TEXT_MUTED));
        for kbps in [96u32, 128, 192, 256, 320] {
            bitrate_row = bitrate_row.push(
                button(text(format!("{kbps}k")).size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(false, self.bitrate_kbps == kbps))
                    .on_press(Message::SetBitrateKbps(kbps)),
            );
        }
        bitrate_row = bitrate_row
            .push(Space::new().width(12))
            .push(text("Mic Gate:").size(12).color(theme::TEXT_MUTED))
            .push(
                button(text("VAD").size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(
                        false,
                        self.input_mode == SavedInputMode::VoiceActivity,
                    ))
                    .on_press(Message::SetInputMode(SavedInputMode::VoiceActivity)),
            )
            .push(
                button(text("PTT").size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(
                        false,
                        self.input_mode == SavedInputMode::PushToTalk,
                    ))
                    .on_press(Message::SetInputMode(SavedInputMode::PushToTalk)),
            )
            .push(
                button(text("Open").size(12))
                    .padding([4, 9])
                    .style(theme::toggle_button(
                        false,
                        self.input_mode == SavedInputMode::OpenMic,
                    ))
                    .on_press(Message::SetInputMode(SavedInputMode::OpenMic)),
            );

        let dsp_row = row![
            text("Denoise:").size(12).color(theme::TEXT_MUTED),
            button(text("DeepFilter").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.noise_suppression == NoiseSuppressionMode::DeepFilter,
                ))
                .on_press(Message::SetNoiseSuppression(
                    NoiseSuppressionMode::DeepFilter
                )),
            button(text("RNNoise").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.noise_suppression == NoiseSuppressionMode::Neural,
                ))
                .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Neural)),
            button(text("Classic").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.noise_suppression == NoiseSuppressionMode::Classic,
                ))
                .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Classic)),
            button(text("Off").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.noise_suppression == NoiseSuppressionMode::Off,
                ))
                .on_press(Message::SetNoiseSuppression(NoiseSuppressionMode::Off)),
            Space::new().width(12),
            button(text("AEC3").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.echo_cancellation,
                ))
                .on_press(Message::ToggleAec),
            button(text("AGC2").size(12))
                .padding([4, 9])
                .style(theme::toggle_button(
                    false,
                    self.dsp_config.auto_gain_control,
                ))
                .on_press(Message::ToggleAgc),
            Space::new().width(Length::Fill),
            button(text("Audio Settings").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::ToggleAudioSettings),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        let aec_stat = self
            .telemetry
            .echo_return_loss_enhancement_db
            .map(|db| format!("  •  AEC ERLE: {db:.1} dB"))
            .unwrap_or_default();

        let stats_line = text(format!(
            "TX pkts: {}  •  RX pkts: {}  •  Capture xruns: {}  •  Playback xruns: {}{aec_stat}{}",
            self.telemetry.packets_sent,
            self.telemetry.packets_received,
            self.telemetry.capture_xruns,
            self.telemetry.playback_xruns,
            self.path_stats(),
        ))
        .size(12)
        .color(theme::TEXT_MUTED);

        let device_warning = match (
            self.telemetry.capture_reconnecting,
            self.telemetry.playback_reconnecting,
        ) {
            (true, true) => Some("Microphone and speakers disconnected, reconnecting…"),
            (true, false) => Some("Microphone disconnected, reconnecting…"),
            (false, true) => Some("Speakers disconnected, reconnecting…"),
            (false, false) => None,
        }
        .map(|warning| text(warning).size(13).color(theme::WARN_AMBER));

        let mut cards = Column::new().spacing(12);
        for p in &conn.voice_participants {
            let is_self = p.user_id == conn.self_user.id;
            let speaking = self.is_participant_speaking(p, is_self);

            let mut card_col = Column::new().spacing(8);
            let title_text = if is_self {
                format!("{} (You)", p.display_name)
            } else {
                p.display_name.clone()
            };

            let status_label = if is_self && self.telemetry.capture_reconnecting {
                text("Mic disconnected").size(12).color(theme::WARN_AMBER)
            } else if p.self_deafened {
                text("Deafened").size(12).color(theme::DANGER_RED)
            } else if p.self_muted {
                text("Muted").size(12).color(theme::WARN_AMBER)
            } else if speaking {
                text("Speaking").size(12).color(theme::SPEAKING_GREEN)
            } else {
                text("Connected").size(12).color(theme::TEXT_MUTED)
            };

            card_col = card_col.push(
                row![
                    container(Space::new().width(10).height(10))
                        .style(theme::speaking_dot_style(speaking)),
                    text(title_text).size(16).color(theme::TEXT_PRIMARY),
                    Space::new().width(Length::Fill),
                    status_label,
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );

            if !is_self {
                let track_id = p.voice_track_id;
                let vol = self.track_volumes.get(&track_id).copied().unwrap_or(1.0);
                let muted = self.track_mutes.get(&track_id).copied().unwrap_or(false);
                let vol_pct = (vol * 100.0).round() as u32;

                card_col = card_col.push(
                    row![
                        text(format!("Volume {vol_pct}%"))
                            .size(12)
                            .color(theme::TEXT_MUTED)
                            .width(90),
                        slider(0.0..=2.0, vol, move |v| Message::TrackVolumeChanged {
                            track_id,
                            volume: v,
                        })
                        .step(0.05_f32),
                        button(text(if muted { "Unmute" } else { "Mute" }).size(12))
                            .padding([4, 10])
                            .style(theme::toggle_button(muted, false))
                            .on_press(Message::ToggleTrackMute(track_id)),
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                );

                if let Some(track_tel) = self.telemetry.remote_tracks.get(&track_id) {
                    card_col = card_col.push(
                        text(format!(
                            "Jitter depth: {}/{} frames  •  FEC recovered: {}  •  PLC: {}  •  Late: {}",
                            track_tel.jitter.current_depth_frames,
                            track_tel.jitter.target_depth_frames,
                            track_tel.jitter.packets_fec_recovered,
                            track_tel.jitter.packets_concealed,
                            track_tel.jitter.packets_late,
                        ))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                    );
                }
            }

            cards = cards.push(
                container(card_col)
                    .padding(16)
                    .width(Length::Fill)
                    .style(theme::participant_card_style(speaking)),
            );
        }

        column![
            text(format!("Voice — {ch_name}"))
                .size(22)
                .color(theme::TEXT_PRIMARY),
            bitrate_row,
            dsp_row,
            stats_line,
        ]
        .push(device_warning)
        .push(self.view_streams(conn))
        .push(cards)
        .spacing(12)
        .width(Length::Fill)
        .into()
    }

    /// RTT, uplink loss and throughput of the QUIC connection, for the voice stats line.
    fn path_stats(&self) -> String {
        let path = &self.telemetry.path;
        if path.rtt.is_zero() {
            return String::new();
        }
        let mut out = format!("  •  RTT: {} ms", path.rtt.as_millis());
        if let (Some(sent), Some(lost)) = (
            self.rates.rate(Counter::PathSentPackets),
            self.rates.rate(Counter::PathLostPackets),
        ) && sent > 0.0
        {
            out.push_str(&format!("  •  Uplink loss: {:.1}%", lost / sent * 100.0));
        }
        if let (Some(tx), Some(rx)) = (
            self.rates.rate(Counter::PathTxBytes),
            self.rates.rate(Counter::PathRxBytes),
        ) {
            out.push_str(&format!(
                "  •  Up: {}  •  Down: {}",
                format_bitrate(tx * 8.0),
                format_bitrate(rx * 8.0)
            ));
        }
        out
    }

    /// Screen share & webcam controls, the voice channel's live streams and a tile per watched
    /// stream.
    fn view_streams<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
        let webcam_button = match &conn.webcam {
            LocalVideoState::Idle => button(text("Start Camera").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::StartWebcam),
            LocalVideoState::Starting => button(text("Starting Camera…").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false)),
            LocalVideoState::Live { .. } => button(text("Stop Camera").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(true, false))
                .on_press(Message::StopWebcam),
        };
        let share_button = match &conn.screen_share {
            LocalVideoState::Idle => button(text("Share Screen").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::StartScreenShare),
            LocalVideoState::Starting => button(text("Starting…").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false)),
            LocalVideoState::Live { .. } => button(text("Stop Sharing").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(true, false))
                .on_press(Message::StopScreenShare),
        };

        let mut col = Column::new().spacing(8).push(
            row![
                text("Streams").size(16).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                webcam_button,
                share_button,
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        );

        for (state, telemetry, [frames_counter, bytes_counter, captured_counter], verb) in [
            (
                &conn.screen_share,
                self.video_telemetry.publishing.as_ref(),
                [
                    Counter::PublishFrames,
                    Counter::PublishBytes,
                    Counter::PublishCaptured,
                ],
                "Sharing",
            ),
            (
                &conn.webcam,
                self.video_telemetry.webcam_publishing.as_ref(),
                [
                    Counter::WebcamFrames,
                    Counter::WebcamBytes,
                    Counter::WebcamCaptured,
                ],
                "Camera live",
            ),
        ] {
            if let LocalVideoState::Live {
                info,
                backend_label,
                preview,
            } = state
            {
                let stats = telemetry
                    .map(|p| {
                        let fps = self
                            .rates
                            .rate(frames_counter)
                            .map_or_else(|| "–".to_string(), |fps| format!("{fps:.0}"));
                        let captured = self
                            .rates
                            .rate(captured_counter)
                            .map_or_else(|| "–".to_string(), |fps| format!("{fps:.0}"));
                        let sent = self
                            .rates
                            .rate(bytes_counter)
                            .map_or_else(|| "–".to_string(), |b| format_bitrate(b * 8.0));
                        // Where each frame's time goes; the three must fit in 1/target_fps.
                        let upload = if p.upload_ms > 0.0 {
                            format!(" + upload {:.1}", p.upload_ms)
                        } else {
                            String::new()
                        };
                        format!(
                            "  •  {fps}/{} fps ({captured} captured)  •  {sent} of {} kbps  •  \
                             convert {:.1}{upload} + encode {:.1} ms",
                            p.target_fps, p.bitrate_kbps, p.convert_ms, p.encode_ms
                        )
                    })
                    .unwrap_or_default();
                col = col.push(
                    text(format!(
                        "{verb} {}  •  {backend_label}{stats}",
                        stream_format(info)
                    ))
                    .size(12)
                    .color(theme::SPEAKING_GREEN),
                );
                let aspect = if info.width > 0 && info.height > 0 {
                    info.width as f32 / info.height as f32
                } else {
                    16.0 / 9.0
                };
                col = col.push(
                    container(
                        shader(VideoTile::new(info.video_track_id, preview.clone()))
                            .width(PREVIEW_TILE_HEIGHT * aspect)
                            .height(PREVIEW_TILE_HEIGHT),
                    )
                    .style(theme::video_tile_style),
                );
            }
        }

        if conn.video_streams.is_empty() {
            col = col.push(
                text("No one is streaming.")
                    .size(12)
                    .color(theme::TEXT_MUTED),
            );
        }
        for info in &conn.video_streams {
            let track_id = info.video_track_id;
            let is_self = info.owner_user_id == conn.self_user.id;
            let owner = if is_self {
                format!("{} (You)", info.owner_display_name)
            } else {
                info.owner_display_name.clone()
            };
            let mut line = row![
                text(owner).size(13).color(theme::TEXT_PRIMARY),
                text(stream_format(info)).size(12).color(theme::TEXT_MUTED),
                Space::new().width(Length::Fill),
            ]
            .spacing(10)
            .align_y(Alignment::Center);
            if !is_self {
                let watching = conn.watched_streams.iter().any(|(id, _)| *id == track_id);
                line = line.push(if watching {
                    button(text("Stop Watching").size(12))
                        .padding([4, 10])
                        .style(theme::toggle_button(false, true))
                        .on_press(Message::StopWatchingStream(track_id))
                } else {
                    button(text("Watch").size(12))
                        .padding([4, 10])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::WatchStream(track_id))
                });
            }
            col = col.push(
                container(line)
                    .padding([8, 12])
                    .width(Length::Fill)
                    .style(theme::card_style),
            );
        }

        for (track_id, slot) in &conn.watched_streams {
            let track_id = *track_id;
            let owner = conn
                .video_streams
                .iter()
                .find(|s| s.video_track_id == track_id)
                .map_or("Stream", |s| s.owner_display_name.as_str());
            let stats = match self.video_telemetry.watching.get(&track_id) {
                Some(t) if t.frames_decoded > 0 => {
                    let fps = self
                        .rates
                        .rate(Counter::WatchFrames(track_id))
                        .map_or_else(|| "–".to_string(), |fps| format!("{fps:.0}"));
                    format!(
                        "{}×{}  •  {}  •  {fps} fps  •  {} dropped",
                        t.width, t.height, t.backend_label, t.frames_dropped
                    )
                }
                _ => "Waiting for a keyframe…".to_string(),
            };
            let header = row![
                text(owner).size(13).color(theme::TEXT_PRIMARY),
                text(stats).size(11).color(theme::TEXT_MUTED),
                Space::new().width(Length::Fill),
                button(text("Fullscreen").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::ToggleStreamFullscreen(track_id)),
                button(text("Stop Watching").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::StopWatchingStream(track_id)),
            ]
            .spacing(10)
            .align_y(Alignment::Center);
            let tile = container(
                mouse_area(
                    shader(VideoTile::new(track_id, slot.clone()))
                        .width(Length::Fill)
                        .height(VIDEO_TILE_HEIGHT),
                )
                .on_double_click(Message::ToggleStreamFullscreen(track_id)),
            )
            .width(Length::Fill)
            .style(theme::video_tile_style);
            col = col.push(column![header, tile].spacing(6));
        }

        col.into()
    }

    /// The fullscreen stream filling the whole window, if one is set and still watched. Esc,
    /// double-click or the corner button leaves it.
    pub(crate) fn view_fullscreen_stream(&self) -> Option<Element<'_, Message>> {
        let track_id = self.fullscreen_stream?;
        let conn = self.connected.as_ref()?;
        let (_, slot) = conn
            .watched_streams
            .iter()
            .find(|(id, _)| *id == track_id)?;
        let owner = conn
            .video_streams
            .iter()
            .find(|s| s.video_track_id == track_id)
            .map_or("Stream", |s| s.owner_display_name.as_str());

        let video = container(
            mouse_area(
                shader(VideoTile::new(track_id, slot.clone()))
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .on_double_click(Message::ExitStreamFullscreen),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::video_tile_style);
        let bar = container(
            row![
                text(owner).size(13).color(theme::TEXT_PRIMARY),
                text("Esc to exit").size(11).color(theme::TEXT_MUTED),
                button(text("Exit Fullscreen").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::ExitStreamFullscreen),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        )
        .padding([6, 10])
        .style(theme::fullscreen_bar_style);
        let overlay = container(bar)
            .width(Length::Fill)
            .align_x(Alignment::End)
            .padding(12);

        Some(stack![video, overlay].into())
    }
}

/// Short label such as `Screen 1920×1080 60 fps AV1` or `Camera 1280×720 30 fps H.264`.
fn stream_format(info: &VideoStreamInfo) -> String {
    let kind = match info.kind() {
        VideoStreamKind::VideoStreamScreen => "Screen",
        VideoStreamKind::VideoStreamWebcam => "Camera",
    };
    let codec = match info.codec() {
        VideoCodec::Av1 => "AV1",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::H264 => "H.264",
    };
    let chroma = if info.chroma_444 { " 4:4:4" } else { "" };
    format!(
        "{kind} {}×{} {} fps {codec}{chroma}",
        info.width, info.height, info.fps_num
    )
}
