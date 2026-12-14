//! Voice stage: header bar, participant tiles, stream directory, video stage mount and the
//! floating call controls.

use entmoot_proto::wire::{VideoCodec, VideoStreamKind, VoiceParticipant};
use iced::widget::text::Wrapping;
use iced::widget::{
    Row, Space, button, column, container, mouse_area, responsive, row, scrollable, slider, stack,
    text, tooltip,
};
use iced::{Alignment, Color, Element, Length, Padding, Size};

use super::avatar;
use super::icons::{self, Icon};
use crate::{ConnectedServerState, EntmootApp, LocalVideoState, MenuPlace, Message, theme};

/// Narrowest a participant tile gets; participants who don't fit at this width scroll.
const MIN_TILE_WIDTH: f32 = 240.0;
/// Widest a participant tile gets, when few participants share a large stage.
const MAX_TILE_WIDTH: f32 = 360.0;
/// A participant tile's height for its width, without audio information.
const TILE_ASPECT: f32 = 0.85;
/// A participant's avatar size for their tile's width.
const TILE_AVATAR_RATIO: f32 = 0.45;
/// Extra tile height for the per-track audio information lines (codec/bitrate and jitter).
const TILE_STATS_HEIGHT: f32 = 64.0;
/// Space between participant tiles, across and down.
const TILE_SPACING: f32 = 16.0;
/// Padding around the stage's content.
const STAGE_PADDING: f32 = 24.0;
/// Room kept free under the stage's content for the floating call controls.
const CONTROLS_CLEARANCE: f32 = 88.0;
/// Vertical space reserved at the bottom of a stage stream tile for its action button row.
const STREAM_CTA_HEIGHT: f32 = 32.0;

/// What kind of screen share a dedicated voice-stage tile represents, determining its CTA(s).
#[derive(Debug, Clone, PartialEq, Eq)]
enum StageStreamKind {
    RemoteUnwatched { track_id: u32 },
    RemotePoppedOut,
    OwnHidden { track_id: u32 },
    OwnPoppedOut,
    OwnFallback,
}

/// View model for one dedicated screen-share tile rendered on the voice stage grid.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StageScreenShare {
    label: String,
    kind: StageStreamKind,
}

impl EntmootApp {
    /// The voice channel we are in: its header bar, then `banners`, then the participants (and
    /// streams), with the call controls floating at the bottom.
    pub(super) fn view_voice_stage<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        banners: Element<'a, Message>,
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

        let tiles = self.collect_video_tiles(conn);
        let tile_count = tiles.len();
        let focused = tile_count > 0 && self.popout_window.is_none();

        let device_warning = match (
            self.telemetry.capture_reconnecting,
            self.telemetry.playback_reconnecting,
        ) {
            (true, true) => Some("Microphone and speakers disconnected, reconnecting…"),
            (true, false) => Some("Microphone disconnected, reconnecting…"),
            (false, true) => Some("Speakers disconnected, reconnecting…"),
            (false, false) => None,
        };
        let audio_hud = self.view_audio_hud(conn, focused);
        let notices = (device_warning.is_some() || audio_hud.is_some()).then(|| {
            column![]
                .push(device_warning.map(|w| text(w).size(13).color(theme::WARN_AMBER)))
                .push(audio_hud)
                .spacing(8)
                .padding(Padding {
                    top: 10.0,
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

        let body: Element<'a, Message> = if focused {
            // Watching: the video takes the stage, the participants shrink to a strip above the
            // call controls.
            let switcher = self.view_stream_switcher(conn, tile_count);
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
            // Stage grid: participants alongside any active screen shares, as large as the stage
            // allows, centered when they fit, else scrolling.
            let stage_streams = self.stage_screen_shares(conn);
            let grid_tiles = in_call + stage_streams.len();
            let stage_grid = responsive(move |size| {
                let area = Size::new(
                    size.width - 2.0 * STAGE_PADDING,
                    size.height - 2.0 * STAGE_PADDING - CONTROLS_CLEARANCE,
                );
                let tile_width = fit_tile_width(area, grid_tiles, self.tile_stats_height());
                let per_row = ((area.width + TILE_SPACING) / (tile_width + TILE_SPACING))
                    .floor()
                    .max(1.0) as usize;
                let rows = grid_tiles.div_ceil(per_row);
                let grid_height = rows as f32 * self.tile_height(tile_width)
                    + rows.saturating_sub(1) as f32 * TILE_SPACING;
                if grid_height <= area.height {
                    container(self.view_stage_tiles(conn, &stage_streams, tile_width))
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
                            container(self.view_stage_tiles(conn, &stage_streams, tile_width))
                                .center_x(Length::Fill),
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
                .push(stage_grid)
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

    /// Height of every participant tile `width` wide: taller while they show audio information.
    fn tile_height(&self, width: f32) -> f32 {
        width * TILE_ASPECT + self.tile_stats_height()
    }

    /// Height added to every participant tile for audio information, while it shows.
    fn tile_stats_height(&self) -> f32 {
        if self.show_audio_info {
            TILE_STATS_HEIGHT
        } else {
            0.0
        }
    }

    /// Collects the active screen shares to render as dedicated tiles on the voice stage grid
    /// when not watching in focused view.
    fn stage_screen_shares(&self, conn: &ConnectedServerState) -> Vec<StageScreenShare> {
        let is_watched = |track_id: u32| conn.watched_streams.iter().any(|(id, _)| *id == track_id);
        let mut out = Vec::new();
        let mut seen_tracks = Vec::new();

        for info in conn
            .video_streams
            .iter()
            .filter(|s| s.kind() == VideoStreamKind::VideoStreamScreen)
        {
            seen_tracks.push(info.video_track_id);
            if info.owner_user_id == conn.self_user.id {
                let kind = if conn.local_video_hidden(info.video_track_id) == Some(true) {
                    StageStreamKind::OwnHidden {
                        track_id: info.video_track_id,
                    }
                } else if self.popout_window.is_some() {
                    StageStreamKind::OwnPoppedOut
                } else {
                    StageStreamKind::OwnFallback
                };
                out.push(StageScreenShare {
                    label: "Your Screen".to_string(),
                    kind,
                });
            } else {
                let kind = if is_watched(info.video_track_id) {
                    StageStreamKind::RemotePoppedOut
                } else {
                    StageStreamKind::RemoteUnwatched {
                        track_id: info.video_track_id,
                    }
                };
                out.push(StageScreenShare {
                    label: format!("{} · Screen", info.owner_display_name),
                    kind,
                });
            }
        }

        // Defensively include a live local screen share even before `VideoStreamsUpdated` echoes it.
        if let LocalVideoState::Live { info, hidden, .. } = &conn.screen_share
            && !seen_tracks.contains(&info.video_track_id)
        {
            let kind = if *hidden {
                StageStreamKind::OwnHidden {
                    track_id: info.video_track_id,
                }
            } else if self.popout_window.is_some() {
                StageStreamKind::OwnPoppedOut
            } else {
                StageStreamKind::OwnFallback
            };
            out.push(StageScreenShare {
                label: "Your Screen".to_string(),
                kind,
            });
        }

        out
    }

    /// A tile `tile_width` wide per participant of our voice channel followed by dedicated tiles
    /// for active screen shares, in rows centered on the stage.
    fn view_stage_tiles<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        stage_streams: &[StageScreenShare],
        tile_width: f32,
    ) -> Element<'a, Message> {
        let participants = conn
            .voice_participants
            .iter()
            .map(|p| self.view_participant_tile(conn, p, tile_width));
        let streams = stage_streams
            .iter()
            .map(|s| self.view_stream_tile(s, tile_width));
        Row::with_children(participants.chain(streams))
            .spacing(TILE_SPACING)
            .wrap()
            .vertical_spacing(TILE_SPACING)
            .align_x(Alignment::Center)
            .into()
    }

    /// Dedicated stage tile for an active screen share, matching participant tile dimensions with
    /// a high-contrast `LIVE` pill, dark inner preview area, label, and watch/preview/stop CTA(s).
    fn view_stream_tile<'a>(
        &'a self,
        stream: &StageScreenShare,
        tile_width: f32,
    ) -> Element<'a, Message> {
        let icon_size = (tile_width * 0.14).clamp(32.0, 44.0).round();
        let preview_well = stack![
            container(icons::icon(Icon::ScreenShare, icon_size, theme::ICON))
                .center(Length::Fill)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::stream_preview_well_style),
            container(super::live_pill(10.0, [3, 8]))
                .width(Length::Fill)
                .height(Length::Fill)
                .align_x(Alignment::End)
                .align_y(Alignment::Start)
                .padding(8),
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        let label = container(
            text(stream.label.clone())
                .size(15)
                .color(theme::TEXT_PRIMARY)
                .wrapping(Wrapping::None),
        )
        .max_width(tile_width - 24.0)
        .clip(true);

        let primary_cta = |icon: Icon, text_label: &'a str, pad: [u16; 2], msg: Message| {
            button(
                row![
                    icons::icon(icon, 14.0, theme::TEXT_PRIMARY),
                    text(text_label).size(13).color(theme::TEXT_PRIMARY),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            )
            .padding(pad)
            .style(theme::primary_button(false))
            .on_press(msg)
        };

        let (card_action, cta_row): (Option<Message>, Element<'a, Message>) = match stream.kind {
            StageStreamKind::RemoteUnwatched { track_id } => (
                Some(Message::WatchStream(track_id)),
                primary_cta(
                    Icon::Eye,
                    "Watch Stream",
                    [6, 14],
                    Message::WatchStream(track_id),
                )
                .into(),
            ),
            StageStreamKind::RemotePoppedOut => (
                Some(Message::FocusPopoutWindow),
                primary_cta(
                    Icon::PictureInPicture2,
                    "Focus Popout",
                    [6, 14],
                    Message::FocusPopoutWindow,
                )
                .into(),
            ),
            StageStreamKind::OwnHidden { track_id } => {
                let show_preview = Message::SetOwnStreamHidden {
                    track_id,
                    hidden: false,
                };
                let stop_btn = button(text("Stop Sharing").size(13))
                    .padding([6, 12])
                    .style(theme::soft_danger_button)
                    .on_press(Message::StopScreenShare);
                (
                    Some(show_preview.clone()),
                    row![
                        primary_cta(Icon::Eye, "Preview", [6, 12], show_preview),
                        stop_btn,
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .into(),
                )
            }
            StageStreamKind::OwnPoppedOut => {
                let stop_btn = button(text("Stop Sharing").size(13))
                    .padding([6, 12])
                    .style(theme::soft_danger_button)
                    .on_press(Message::StopScreenShare);
                (
                    Some(Message::FocusPopoutWindow),
                    row![
                        primary_cta(
                            Icon::PictureInPicture2,
                            "Focus",
                            [6, 12],
                            Message::FocusPopoutWindow,
                        ),
                        stop_btn,
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center)
                    .into(),
                )
            }
            StageStreamKind::OwnFallback => (
                Some(Message::StopScreenShare),
                button(text("Stop Sharing").size(13))
                    .padding([6, 14])
                    .style(theme::soft_danger_button)
                    .on_press(Message::StopScreenShare)
                    .into(),
            ),
        };

        let tile_button = button(
            column![preview_well, label, Space::new().height(STREAM_CTA_HEIGHT)]
                .spacing(10)
                .align_x(Alignment::Center)
                .padding(12)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .padding(0)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::stream_tile_button)
        .on_press_maybe(card_action);

        let cta_layer = container(cta_row)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::End)
            .padding(Padding {
                top: 0.0,
                right: 12.0,
                bottom: 12.0,
                left: 12.0,
            });

        stack![tile_button, cta_layer]
            .width(tile_width)
            .height(self.tile_height(tile_width))
            .into()
    }

    /// `p`'s tile, `tile_width` wide: their avatar (ringed green while speaking), name and mute
    /// state, a clickable `LIVE` badge when they are sharing a stream, and (on hover) how loud
    /// we hear them.
    fn view_participant_tile<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        p: &'a VoiceParticipant,
        tile_width: f32,
    ) -> Element<'a, Message> {
        let is_self = p.user_id == conn.self_user.id;
        let speaking = self.is_participant_speaking(p, is_self);

        let mut name_row = row![
            container(
                text(&p.display_name)
                    .size(16)
                    .color(theme::TEXT_PRIMARY)
                    .wrapping(Wrapping::None),
            )
            .max_width(tile_width - 80.0)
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

        // Keep avatar + name at the exact same vertical position on every card.
        let identity = container(
            column![
                avatar::with_speaking_ring(
                    avatar::member_avatar(
                        conn,
                        &p.user_id,
                        &p.display_name,
                        (tile_width * TILE_AVATAR_RATIO).round(),
                    ),
                    speaking,
                ),
                column![name_row, subtitle]
                    .spacing(2)
                    .align_x(Alignment::Center),
            ]
            .spacing(10)
            .align_x(Alignment::Center),
        )
        .center_x(Length::Fill)
        .center_y(Length::Fill)
        .padding(Padding {
            top: 0.0,
            right: 14.0,
            // Keeps the name above the volume slider shown on hover (and the audio lines).
            bottom: if self.show_audio_info { 58.0 } else { 26.0 },
            left: 14.0,
        });

        let mut layers = stack![identity].width(Length::Fill).height(Length::Fill);

        if let Some((tip, on_press)) = self.participant_live_action(conn, p, is_self) {
            let live_badge = container(super::with_tooltip(
                button(text("LIVE").size(10).font(super::BOLD).color(Color::WHITE))
                    .padding([3, 8])
                    .style(theme::live_badge_button)
                    .on_press(on_press),
                tip,
                tooltip::Position::Top,
            ))
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(Alignment::End)
            .align_y(Alignment::Start)
            .padding(10);
            layers = layers.push(live_badge);
        }

        if !is_self {
            let track_id = p.voice_track_id;
            let vol = self.track_volumes.get(&track_id).copied().unwrap_or(1.0);
            let muted = self.track_mutes.get(&track_id).copied().unwrap_or(false);
            let show_volume = self.hovered_participant == Some(track_id)
                || self.dragging_volume_track == Some(track_id);
            let card_stats = self.view_remote_track_card_stats(track_id);

            let mut footer = column![].spacing(4).align_x(Alignment::Center);
            if show_volume {
                let (mute_icon, mute_color, mute_tip) = if muted {
                    (Icon::VolumeX, theme::DANGER_RED, "Unmute for Me")
                } else {
                    (Icon::Volume2, theme::ICON, "Mute for Me")
                };
                footer = footer.push(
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
                        .step(0.05_f32)
                        .style(theme::slider_style)
                        .on_release(Message::TrackVolumeReleased(track_id)),
                        text(format!("{}%", (vol * 100.0).round() as u32))
                            .size(11)
                            .color(theme::TEXT_MUTED)
                            .width(32),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                );
            } else if muted {
                footer = footer.push(
                    row![
                        icons::icon(Icon::VolumeX, 13.0, theme::DANGER_RED),
                        text("Muted for you").size(11).color(theme::TEXT_MUTED),
                    ]
                    .spacing(5)
                    .align_y(Alignment::Center),
                );
            }
            if let Some(stats) = card_stats {
                footer = footer.push(stats);
            }

            if show_volume || muted || self.show_audio_info {
                layers = layers.push(
                    container(footer)
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .align_x(Alignment::Center)
                        .align_y(Alignment::End)
                        .padding(Padding {
                            top: 0.0,
                            right: 12.0,
                            bottom: 10.0,
                            left: 12.0,
                        }),
                );
            }
        } else if let Some(local_stats) = self.view_local_track_card_stats() {
            layers = layers.push(
                container(local_stats)
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_x(Alignment::Center)
                    .align_y(Alignment::End)
                    .padding(Padding {
                        top: 0.0,
                        right: 12.0,
                        bottom: 10.0,
                        left: 12.0,
                    }),
            );
        }

        let card = container(layers)
            .width(tile_width)
            .height(self.tile_height(tile_width))
            .style(theme::participant_card_style(speaking));

        let card: Element<'a, Message> = if is_self {
            card.into()
        } else {
            let track_id = p.voice_track_id;
            mouse_area(card)
                .on_enter(Message::ParticipantCardEntered(track_id))
                .on_exit(Message::ParticipantCardExited(track_id))
                .into()
        };
        self.participant_context(conn, card, &p.user_id, MenuPlace::Stage)
    }

    /// Tooltip and click action for a streaming participant's `LIVE` badge, or `None` if `p` is
    /// not sharing a non-screen stream (e.g. webcam) we can open or focus. Screen shares render as
    /// dedicated stage tiles instead of duplicating a `LIVE` badge on the participant's avatar tile.
    fn participant_live_action(
        &self,
        conn: &ConnectedServerState,
        p: &VoiceParticipant,
        is_self: bool,
    ) -> Option<(&'static str, Message)> {
        let owned = conn
            .video_streams
            .iter()
            .filter(|s| {
                s.owner_user_id == p.user_id && s.kind() != VideoStreamKind::VideoStreamScreen
            })
            .collect::<Vec<_>>();
        if owned.is_empty() {
            return None;
        }

        if is_self {
            if let Some(hidden) = owned
                .iter()
                .find(|s| conn.local_video_hidden(s.video_track_id) == Some(true))
            {
                return Some((
                    "Show Preview",
                    Message::SetOwnStreamHidden {
                        track_id: hidden.video_track_id,
                        hidden: false,
                    },
                ));
            }
            return self
                .popout_window
                .map(|_| ("Focus Popout", Message::FocusPopoutWindow));
        }

        let is_watched = |track_id: u32| conn.watched_streams.iter().any(|(id, _)| *id == track_id);
        if let Some(unwatched) = owned.iter().find(|s| !is_watched(s.video_track_id)) {
            return Some((
                "Watch Camera",
                Message::WatchStream(unwatched.video_track_id),
            ));
        }
        self.popout_window
            .map(|_| ("Focus Popout", Message::FocusPopoutWindow))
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

        let soundboard = control(
            Icon::AudioLines,
            "Soundboard",
            conn.soundboard_open,
            Some(Message::ShowSoundboard(!conn.soundboard_open)),
        );

        container(
            row![camera, share, soundboard]
                .push(change_source)
                .spacing(10),
        )
        .padding(10)
        .style(theme::control_bar_style)
        .into()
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
            let live_dot = if !active && conn.local_video_hidden(track_id) == Some(true) {
                Color {
                    a: 0.45,
                    ..theme::DANGER_RED
                }
            } else {
                theme::DANGER_RED
            };
            chips = chips.push(super::with_tooltip(
                button(
                    row![
                        container(Space::new().width(6).height(6))
                            .style(theme::status_dot_style(live_dot)),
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
            let chip = container(chip)
                .padding(Padding {
                    top: 3.0,
                    right: 12.0,
                    bottom: 3.0,
                    left: 3.0,
                })
                .style(theme::participant_chip_style(speaking));
            self.participant_context(conn, chip, &p.user_id, MenuPlace::Stage)
        });
        Row::with_children(chips)
            .spacing(8)
            .wrap()
            .vertical_spacing(8)
            .align_x(Alignment::Center)
            .into()
    }
}

/// The widest participant tile, in whole pixels from [`MIN_TILE_WIDTH`] to [`MAX_TILE_WIDTH`],
/// at which `count` tiles (each `extra_height` taller than [`TILE_ASPECT`] makes it) fit in
/// `area` in rows. At the narrowest they may not fit, and the stage scrolls.
fn fit_tile_width(area: Size, count: usize, extra_height: f32) -> f32 {
    let count = count.max(1);
    (1..=count)
        .map(|per_row| {
            let rows = count.div_ceil(per_row) as f32;
            let per_row = per_row as f32;
            let by_width = (area.width - (per_row - 1.0) * TILE_SPACING) / per_row;
            let row_height = (area.height - (rows - 1.0) * TILE_SPACING) / rows;
            by_width.min((row_height - extra_height) / TILE_ASPECT)
        })
        .fold(0.0, f32::max)
        .clamp(MIN_TILE_WIDTH, MAX_TILE_WIDTH)
        .floor()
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
    use entmoot_client_core::{JitterStats, RemoteTrackTelemetry, TrackActivity};
    use iced::Size;

    use super::{MAX_TILE_WIDTH, MIN_TILE_WIDTH, TILE_ASPECT, TILE_SPACING, fit_tile_width};
    use crate::Message;

    #[test]
    fn participant_tiles_grow_to_fill_the_stage() {
        // A few people on a large stage get the largest tiles.
        let large = Size::new(2000.0, 1200.0);
        assert_eq!(fit_tile_width(large, 2, 0.0), MAX_TILE_WIDTH);
        // A wide, low stage puts three in a row, as wide as fits: (1000 - 2 * 16) / 3.
        assert_eq!(fit_tile_width(Size::new(1000.0, 400.0), 3, 0.0), 322.0);
        // A short stage sets it by height, audio information included.
        let short = Size::new(2000.0, 300.0);
        assert_eq!(
            fit_tile_width(short, 2, 44.0),
            ((300.0 - 44.0) / TILE_ASPECT).floor()
        );
        // Too many to fit get the smallest tiles (and scroll).
        assert_eq!(
            fit_tile_width(Size::new(800.0, 400.0), 30, 0.0),
            MIN_TILE_WIDTH
        );
        // The width found fits its rows.
        let width = fit_tile_width(Size::new(1000.0, 700.0), 5, 0.0);
        let per_row = ((1000.0 + TILE_SPACING) / (width + TILE_SPACING)).floor() as usize;
        let rows = 5_usize.div_ceil(per_row) as f32;
        assert!(rows * width * TILE_ASPECT + (rows - 1.0) * TILE_SPACING <= 700.0);
    }

    #[test]
    fn audio_hud_renders_cleanly_in_stage_grid_and_focused_stream_views() {
        use std::time::Duration;

        use crate::tests::{connected_app, watching};
        use entmoot_client_core::{AudioTrackCodecInfo, ClientUpdate, OpusBandwidth, OpusMode};
        use entmoot_proto::media::AudioCodecId;
        use entmoot_proto::wire::{VideoStreamInfo, VideoStreamKind, VoiceParticipant};

        let mut app = connected_app();
        let self_id = app.connected.as_ref().unwrap().self_user.id.clone();
        let remote = VoiceParticipant {
            user_id: "laptop".into(),
            display_name: "Laptop".into(),
            voice_track_id: 5,
            ..VoiceParticipant::default()
        };
        let me = VoiceParticipant {
            user_id: self_id,
            display_name: "Me".into(),
            voice_track_id: 1,
            ..VoiceParticipant::default()
        };
        let stream = VideoStreamInfo {
            video_track_id: 11,
            audio_track_id: 12,
            owner_user_id: "laptop".into(),
            owner_display_name: "Laptop".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };
        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: vec![me, remote],
            active_streams: vec![stream],
            active_speakers: Vec::new(),
            bitrate_kbps: 192,
        })));

        app.telemetry.packets_sent = 382;
        app.telemetry.packets_received = 17;
        app.telemetry.path.rtt = Duration::from_millis(120);
        app.telemetry.local_codec = Some(AudioTrackCodecInfo {
            codec: AudioCodecId::Opus,
            bandwidth: OpusBandwidth::Fullband,
            channels: 2,
            frame_duration_us: 10_000,
            opus_mode: Some(OpusMode::Celt),
            target_bitrate_kbps: Some(192),
            inband_fec: Some(true),
            dtx: Some(true),
        });
        app.telemetry.remote_tracks.insert(
            5,
            RemoteTrackTelemetry {
                activity: TrackActivity::default(),
                jitter: JitterStats {
                    current_depth_frames: 0,
                    target_depth_frames: 2,
                    packets_concealed: 265,
                    packets_late: 147,
                    ..JitterStats::default()
                },
                codec: Some(AudioTrackCodecInfo {
                    codec: AudioCodecId::Opus,
                    bandwidth: OpusBandwidth::Fullband,
                    channels: 2,
                    frame_duration_us: 10_000,
                    opus_mode: Some(OpusMode::Celt),
                    target_bitrate_kbps: None,
                    inband_fec: None,
                    dtx: Some(true),
                }),
            },
        );

        // Stage grid with HUD hidden and then shown.
        assert_eq!(app.tile_stats_height(), 0.0);
        let _ = app.view(app.main_window);

        let _ = app.update(Message::ToggleAudioInfo);
        assert!(app.tile_stats_height() > 0.0);
        let _ = app.view(app.main_window);

        // Focused stream view renders the two-row HUD with per-track diagnostics.
        let _ = app.update(watching(11));
        let _ = app.view(app.main_window);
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

    #[test]
    fn participant_live_badge_ties_streams_to_their_owner() {
        use crate::tests::connected_app;
        use entmoot_client_core::{ClientUpdate, VideoFrameSlot};
        use entmoot_proto::wire::{VideoStreamInfo, VideoStreamKind, VoiceParticipant};

        let mut app = connected_app();
        let self_id = app.connected.as_ref().unwrap().self_user.id.clone();
        let remote = VoiceParticipant {
            user_id: "laptop".into(),
            display_name: "Laptop".into(),
            voice_track_id: 2,
            ..VoiceParticipant::default()
        };
        let me = VoiceParticipant {
            user_id: self_id.clone(),
            display_name: "pontus".into(),
            voice_track_id: 1,
            ..VoiceParticipant::default()
        };
        let cam = VideoStreamInfo {
            video_track_id: 10,
            owner_user_id: "laptop".into(),
            owner_display_name: "Laptop".into(),
            kind: VideoStreamKind::VideoStreamWebcam as i32,
            ..VideoStreamInfo::default()
        };
        let screen = VideoStreamInfo {
            video_track_id: 11,
            owner_user_id: "laptop".into(),
            owner_display_name: "Laptop".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };
        let own_screen = VideoStreamInfo {
            video_track_id: 12,
            owner_user_id: self_id.clone(),
            owner_display_name: "pontus".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };
        let own_cam = VideoStreamInfo {
            video_track_id: 13,
            owner_user_id: self_id,
            owner_display_name: "pontus".into(),
            kind: VideoStreamKind::VideoStreamWebcam as i32,
            ..VideoStreamInfo::default()
        };
        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: vec![remote.clone(), me.clone()],
            active_streams: vec![screen.clone()],
            active_speakers: Vec::new(),
            bitrate_kbps: 192,
        })));

        // Screen shares render as dedicated stage tiles, so the avatar tile shows no duplicate badge.
        let conn = app.connected.as_ref().unwrap();
        assert!(app.participant_live_action(conn, &remote, false).is_none());
        assert!(app.participant_live_action(conn, &me, true).is_none());

        // An unwatched webcam still offers Watch Camera on the participant's avatar tile.
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::VideoStreamsUpdated(vec![cam, screen]),
        )));
        let conn = app.connected.as_ref().unwrap();
        assert!(matches!(
            app.participant_live_action(conn, &remote, false),
            Some(("Watch Camera", Message::WatchStream(10)))
        ));

        // Own hidden screen share is handled by its dedicated stage tile, not the avatar tile.
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::ScreenShareStarted {
                info: own_screen.clone(),
                backend_label: "test".into(),
                preview: VideoFrameSlot::default(),
            },
        )));
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::VideoStreamsUpdated(vec![own_screen]),
        )));
        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 12,
            hidden: true,
        });
        let conn = app.connected.as_ref().unwrap();
        assert!(app.participant_live_action(conn, &me, true).is_none());

        // Own hidden webcam still offers Show Preview on our own avatar tile.
        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::WebcamStarted {
            info: own_cam.clone(),
            backend_label: "test".into(),
            preview: VideoFrameSlot::default(),
        })));
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::VideoStreamsUpdated(vec![own_cam]),
        )));
        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 13,
            hidden: true,
        });
        let conn = app.connected.as_ref().unwrap();
        assert!(matches!(
            app.participant_live_action(conn, &me, true),
            Some((
                "Show Preview",
                Message::SetOwnStreamHidden {
                    track_id: 13,
                    hidden: false
                }
            ))
        ));
    }

    #[test]
    fn stage_screen_shares_create_dedicated_tiles_for_remote_and_own_streams() {
        use super::{StageScreenShare, StageStreamKind};
        use crate::ActiveStage;
        use crate::tests::{connected_app, watching};
        use entmoot_client_core::{ClientUpdate, VideoFrameSlot};
        use entmoot_proto::wire::{VideoStreamInfo, VideoStreamKind, VoiceParticipant};

        let mut app = connected_app();
        let self_id = app.connected.as_ref().unwrap().self_user.id.clone();
        let remote = VoiceParticipant {
            user_id: "laptop".into(),
            display_name: "Laptop".into(),
            voice_track_id: 2,
            screen_sharing: true,
            ..VoiceParticipant::default()
        };
        let me = VoiceParticipant {
            user_id: self_id.clone(),
            display_name: "pontus".into(),
            voice_track_id: 1,
            ..VoiceParticipant::default()
        };
        let cam = VideoStreamInfo {
            video_track_id: 10,
            owner_user_id: "laptop".into(),
            owner_display_name: "Laptop".into(),
            kind: VideoStreamKind::VideoStreamWebcam as i32,
            ..VideoStreamInfo::default()
        };
        let remote_screen = VideoStreamInfo {
            video_track_id: 11,
            owner_user_id: "laptop".into(),
            owner_display_name: "Laptop".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };
        let own_screen = VideoStreamInfo {
            video_track_id: 12,
            owner_user_id: self_id,
            owner_display_name: "pontus".into(),
            kind: VideoStreamKind::VideoStreamScreen as i32,
            ..VideoStreamInfo::default()
        };

        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: vec![remote, me],
            active_streams: vec![cam, remote_screen.clone()],
            active_speakers: Vec::new(),
            bitrate_kbps: 192,
        })));

        // Remote unwatched screen share gets its own tile; webcam does not.
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(
            app.stage_screen_shares(conn),
            vec![StageScreenShare {
                label: "Laptop · Screen".into(),
                kind: StageStreamKind::RemoteUnwatched { track_id: 11 },
            }]
        );
        // Render voice stage grid with 2 participants + 1 stream tile.
        let _ = app.view(app.main_window);

        // Switching to text chat still renders the sidebar with the LIVE badge cleanly.
        app.connected.as_mut().unwrap().active_stage = ActiveStage::TextChat;
        let _ = app.view(app.main_window);
        app.connected.as_mut().unwrap().active_stage = ActiveStage::VoiceStage;

        // Own hidden screen share appears as a "Your Screen" tile alongside the remote one.
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::ScreenShareStarted {
                info: own_screen.clone(),
                backend_label: "test".into(),
                preview: VideoFrameSlot::default(),
            },
        )));
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::VideoStreamsUpdated(vec![remote_screen.clone(), own_screen]),
        )));
        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 12,
            hidden: true,
        });
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(
            app.stage_screen_shares(conn),
            vec![
                StageScreenShare {
                    label: "Laptop · Screen".into(),
                    kind: StageStreamKind::RemoteUnwatched { track_id: 11 },
                },
                StageScreenShare {
                    label: "Your Screen".into(),
                    kind: StageStreamKind::OwnHidden { track_id: 12 },
                },
            ]
        );
        let _ = app.view(app.main_window);

        // Watching the remote screen and popping out transitions both tiles to popout actions.
        let _ = app.update(watching(11));
        let _ = app.update(Message::SetOwnStreamHidden {
            track_id: 12,
            hidden: false,
        });
        let _ = app.update(Message::OpenPopoutWindow);
        let conn = app.connected.as_ref().unwrap();
        assert_eq!(
            app.stage_screen_shares(conn),
            vec![
                StageScreenShare {
                    label: "Laptop · Screen".into(),
                    kind: StageStreamKind::RemotePoppedOut,
                },
                StageScreenShare {
                    label: "Your Screen".into(),
                    kind: StageStreamKind::OwnPoppedOut,
                },
            ]
        );
        let _ = app.view(app.main_window);
    }

    #[test]
    fn participant_hover_and_volume_drag_state_stay_clean() {
        use crate::tests::connected_app;
        use entmoot_client_core::ClientUpdate;
        use entmoot_proto::wire::VoiceParticipant;

        let mut app = connected_app();
        let remote = VoiceParticipant {
            user_id: "laptop".into(),
            display_name: "Laptop".into(),
            voice_track_id: 2,
            ..VoiceParticipant::default()
        };
        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: vec![remote],
            active_streams: Vec::new(),
            active_speakers: Vec::new(),
            bitrate_kbps: 192,
        })));

        // Moving directly from card 2 to card 3 doesn't let a stale exit clear card 3.
        let _ = app.update(Message::ParticipantCardEntered(2));
        assert_eq!(app.hovered_participant, Some(2));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::ParticipantCardEntered(3));
        let _ = app.update(Message::ParticipantCardExited(2));
        assert_eq!(app.hovered_participant, Some(3));

        // Dragging volume keeps controls mounted even after leaving the card, until released.
        let _ = app.update(Message::TrackVolumeChanged {
            track_id: 2,
            volume: 0.75,
        });
        assert_eq!(app.dragging_volume_track, Some(2));
        let _ = app.view(app.main_window);
        let _ = app.update(Message::TrackVolumeReleased(2));
        assert_eq!(app.dragging_volume_track, None);

        // Leaving voice resets hover and drag state.
        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::VoiceLeft)));
        assert_eq!(app.hovered_participant, None);
        assert_eq!(app.dragging_volume_track, None);
    }
}
