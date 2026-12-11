//! Voice stage: call controls, participants, stream directory and video stage mount.

use crate::stats::{Counter, format_bitrate};
use entmoot_proto::wire::{VideoCodec, VideoStreamInfo, VideoStreamKind};
use iced::widget::{Column, Space, button, column, container, row, slider, text};
use iced::{Alignment, Element, Length};

use super::avatar;
use crate::{ConnectedServerState, EntmootApp, LocalVideoState, Message, SettingsPage, theme};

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

        let stats_line = self
            .audio_stats_line()
            .map(|line| text(line).size(12).color(theme::TEXT_MUTED));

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
                    avatar::with_speaking_ring(
                        avatar::member_avatar(conn, &p.user_id, &p.display_name, 40.0),
                        speaking,
                    ),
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

                if let Some(jitter_line) = self.remote_track_stats_line(track_id) {
                    card_col = card_col.push(text(jitter_line).size(11).color(theme::TEXT_MUTED));
                }
            }

            cards = cards.push(
                container(card_col)
                    .padding(16)
                    .width(Length::Fill)
                    .style(theme::participant_card_style(speaking)),
            );
        }

        let header = row![
            text(format!("Voice — {ch_name}"))
                .size(22)
                .color(theme::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
            button(text("Settings").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::ToggleSettings(SettingsPage::All)),
        ]
        .align_y(Alignment::Center);

        column![header]
            .push(stats_line)
            .push(device_warning)
            .push(self.view_streams(conn))
            .push(cards)
            .spacing(12)
            .width(Length::Fill)
            .into()
    }

    /// Voice diagnostics line (packet counts, xruns, AEC ERLE, RTT, uplink loss, throughput),
    /// shown only when "Show Audio Information" is enabled in Settings.
    fn audio_stats_line(&self) -> Option<String> {
        if !self.show_audio_info {
            return None;
        }
        let aec_stat = self
            .telemetry
            .echo_return_loss_enhancement_db
            .map(|db| format!("  •  AEC ERLE: {db:.1} dB"))
            .unwrap_or_default();
        Some(format!(
            "TX pkts: {}  •  RX pkts: {}  •  Capture xruns: {}  •  Playback xruns: {}{aec_stat}{}",
            self.telemetry.packets_sent,
            self.telemetry.packets_received,
            self.telemetry.capture_xruns,
            self.telemetry.playback_xruns,
            self.path_stats(),
        ))
    }

    /// Per-participant jitter/FEC/PLC diagnostics line, shown only when "Show Audio Information"
    /// is enabled in Settings.
    fn remote_track_stats_line(&self, track_id: u32) -> Option<String> {
        if !self.show_audio_info {
            return None;
        }
        let track_tel = self.telemetry.remote_tracks.get(&track_id)?;
        Some(format!(
            "Jitter depth: {}/{} frames  •  FEC recovered: {}  •  PLC: {}  •  Late: {}",
            track_tel.jitter.current_depth_frames,
            track_tel.jitter.target_depth_frames,
            track_tel.jitter.packets_fec_recovered,
            track_tel.jitter.packets_concealed,
            track_tel.jitter.packets_late,
        ))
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
                .on_press(Message::OpenShareDialog { new_source: false }),
            LocalVideoState::Starting => button(text("Starting…").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false)),
            LocalVideoState::Live { .. } => button(text("Stop Sharing").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(true, false))
                .on_press(Message::StopScreenShare),
        };

        // Sharing again reuses the remembered source without the picker, so offer a way back to it.
        let change_source_button = (self.screen_source_remembered
            && matches!(conn.screen_share, LocalVideoState::Idle))
        .then(|| {
            button(text("Change Source").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::OpenShareDialog { new_source: true })
        });

        let mut col = Column::new().spacing(8).push(
            row![
                text("Streams").size(16).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                webcam_button,
            ]
            .push(change_source_button)
            .push(share_button)
            .spacing(8)
            .align_y(Alignment::Center),
        );

        for (state, telemetry, [frames_counter, bytes_counter, captured_counter], verb, plain) in [
            (
                &conn.screen_share,
                self.video_telemetry.publishing.as_ref(),
                [
                    Counter::PublishFrames,
                    Counter::PublishBytes,
                    Counter::PublishCaptured,
                ],
                "Sharing",
                "Sharing your screen",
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
                "Your camera is live",
            ),
        ] {
            if let LocalVideoState::Live {
                info,
                backend_label,
                ..
            } = state
            {
                if !self.show_stream_info {
                    col = col.push(text(plain).size(12).color(theme::SPEAKING_GREEN));
                    continue;
                }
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
            let mut details = if self.show_stream_info {
                stream_format(info)
            } else {
                kind_label(info.kind()).to_string()
            };
            if info.audio_track_id > 0 {
                details.push_str("  •  Audio");
            }
            let mut line = row![
                text(owner).size(13).color(theme::TEXT_PRIMARY),
                text(details).size(12).color(theme::TEXT_MUTED),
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

        if let Some(video_stage) = self.view_video_stage_section(conn) {
            col = col.push(video_stage);
        }

        col.into()
    }
}

/// Short label such as `Screen 1920×1080 60 fps AV1` or `Camera 1280×720 30 fps H.264`.
fn stream_format(info: &VideoStreamInfo) -> String {
    let kind = kind_label(info.kind());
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

/// `Screen` or `Camera`.
pub(super) fn kind_label(kind: VideoStreamKind) -> &'static str {
    match kind {
        VideoStreamKind::VideoStreamScreen => "Screen",
        VideoStreamKind::VideoStreamWebcam => "Camera",
    }
}

#[cfg(test)]
mod tests {
    use entmoot_audio::{JitterStats, TrackActivity};
    use entmoot_client_core::RemoteTrackTelemetry;

    use crate::{EntmootApp, Message};

    #[test]
    fn audio_details_show_only_when_turned_on() {
        let (mut app, _) = EntmootApp::boot();
        app.telemetry.packets_sent = 42;
        app.telemetry.packets_received = 17;
        app.telemetry.remote_tracks.insert(
            5,
            RemoteTrackTelemetry {
                activity: TrackActivity::default(),
                jitter: JitterStats {
                    current_depth_frames: 2,
                    target_depth_frames: 3,
                    ..JitterStats::default()
                },
            },
        );

        assert_eq!(app.audio_stats_line(), None, "audio stats start hidden");
        assert_eq!(
            app.remote_track_stats_line(5),
            None,
            "per-track jitter stats start hidden"
        );

        let _ = app.update(Message::ToggleAudioInfo);
        assert!(
            app.audio_stats_line()
                .is_some_and(|s| s.starts_with("TX pkts: 42  •  RX pkts: 17"))
        );
        assert!(
            app.remote_track_stats_line(5)
                .is_some_and(|s| s.starts_with("Jitter depth: 2/3 frames"))
        );
    }
}
