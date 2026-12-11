//! Voice stage: header bar, participant tiles, stream directory, video stage mount and the
//! floating call controls.

use crate::stats::{Counter, format_bitrate};
use entmoot_proto::wire::{VideoCodec, VideoStreamKind, VoiceParticipant};
use iced::widget::text::Wrapping;
use iced::widget::{
    Row, Space, button, column, container, responsive, row, scrollable, slider, stack, text,
    tooltip,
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

        // A padded row across the stage, above the video or the participants.
        let band = |content: Element<'a, Message>| {
            container(content).width(Length::Fill).padding(Padding {
                top: 12.0,
                right: STAGE_PADDING,
                bottom: 0.0,
                left: STAGE_PADDING,
            })
        };
        let tiles = self.collect_video_tiles(conn);
        let tile_count = tiles.len();
        let focused = tile_count > 0 && self.popout_window.is_none();
        let switcher = self.view_stream_switcher(conn, if focused { tile_count } else { 0 });

        let body: Element<'a, Message> = if focused {
            // Watching: the video takes the stage, the participants shrink to a strip above the
            // call controls.
            column![]
                .push(notices)
                .push(switcher.map(band))
                .push(
                    container(self.view_video_stage_body(tiles, false))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .padding([12.0, STAGE_PADDING]),
                )
                .push(
                    container(self.view_participant_strip(conn))
                        .center_x(Length::Fill)
                        .padding([0.0, STAGE_PADDING]),
                )
                .push(Space::new().height(CONTROLS_CLEARANCE + 12.0))
                .height(Length::Fill)
                .into()
        } else {
            // Only participants: centered on the stage when they fit, else scrolling.
            let tile_height = self.tile_height();
            let participants = responsive(move |size| {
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
                .push((tile_count > 0).then(|| band(self.view_popout_banner(tile_count))))
                .push(switcher.map(band))
                .push(participants)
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

    /// A chip per stream in the voice channel, to watch or stop watching it (or hide and show our
    /// own stream's preview), when there is a choice to make: several streams, or one that is
    /// hidden or unwatched. With `tile_count` tiles on the stage, the buttons arranging them come
    /// at the end.
    fn view_stream_switcher<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        tile_count: usize,
    ) -> Option<Element<'a, Message>> {
        let is_watched = |track_id: u32| conn.watched_streams.iter().any(|(id, _)| *id == track_id);
        let unwatched = conn.video_streams.iter().any(|s| {
            if let Some(hidden) = conn.local_video_hidden(s.video_track_id) {
                hidden
            } else {
                s.owner_user_id != conn.self_user.id && !is_watched(s.video_track_id)
            }
        });
        let show_chips = conn.video_streams.len() > 1 || unwatched;
        let toggles = self.view_video_layout_toggles(tile_count);
        if !show_chips && toggles.is_none() {
            return None;
        }

        let mut chips = Row::new().spacing(8).align_y(Alignment::Center);
        for info in conn.video_streams.iter().filter(|_| show_chips) {
            let track_id = info.video_track_id;
            let is_self = info.owner_user_id == conn.self_user.id;
            let owner = if is_self {
                "You"
            } else {
                info.owner_display_name.as_str()
            };
            let (icon, tip, active, on_press) =
                if let Some(hidden) = conn.local_video_hidden(track_id) {
                    if hidden {
                        (
                            Icon::EyeOff,
                            "Show Preview",
                            false,
                            Some(Message::SetOwnStreamHidden {
                                track_id,
                                hidden: false,
                            }),
                        )
                    } else {
                        let icon = match info.kind() {
                            VideoStreamKind::VideoStreamScreen => Icon::ScreenShare,
                            VideoStreamKind::VideoStreamWebcam => Icon::Video,
                        };
                        (
                            icon,
                            "Hide Preview",
                            true,
                            Some(Message::SetOwnStreamHidden {
                                track_id,
                                hidden: true,
                            }),
                        )
                    }
                } else if is_self {
                    let icon = match info.kind() {
                        VideoStreamKind::VideoStreamScreen => Icon::ScreenShare,
                        VideoStreamKind::VideoStreamWebcam => Icon::Video,
                    };
                    (icon, "Your stream", true, None)
                } else if is_watched(track_id) {
                    (
                        Icon::Eye,
                        "Stop Watching",
                        true,
                        Some(Message::StopWatchingStream(track_id)),
                    )
                } else {
                    (
                        Icon::Eye,
                        "Watch",
                        false,
                        Some(Message::WatchStream(track_id)),
                    )
                };
            chips = chips.push(super::with_tooltip(
                button(
                    row![
                        icons::icon(
                            icon,
                            14.0,
                            if active {
                                theme::TEXT_PRIMARY
                            } else {
                                theme::ICON
                            }
                        ),
                        text(format!("{owner} · {}", kind_label(info.kind()))).size(12),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([5, 12])
                .style(theme::chip_button(active))
                .on_press_maybe(on_press),
                tip,
                tooltip::Position::Bottom,
            ));
        }

        Some(
            row![container(chips.wrap().vertical_spacing(8)).width(Length::Fill)]
                .push(toggles)
                .spacing(8)
                .align_y(Alignment::Center)
                .into(),
        )
    }

    /// The participants as small chips in a row, for under a watched stream: avatar, name, mute
    /// state, and a button muting each of the others for us.
    fn view_participant_strip<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Element<'a, Message> {
        let chips = conn.voice_participants.iter().map(|p| {
            let is_self = p.user_id == conn.self_user.id;
            let speaking = self.is_participant_speaking(p, is_self);
            let mut chip = row![
                avatar::with_speaking_ring(
                    avatar::member_avatar(conn, &p.user_id, &p.display_name, 24.0),
                    speaking,
                ),
                text(&p.display_name)
                    .size(13)
                    .color(theme::TEXT_PRIMARY)
                    .wrapping(Wrapping::None),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            if p.self_muted {
                chip = chip.push(icons::icon(Icon::MicOff, 14.0, theme::DANGER_RED));
            }
            if p.self_deafened {
                chip = chip.push(icons::icon(Icon::HeadphoneOff, 14.0, theme::DANGER_RED));
            }
            if !is_self {
                let track_id = p.voice_track_id;
                let muted = self.track_mutes.get(&track_id).copied().unwrap_or(false);
                let (icon, color, tip) = if muted {
                    (Icon::VolumeX, theme::DANGER_RED, "Unmute for Me")
                } else {
                    (Icon::Volume2, theme::ICON, "Mute for Me")
                };
                chip = chip.push(super::with_tooltip(
                    button(icons::icon(icon, 14.0, color))
                        .padding(4)
                        .style(theme::icon_button(false))
                        .on_press(Message::ToggleTrackMute(track_id)),
                    tip,
                    tooltip::Position::Top,
                ));
            }
            container(chip)
                .padding(Padding {
                    top: 3.0,
                    right: 12.0,
                    bottom: 3.0,
                    left: 3.0,
                })
                .style(theme::participant_chip_style(speaking))
                .into()
        });
        Row::with_children(chips)
            .spacing(8)
            .wrap()
            .vertical_spacing(8)
            .align_x(Alignment::Center)
            .into()
    }
}

/// `AV1`, `HEVC` or `H.264`.
pub(super) fn codec_label(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::Av1 => "AV1",
        VideoCodec::Hevc => "HEVC",
        VideoCodec::H264 => "H.264",
    }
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

    #[test]
    fn stream_switcher_appears_when_single_own_stream_is_hidden() {
        use crate::tests::connected_app;
        use entmoot_client_core::{ClientUpdate, VideoFrameSlot};
        use entmoot_proto::wire::{VideoStreamInfo, VideoStreamKind};

        let mut app = connected_app();
        let self_id = app.connected.as_ref().unwrap().self_user.id.clone();
        let info = VideoStreamInfo {
            video_track_id: 42,
            owner_user_id: self_id,
            owner_display_name: "Me".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::ScreenShareStarted {
                info: info.clone(),
                backend_label: "test".into(),
                preview: VideoFrameSlot::default(),
            },
        )));
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::VideoStreamsUpdated(vec![info]),
        )));

        let conn = app.connected.as_ref().unwrap();
        assert_eq!(app.collect_video_tiles(conn).len(), 1);
        assert!(
            app.view_stream_switcher(conn, 1).is_none(),
            "a lone visible own stream needs no switcher"
        );

        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 42,
            hidden: true,
        });
        let conn = app.connected.as_ref().unwrap();
        assert!(app.collect_video_tiles(conn).is_empty());
        assert!(
            app.view_stream_switcher(conn, 0).is_some(),
            "hiding the lone own stream shows the switcher so it can be unhidden"
        );
    }
}
