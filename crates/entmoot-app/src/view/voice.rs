//! Voice stage: header bar, participant tiles, stream directory, video stage mount and the
//! floating call controls.

use crate::stats::{Counter, format_bitrate};
use entmoot_proto::wire::{VideoCodec, VideoStreamInfo, VideoStreamKind, VoiceParticipant};
use iced::widget::text::Wrapping;
use iced::widget::{
    Column, Row, Space, button, column, container, responsive, row, scrollable, slider, stack,
    text, tooltip,
};
use iced::{Alignment, Element, Length, Padding};

use super::avatar;
use super::icons::{self, Icon};
use crate::{ConnectedServerState, EntmootApp, LocalVideoState, Message, theme};

/// Width of a participant tile.
const TILE_WIDTH: f32 = 220.0;
/// Height of a participant tile, without audio information.
const TILE_HEIGHT: f32 = 188.0;
/// Extra tile height for the per-track audio information line.
const TILE_STATS_HEIGHT: f32 = 44.0;
/// Space between participant tiles, across and down.
const TILE_SPACING: f32 = 16.0;
/// Padding around the stage's content.
const STAGE_PADDING: f32 = 24.0;
/// Room kept free under the stage's content for the floating call controls.
const CONTROLS_CLEARANCE: f32 = 88.0;

impl EntmootApp {
    /// The voice channel we are in: its header bar, then `banners`, then the participants (and
    /// streams), with the call controls floating at the bottom.
    pub(super) fn view_voice_stage<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        banners: Option<Element<'a, Message>>,
    ) -> Element<'a, Message> {
        let ch_name = conn
            .active_voice_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str())
            .unwrap_or("Voice Channel");
        let in_call = conn.voice_participants.len();
        let header = super::header_bar(
            row![
                icons::icon(Icon::Volume2, 18.0, theme::TEXT_MUTED),
                text(ch_name).size(18).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                text(format!("{in_call} connected"))
                    .size(12)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );

        let device_warning = match (
            self.telemetry.capture_reconnecting,
            self.telemetry.playback_reconnecting,
        ) {
            (true, true) => Some("Microphone and speakers disconnected, reconnecting…"),
            (true, false) => Some("Microphone disconnected, reconnecting…"),
            (false, true) => Some("Speakers disconnected, reconnecting…"),
            (false, false) => None,
        };
        let stats_line = self.audio_stats_line();
        let notices = (device_warning.is_some() || stats_line.is_some()).then(|| {
            column![]
                .push(device_warning.map(|w| text(w).size(13).color(theme::WARN_AMBER)))
                .push(stats_line.map(|line| text(line).size(12).color(theme::TEXT_MUTED)))
                .spacing(6)
                .padding(Padding {
                    top: 12.0,
                    right: STAGE_PADDING,
                    bottom: 0.0,
                    left: STAGE_PADDING,
                })
        });

        let body: Element<'a, Message> = if let Some(streams) = self.view_streams(conn) {
            // Streams come first; everything scrolls.
            scrollable(
                column![
                    streams,
                    container(self.view_participant_tiles(conn)).center_x(Length::Fill),
                    Space::new().height(CONTROLS_CLEARANCE),
                ]
                .spacing(20)
                .padding(STAGE_PADDING),
            )
            .height(Length::Fill)
            .into()
        } else {
            // Only participants: centered on the stage when they fit, else scrolling.
            let tile_height = self.tile_height();
            let tiles = responsive(move |size| {
                let per_row = ((size.width - 2.0 * STAGE_PADDING + TILE_SPACING)
                    / (TILE_WIDTH + TILE_SPACING))
                    .floor()
                    .max(1.0) as usize;
                let rows = in_call.div_ceil(per_row);
                let grid_height =
                    rows as f32 * tile_height + rows.saturating_sub(1) as f32 * TILE_SPACING;
                if grid_height + 2.0 * STAGE_PADDING + CONTROLS_CLEARANCE <= size.height {
                    container(self.view_participant_tiles(conn))
                        .center(Length::Fill)
                        .padding(Padding {
                            top: STAGE_PADDING,
                            right: STAGE_PADDING,
                            bottom: CONTROLS_CLEARANCE,
                            left: STAGE_PADDING,
                        })
                        .into()
                } else {
                    scrollable(
                        column![
                            container(self.view_participant_tiles(conn)).center_x(Length::Fill),
                            Space::new().height(CONTROLS_CLEARANCE),
                        ]
                        .padding(STAGE_PADDING),
                    )
                    .height(Length::Fill)
                    .into()
                }
            });
            column![]
                .push(notices)
                .push(tiles)
                .height(Length::Fill)
                .into()
        };

        let controls = container(self.view_call_controls(conn))
            .center_x(Length::Fill)
            .align_bottom(Length::Fill)
            .padding(Padding {
                bottom: 20.0,
                ..Padding::ZERO
            });

        column![header]
            .push(banners)
            .push(
                stack![body, controls]
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// Height of every participant tile: taller while they show audio information.
    fn tile_height(&self) -> f32 {
        if self.show_audio_info {
            TILE_HEIGHT + TILE_STATS_HEIGHT
        } else {
            TILE_HEIGHT
        }
    }

    /// A tile per participant of our voice channel, in rows centered on the stage.
    fn view_participant_tiles<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Element<'a, Message> {
        Row::with_children(
            conn.voice_participants
                .iter()
                .map(|p| self.view_participant_tile(conn, p)),
        )
        .spacing(TILE_SPACING)
        .wrap()
        .vertical_spacing(TILE_SPACING)
        .align_x(Alignment::Center)
        .into()
    }

    /// `p`'s tile: their avatar (ringed green while speaking), name and mute state, and for
    /// others how loud we hear them.
    fn view_participant_tile<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        p: &'a VoiceParticipant,
    ) -> Element<'a, Message> {
        let is_self = p.user_id == conn.self_user.id;
        let speaking = self.is_participant_speaking(p, is_self);

        let mut name_row = row![
            container(
                text(&p.display_name)
                    .size(15)
                    .color(theme::TEXT_PRIMARY)
                    .wrapping(Wrapping::None),
            )
            .max_width(TILE_WIDTH - 80.0)
            .clip(true),
        ]
        .spacing(6)
        .align_y(Alignment::Center);
        if p.self_muted {
            name_row = name_row.push(icons::icon(Icon::MicOff, 15.0, theme::DANGER_RED));
        }
        if p.self_deafened {
            name_row = name_row.push(icons::icon(Icon::HeadphoneOff, 15.0, theme::DANGER_RED));
        }

        let subtitle = if is_self && self.telemetry.capture_reconnecting {
            text("Mic disconnected").size(12).color(theme::WARN_AMBER)
        } else if is_self {
            text("You").size(12).color(theme::TEXT_MUTED)
        } else if speaking {
            text("Speaking").size(12).color(theme::SPEAKING_GREEN)
        } else {
            text(" ").size(12)
        };

        let mut col = column![
            avatar::with_speaking_ring(
                avatar::member_avatar(conn, &p.user_id, &p.display_name, 64.0),
                speaking,
            ),
            column![name_row, subtitle]
                .spacing(2)
                .align_x(Alignment::Center),
        ]
        .spacing(10)
        .align_x(Alignment::Center);

        if !is_self {
            let track_id = p.voice_track_id;
            let vol = self.track_volumes.get(&track_id).copied().unwrap_or(1.0);
            let muted = self.track_mutes.get(&track_id).copied().unwrap_or(false);
            let (mute_icon, mute_color, mute_tip) = if muted {
                (Icon::VolumeX, theme::DANGER_RED, "Unmute for Me")
            } else {
                (Icon::Volume2, theme::ICON, "Mute for Me")
            };
            col = col.push(
                row![
                    super::with_tooltip(
                        button(icons::icon(mute_icon, 16.0, mute_color))
                            .padding(5)
                            .style(theme::icon_button(false))
                            .on_press(Message::ToggleTrackMute(track_id)),
                        mute_tip,
                        tooltip::Position::Top,
                    ),
                    slider(0.0..=2.0, vol, move |v| Message::TrackVolumeChanged {
                        track_id,
                        volume: v,
                    })
                    .step(0.05_f32),
                    text(format!("{}%", (vol * 100.0).round() as u32))
                        .size(11)
                        .color(theme::TEXT_MUTED)
                        .width(32),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
            if let Some(jitter_line) = self.remote_track_stats_line(track_id) {
                col = col.push(text(jitter_line).size(10).color(theme::TEXT_MUTED));
            }
        }

        container(col)
            .center_x(TILE_WIDTH)
            .center_y(self.tile_height())
            .padding(14)
            .style(theme::participant_card_style(speaking))
            .into()
    }

    /// The call controls floating at the bottom of the voice stage: camera, screen share and,
    /// once a source is remembered, changing it.
    fn view_call_controls<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
        let control = |icon: Icon, tip: &'a str, live: bool, on_press: Option<Message>| {
            let color = if on_press.is_some() {
                theme::TEXT_PRIMARY
            } else {
                theme::TEXT_MUTED
            };
            super::with_tooltip(
                button(container(icons::icon(icon, 20.0, color)).center(Length::Fill))
                    .width(44)
                    .height(44)
                    .padding(0)
                    .style(theme::control_button(live))
                    .on_press_maybe(on_press),
                tip,
                tooltip::Position::Top,
            )
        };

        let camera = match &conn.webcam {
            LocalVideoState::Idle => control(
                Icon::Video,
                "Start Camera",
                false,
                Some(Message::StartWebcam),
            ),
            LocalVideoState::Starting => control(Icon::Video, "Starting Camera…", false, None),
            LocalVideoState::Live { .. } => {
                control(Icon::Video, "Stop Camera", true, Some(Message::StopWebcam))
            }
        };
        let share = match &conn.screen_share {
            LocalVideoState::Idle => control(
                Icon::ScreenShare,
                "Share Screen",
                false,
                Some(Message::OpenShareDialog { new_source: false }),
            ),
            LocalVideoState::Starting => control(Icon::ScreenShare, "Starting…", false, None),
            LocalVideoState::Live { .. } => control(
                Icon::ScreenShare,
                "Stop Sharing",
                true,
                Some(Message::StopScreenShare),
            ),
        };
        // Sharing again reuses the remembered source without the picker, so offer a way back to it.
        let change_source = (self.screen_source_remembered
            && matches!(conn.screen_share, LocalVideoState::Idle))
        .then(|| {
            control(
                Icon::MonitorCog,
                "Change Source",
                false,
                Some(Message::OpenShareDialog { new_source: true }),
            )
        });

        container(row![camera, share].push(change_source).spacing(10))
            .padding(10)
            .style(theme::control_bar_style)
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

    /// What we and others stream in the voice channel, and a tile per watched stream; `None`
    /// while no one streams.
    fn view_streams<'a>(&'a self, conn: &'a ConnectedServerState) -> Option<Element<'a, Message>> {
        let video_stage = self.view_video_stage_section(conn);
        let sharing = |state: &LocalVideoState| matches!(state, LocalVideoState::Live { .. });
        if conn.video_streams.is_empty()
            && video_stage.is_none()
            && !sharing(&conn.screen_share)
            && !sharing(&conn.webcam)
        {
            return None;
        }

        let mut col = Column::new()
            .spacing(8)
            .push(text("Streams").size(16).color(theme::TEXT_PRIMARY));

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

        Some(col.push(video_stage).into())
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
