//! Video stage views: watched streams and our own previews sized to their aspect ratio, as one
//! focused tile, a balanced grid or a spotlight with a filmstrip; the popout window; and
//! fullscreen.
//!
//! Each tile keeps its chrome on the video: a format badge (hover it for the stream's stats), on
//! our own streams a viewer count (hover it for who watches), on watched streams we muted a
//! muted icon, and controls that show while the tile is hovered (on watched streams with sound,
//! a mute button and volume slider).

use super::audio_hud::format_audio_codec;
use super::icons::{self, Icon};
use super::stream_stats::{
    MetricSeverity, StatsRow, StatsSection, StatsSpan, TileBadge, dropped_severity,
    frame_gap_severity, is_software_backend, jitter_severity, view_stream_stats_badge,
};
use super::voice::{codec_label, kind_label};
use crate::stats::{Counter, format_bitrate, format_bytes};
use crate::video_stage::{FILMSTRIP_TILE_HEIGHT, FILMSTRIP_TILE_WIDTH, VideoLayout, grid_columns};
use crate::video_tile::VideoTile;
use crate::{ConnectedServerState, EntmootApp, LocalVideoState, Message, theme};
use entmoot_client_core::{VideoFrameSlot, VideoViewerTelemetry};
use entmoot_proto::wire::{VideoStreamInfo, VideoStreamKind};
use iced::widget::{
    Column, Row, Space, button, column, container, hover, mouse_area, responsive, row, scrollable,
    shader, slider, stack, text, tooltip,
};
use iced::{Alignment, Element, Length, Size, mouse, window};

/// Frame shape assumed until a stream's size is known.
const DEFAULT_ASPECT: f32 = 16.0 / 9.0;

/// Origin of a tile rendered on the video stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileSource {
    Remote,
    LocalScreen,
    LocalWebcam,
}

/// View model for one live video tile (watched remote stream or local self-preview).
#[derive(Clone)]
pub(super) struct ActiveVideoTile {
    track_id: u32,
    slot: VideoFrameSlot,
    owner: String,
    kind: VideoStreamKind,
    source: TileSource,
    /// Frame width over height, so the tile is sized without letterbox bars.
    aspect: f32,
    /// The badge in the tile's corner; `None` while stream information is hidden and there is no
    /// status to show.
    badge: Option<TileBadge>,
    /// Display names of who watches it: only for our own streams, once the server has said.
    viewers: Option<Vec<String>>,
    /// The stream's sound, on watched streams that have one.
    audio: Option<StreamAudio>,
    speaking: bool,
}

/// A watched stream's sound, which we can mute or make louder or quieter for ourselves.
#[derive(Debug, Clone, Copy, PartialEq)]
struct StreamAudio {
    /// The audio track paired with the stream's video.
    track_id: u32,
    muted: bool,
    /// Linear playback gain (`0.0..=2.0`).
    volume: f32,
    /// Whether its volume slider is being dragged, so the tile's controls stay shown.
    adjusting: bool,
}

impl ActiveVideoTile {
    fn kind_tag(&self) -> &'static str {
        kind_label(self.kind)
    }
}

/// How a tile is laid out and which controls it offers.
#[derive(Debug, Clone)]
struct TileChrome {
    /// What the Pop Out control sends; `None` in the popout window.
    pop_out: Option<Message>,
    /// Whether the tile offers to take the spotlight (grid tiles).
    spotlight: bool,
    /// Whether the owner's name stays shown rather than only while hovered (with several tiles,
    /// to tell them apart).
    name_always: bool,
    /// Whether this tile's `Stream Stats` popover is currently pinned open.
    stats_pinned: bool,
    /// Left boundary of the video stage in window coordinates, so the `Stream Stats` popover
    /// clamps inside the stage instead of overflowing over the sidebar.
    stage_min_x: f32,
}

impl EntmootApp {
    /// Collects all currently active video tiles (watched remote streams first, then local
    /// live screen share and webcam previews).
    pub(super) fn collect_video_tiles(&self, conn: &ConnectedServerState) -> Vec<ActiveVideoTile> {
        let mut tiles = Vec::with_capacity(conn.watched_streams.len() + 2);

        for (track_id, slot) in &conn.watched_streams {
            let track_id = *track_id;
            let stream_info = conn
                .video_streams
                .iter()
                .find(|s| s.video_track_id == track_id);
            let owner = stream_info
                .map_or("Stream", |s| s.owner_display_name.as_str())
                .to_string();
            let kind = stream_info.map_or(VideoStreamKind::VideoStreamScreen, |s| s.kind());
            let speaking = stream_info
                .and_then(|info| {
                    conn.voice_participants
                        .iter()
                        .find(|p| p.user_id == info.owner_user_id)
                })
                .is_some_and(|p| self.is_participant_speaking(p, p.user_id == conn.self_user.id));
            let telemetry = self.video_telemetry.watching.get(&track_id);
            let (width, height) = match (telemetry, stream_info) {
                (Some(t), _) if t.width > 0 && t.height > 0 => (t.width, t.height),
                (_, Some(info)) => (info.width, info.height),
                _ => (0, 0),
            };

            // Waiting for a keyframe is a status, so it shows even with stream information hidden.
            let badge = match telemetry {
                Some(t) if t.frames_decoded > 0 && !self.show_stream_info => None,
                Some(t) if t.frames_decoded > 0 => {
                    let codec = stream_info.map(|info| codec_label(info.codec()));
                    let target_fps = stream_info.map(|info| info.fps_num).filter(|&fps| fps > 0);
                    let audio_track_id = stream_info
                        .filter(|info| info.audio_track_id != 0)
                        .map(|info| info.audio_track_id);
                    Some(TileBadge {
                        label: format_badge(t.height, stream_info.map(|info| info.fps_num), codec),
                        live: true,
                        sections: self.watch_details(t, codec, target_fps, audio_track_id),
                    })
                }
                _ => Some(TileBadge {
                    label: "Waiting for a keyframe…".to_string(),
                    live: false,
                    sections: Vec::new(),
                }),
            };

            tiles.push(ActiveVideoTile {
                track_id,
                slot: slot.clone(),
                owner,
                kind,
                source: TileSource::Remote,
                aspect: aspect(width, height),
                badge,
                viewers: None,
                audio: self.stream_audio(conn, track_id),
                speaking,
            });
        }

        let self_speaking = !self.self_muted && self.telemetry.local_speaking;
        let self_owner = format!("{} (You)", conn.self_user.display_name);

        for (state, source, kind) in [
            (
                &conn.screen_share,
                TileSource::LocalScreen,
                VideoStreamKind::VideoStreamScreen,
            ),
            (
                &conn.webcam,
                TileSource::LocalWebcam,
                VideoStreamKind::VideoStreamWebcam,
            ),
        ] {
            if let LocalVideoState::Live {
                info,
                backend_label,
                preview,
                hidden: false,
            } = state
            {
                tiles.push(ActiveVideoTile {
                    track_id: info.video_track_id,
                    slot: preview.clone(),
                    owner: self_owner.clone(),
                    kind,
                    source,
                    aspect: aspect(info.width, info.height),
                    badge: self
                        .show_stream_info
                        .then(|| self.publish_badge(source, info, backend_label)),
                    viewers: conn.stream_viewer_names(info.video_track_id),
                    audio: None,
                    speaking: self_speaking,
                });
            }
        }

        tiles
    }

    /// The sound of someone else's stream `track_id`, if it has any, and how loud we hear it.
    fn stream_audio(&self, conn: &ConnectedServerState, track_id: u32) -> Option<StreamAudio> {
        let info = conn
            .video_streams
            .iter()
            .find(|s| s.video_track_id == track_id)?;
        let audio_track_id = info.audio_track_id;
        (audio_track_id != 0 && info.owner_user_id != conn.self_user.id).then(|| StreamAudio {
            track_id: audio_track_id,
            muted: self
                .track_mutes
                .get(&audio_track_id)
                .copied()
                .unwrap_or(false),
            volume: self
                .track_volumes
                .get(&audio_track_id)
                .copied()
                .unwrap_or(1.0),
            adjusting: self.dragging_volume_track == Some(audio_track_id),
        })
    }

    /// The Stream Stats sections of a watched stream (`Format`, `Timing & Health`, and `Audio`),
    /// with monospace values and anomaly highlighting matching the voice debug HUD.
    fn watch_details(
        &self,
        t: &VideoViewerTelemetry,
        codec: Option<&str>,
        target_fps: Option<u32>,
        audio_track_id: Option<u32>,
    ) -> Vec<StatsSection> {
        let [frames, shown, bytes, dropped] = Counter::watching(t.track_id);
        let rate = |counter| {
            self.rates
                .rate(counter)
                .map_or_else(|| "–".to_string(), |r| format!("{r:.0}"))
        };
        let ms =
            |value: Option<f32>| value.map_or_else(|| "–".to_string(), |v| format!("{v:.0} ms"));

        // 1. Format
        let mut format_rows = vec![StatsRow::simple(
            "Resolution",
            format!("{}×{}", t.width, t.height),
        )];
        if let Some(codec) = codec {
            format_rows.push(StatsRow::simple("Codec", codec));
        }
        let decoder_severity = if is_software_backend(&t.backend_label) {
            MetricSeverity::Warn
        } else {
            MetricSeverity::Normal
        };
        format_rows.push(StatsRow::colored(
            "Decoder",
            t.backend_label.clone(),
            decoder_severity,
        ));
        format_rows.push(StatsRow::simple(
            "Bitrate",
            self.rates
                .rate(bytes)
                .map_or_else(|| "–".to_string(), |b| format_bitrate(b * 8.0)),
        ));
        // A keyframe many times the average frame holds up the frames behind it.
        let average = match (self.rates.rate(bytes), self.rates.rate(frames)) {
            (Some(bytes), Some(frames)) if frames > 0.0 => format_bytes(bytes / frames),
            _ => "–".to_string(),
        };
        let largest = match (t.largest_frame_bytes, t.largest_frame_keyframe) {
            (0, _) => "–".to_string(),
            (bytes, true) => format!("{} (keyframe)", format_bytes(f64::from(bytes))),
            (bytes, false) => format_bytes(f64::from(bytes)),
        };
        format_rows.push(StatsRow::simple(
            "Frame size",
            format!("avg {average}, largest {largest}"),
        ));

        // 2. Timing & Health
        let static_idle = self.rates.rate(frames).is_some_and(|fps| fps < 0.5)
            && self.rates.rate(shown).is_some_and(|fps| fps < 0.5);
        let gap_severity =
            frame_gap_severity(t.shown_worst_gap_ms, t.sender_worst_gap_ms, target_fps);
        let frame_gaps_row = if static_idle {
            StatsRow {
                label: "Frame gaps",
                spans: vec![StatsSpan::muted("idle (static)")],
            }
        } else {
            StatsRow {
                label: "Frame gaps",
                spans: vec![
                    StatsSpan::with_severity(
                        format!("worst {}", ms(t.shown_worst_gap_ms)),
                        gap_severity,
                    ),
                    StatsSpan::muted(format!(" (sender {})", ms(t.sender_worst_gap_ms))),
                ],
            }
        };
        let requested_severity = if t.recovery_requests > 0 {
            MetricSeverity::Warn
        } else {
            MetricSeverity::Normal
        };
        let drop_sev = dropped_severity(t.frames_dropped, self.rates.rate(dropped));
        let timing_rows = vec![
            StatsRow::colored(
                "Jitter",
                format!("{:.1} ms", t.jitter_ms),
                jitter_severity(t.jitter_ms),
            ),
            // Delay we add: waiting for the decoder (a backlog), then decoding.
            StatsRow::simple(
                "Frame time",
                format!("queue {:.1} + decode {:.1} ms", t.queue_ms, t.decode_ms),
            ),
            // Frames decoded but replaced before a redraw never reach the screen.
            StatsRow::simple(
                "Frame rate",
                format!("{} fps decoded, {} shown", rate(frames), rate(shown)),
            ),
            // A stall on screen the sender's timestamps don't have came from the network or us.
            frame_gaps_row,
            StatsRow {
                label: "Keyframes",
                spans: vec![
                    StatsSpan::value(format!("{}", t.keyframes_received)),
                    StatsSpan::muted(" ("),
                    StatsSpan::with_severity(
                        format!("{} requested", t.recovery_requests),
                        requested_severity,
                    ),
                    StatsSpan::muted(")"),
                ],
            },
            StatsRow::colored("Dropped", t.frames_dropped.to_string(), drop_sev),
        ];

        let mut sections = vec![
            StatsSection { rows: format_rows },
            StatsSection { rows: timing_rows },
        ];

        // 3. Audio (when paired stream audio is active)
        if let Some(audio) = audio_track_id.and_then(|id| self.remote_audio_summary(id)) {
            sections.push(StatsSection {
                rows: vec![StatsRow::simple("Audio", audio)],
            });
        }

        sections
    }

    /// The badge of our own `source` stream: its format, and the encoder's live stats.
    fn publish_badge(
        &self,
        source: TileSource,
        info: &VideoStreamInfo,
        backend_label: &str,
    ) -> TileBadge {
        let (telemetry, [frames, bytes, captured]) = if source == TileSource::LocalWebcam {
            (
                self.video_telemetry.webcam_publishing.as_ref(),
                [
                    Counter::WebcamFrames,
                    Counter::WebcamBytes,
                    Counter::WebcamCaptured,
                ],
            )
        } else {
            (
                self.video_telemetry.publishing.as_ref(),
                [
                    Counter::PublishFrames,
                    Counter::PublishBytes,
                    Counter::PublishCaptured,
                ],
            )
        };
        let codec = codec_label(info.codec());
        let chroma = if info.chroma_444 { " 4:4:4" } else { "" };
        let encoder_severity = if is_software_backend(backend_label) {
            MetricSeverity::Warn
        } else {
            MetricSeverity::Normal
        };
        let mut format_rows = vec![
            StatsRow::simple(
                "Resolution",
                format!("{}×{} at {} fps", info.width, info.height, info.fps_num),
            ),
            StatsRow::simple("Codec", format!("{codec}{chroma}")),
            StatsRow::colored("Encoder", backend_label.to_string(), encoder_severity),
        ];
        let mut timing_rows = Vec::new();
        let mut audio_rows = Vec::new();
        if let Some(p) = telemetry {
            let sent = self
                .rates
                .rate(bytes)
                .map_or_else(|| "–".to_string(), |b| format_bitrate(b * 8.0));
            format_rows.push(StatsRow::simple(
                "Bitrate",
                format!(
                    "{sent} of {}",
                    format_bitrate(f64::from(p.bitrate_kbps) * 1000.0)
                ),
            ));

            let rate = |counter| {
                self.rates
                    .rate(counter)
                    .map_or_else(|| "–".to_string(), |fps| format!("{fps:.0}"))
            };
            timing_rows.push(StatsRow::simple(
                "Frame rate",
                format!(
                    "{} of {} fps ({} captured)",
                    rate(frames),
                    p.target_fps,
                    rate(captured)
                ),
            ));
            // Where each frame's time goes; together they must fit in 1/target_fps.
            let upload = if p.upload_ms > 0.0 {
                format!(" + upload {:.1}", p.upload_ms)
            } else {
                String::new()
            };
            timing_rows.push(StatsRow::simple(
                "Frame time",
                format!(
                    "convert {:.1}{upload} + encode {:.1} ms",
                    p.convert_ms, p.encode_ms
                ),
            ));
            if let Some(audio_codec) = p.audio_codec {
                let audio_sent = self
                    .rates
                    .rate(Counter::PublishAudioBytes)
                    .map_or_else(|| "–".to_string(), |b| format_bitrate(b * 8.0));
                let audio_rate = match audio_codec.target_bitrate_kbps {
                    Some(target) => format!(
                        "{audio_sent} of {}",
                        format_bitrate(f64::from(target) * 1_000.0)
                    ),
                    None => audio_sent,
                };
                audio_rows.push(StatsRow::simple(
                    "Audio",
                    format!("{}  •  {audio_rate}", format_audio_codec(&audio_codec)),
                ));
            }
        }
        let mut sections = vec![StatsSection { rows: format_rows }];
        if !timing_rows.is_empty() {
            sections.push(StatsSection { rows: timing_rows });
        }
        if !audio_rows.is_empty() {
            sections.push(StatsSection { rows: audio_rows });
        }
        TileBadge {
            label: format_badge(info.height, Some(info.fps_num), Some(codec)),
            live: true,
            sections,
        }
    }

    /// Says that the video stage is in the popout window, with buttons focusing and docking it.
    pub(super) fn view_popout_banner<'a>(&self, tile_count: usize) -> Element<'a, Message> {
        let noun = if tile_count == 1 { "stream" } else { "streams" };
        container(
            row![
                text(format!(
                    "Video is open in a popout window ({tile_count} {noun})."
                ))
                .size(13)
                .color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                button(text("Focus").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::FocusPopoutWindow),
                button(text("Return to Window").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, true))
                    .on_press(Message::ClosePopoutWindow),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        )
        .padding([10, 14])
        .width(Length::Fill)
        .style(theme::card_style)
        .into()
    }

    /// Full-bleed video stage rendered inside the separate popout window.
    pub(super) fn view_popout_window(&self) -> Element<'_, Message> {
        let Some(conn) = self.voice_server() else {
            return container(
                text("Not connected to a voice channel.")
                    .size(14)
                    .color(theme::TEXT_MUTED),
            )
            .center(Length::Fill)
            .style(theme::stage_style)
            .into();
        };

        let ch_name = conn
            .active_voice_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id))
            .map_or("Voice", |c| c.name.as_str());

        let tiles = self.collect_video_tiles(conn);
        let toolbar = row![
            text(ch_name).size(13).color(theme::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
        ]
        .push(self.view_video_layout_toggles(tiles.len()))
        .push(
            button(text("On Top").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, self.popout_on_top))
                .on_press(Message::TogglePopoutOnTop),
        )
        .push(
            button(text("Return").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::ClosePopoutWindow),
        )
        .spacing(6)
        .align_y(Alignment::Center);

        let content: Element<'_, Message> = if tiles.is_empty() {
            container(
                text("No active video streams.")
                    .size(14)
                    .color(theme::TEXT_MUTED),
            )
            .center(Length::Fill)
            .into()
        } else {
            self.view_video_stage_body(tiles, true)
        };

        container(
            column![toolbar, content]
                .spacing(8)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .padding(10)
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::stage_style)
        .into()
    }

    /// Buttons switching between Grid and Spotlight (and showing the filmstrip), when there is
    /// more than one tile to arrange.
    pub(super) fn view_video_layout_toggles<'a>(
        &self,
        tile_count: usize,
    ) -> Option<Element<'a, Message>> {
        if tile_count < 2 {
            return None;
        }
        let layout = self.video_stage.layout;
        let toggle = |icon: Icon, tip: &'a str, active: bool, on_press: Message| {
            super::with_tooltip(
                button(icons::icon(
                    icon,
                    16.0,
                    if active {
                        theme::TEXT_PRIMARY
                    } else {
                        theme::ICON
                    },
                ))
                .padding(6)
                .style(theme::icon_button(active))
                .on_press(on_press),
                tip,
                tooltip::Position::Bottom,
            )
        };
        let mut toggles = row![
            toggle(
                Icon::LayoutGrid,
                "Grid",
                layout == VideoLayout::Grid,
                Message::SetVideoLayout(VideoLayout::Grid),
            ),
            toggle(
                Icon::LayoutPanelTop,
                "Spotlight",
                layout == VideoLayout::Spotlight,
                Message::SetVideoLayout(VideoLayout::Spotlight),
            ),
        ]
        .spacing(2);
        if layout == VideoLayout::Spotlight {
            toggles = toggles.push(toggle(
                Icon::GalleryHorizontal,
                "Filmstrip",
                self.video_stage.show_filmstrip,
                Message::ToggleFilmstrip,
            ));
        }
        Some(toggles.into())
    }

    /// `tiles` filling the space they are given: one tile alone, else in Grid or Spotlight +
    /// Filmstrip layout.
    pub(super) fn view_video_stage_body<'a>(
        &'a self,
        tiles: Vec<ActiveVideoTile>,
        in_popout: bool,
    ) -> Element<'a, Message> {
        let stage_min_x = if in_popout {
            0.0
        } else {
            super::RAIL_WIDTH + super::SIDEBAR_WIDTH
        };
        if let [tile] = tiles.as_slice() {
            // A lone stream pops out the whole stage; there is nothing to spotlight.
            let chrome = TileChrome {
                pop_out: (!in_popout).then_some(Message::OpenPopoutWindow),
                spotlight: false,
                name_always: false,
                stats_pinned: self.video_stage.pinned_stats_track == Some(tile.track_id),
                stage_min_x,
            };
            return self.view_fitted_tile(tile.clone(), chrome);
        }

        match self.video_stage.layout {
            VideoLayout::Grid => self.view_video_grid(&tiles, in_popout, stage_min_x),
            VideoLayout::Spotlight => self.view_video_spotlight(&tiles, in_popout, stage_min_x),
        }
    }

    /// Balanced multi-column grid; incomplete final rows are centered at exact column width.
    fn view_video_grid<'a>(
        &'a self,
        tiles: &[ActiveVideoTile],
        in_popout: bool,
        stage_min_x: f32,
    ) -> Element<'a, Message> {
        let cols = grid_columns(tiles.len());
        let mut rows = Column::new()
            .spacing(10)
            .width(Length::Fill)
            .height(Length::Fill);

        for chunk in tiles.chunks(cols) {
            let mut row_el = Row::new()
                .spacing(10)
                .width(Length::Fill)
                .height(Length::FillPortion(1));
            let missing = cols - chunk.len();
            if missing > 0 {
                row_el = row_el.push(Space::new().width(Length::FillPortion(missing as u16)));
            }
            for tile in chunk {
                let chrome = TileChrome {
                    pop_out: (!in_popout).then_some(Message::PopOutStream(tile.track_id)),
                    spotlight: true,
                    name_always: true,
                    stats_pinned: self.video_stage.pinned_stats_track == Some(tile.track_id),
                    stage_min_x,
                };
                row_el = row_el.push(
                    container(self.view_fitted_tile(tile.clone(), chrome))
                        .width(Length::FillPortion(2))
                        .height(Length::Fill),
                );
            }
            if missing > 0 {
                row_el = row_el.push(Space::new().width(Length::FillPortion(missing as u16)));
            }
            rows = rows.push(row_el);
        }

        rows.into()
    }

    /// Primary spotlight tile with an optional horizontally scrollable filmstrip underneath.
    fn view_video_spotlight<'a>(
        &'a self,
        tiles: &[ActiveVideoTile],
        in_popout: bool,
        stage_min_x: f32,
    ) -> Element<'a, Message> {
        let active_refs: Vec<(u32, VideoStreamKind)> =
            tiles.iter().map(|t| (t.track_id, t.kind)).collect();
        let spotlight_id = self
            .video_stage
            .resolved_spotlight(&active_refs)
            .unwrap_or(tiles[0].track_id);
        let primary = tiles
            .iter()
            .find(|t| t.track_id == spotlight_id)
            .unwrap_or(&tiles[0]);

        let chrome = TileChrome {
            pop_out: (!in_popout).then_some(Message::PopOutStream(primary.track_id)),
            spotlight: false,
            name_always: true,
            stats_pinned: self.video_stage.pinned_stats_track == Some(primary.track_id),
            stage_min_x,
        };
        let mut col = Column::new()
            .spacing(10)
            .width(Length::Fill)
            .height(Length::Fill)
            .push(self.view_fitted_tile(primary.clone(), chrome));

        let rest: Vec<&ActiveVideoTile> = tiles
            .iter()
            .filter(|t| t.track_id != primary.track_id)
            .collect();
        if self.video_stage.show_filmstrip && !rest.is_empty() {
            let mut strip = Row::new().spacing(8).padding([2, 0]);
            for tile in rest {
                strip = strip.push(self.view_filmstrip_tile(tile));
            }
            col = col.push(
                container(
                    scrollable(strip).direction(scrollable::Direction::Horizontal(
                        scrollable::Scrollbar::default(),
                    )),
                )
                .center_x(Length::Fill),
            );
        }

        col.into()
    }

    /// `tile` as large as fits in the space it is given at its own aspect ratio, centered.
    fn view_fitted_tile<'a>(
        &'a self,
        tile: ActiveVideoTile,
        chrome: TileChrome,
    ) -> Element<'a, Message> {
        responsive(move |size| {
            let (width, height) = fit(size, tile.aspect);
            container(view_tile_frame(&tile, width, height, chrome.clone()))
                .center(Length::Fill)
                .into()
        })
        .into()
    }

    /// Clickable thumbnail tile in the horizontal spotlight filmstrip.
    fn view_filmstrip_tile<'a>(&'a self, tile: &ActiveVideoTile) -> Element<'a, Message> {
        let track_id = tile.track_id;
        let preview = container(
            shader(VideoTile::new(track_id, tile.slot.clone()))
                .width(Length::Fill)
                .height(FILMSTRIP_TILE_HEIGHT),
        )
        .width(Length::Fill)
        .height(FILMSTRIP_TILE_HEIGHT)
        .style(theme::video_tile_style);

        let caption = container(
            row![
                container(Space::new().width(7).height(7))
                    .style(theme::speaking_dot_style(tile.speaking)),
                text(format!("{} · {}", tile.owner, tile.kind_tag()))
                    .size(11)
                    .color(theme::TEXT_PRIMARY),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([5, 8])
        .width(Length::Fill);

        let card = container(column![preview, caption].width(FILMSTRIP_TILE_WIDTH))
            .width(FILMSTRIP_TILE_WIDTH)
            .style(theme::filmstrip_tile_style(tile.speaking));

        mouse_area(card)
            .on_press(Message::SpotlightStream(track_id))
            .interaction(mouse::Interaction::Pointer)
            .into()
    }

    /// The fullscreen stream filling `window_id`, if fullscreen is active on that window and the
    /// stream is still live. Esc, double-click or the corner button leaves it.
    pub(crate) fn view_fullscreen_stream(
        &self,
        window_id: window::Id,
    ) -> Option<Element<'_, Message>> {
        let fs = self.fullscreen?;
        if fs.window != window_id {
            return None;
        }
        let conn = self.voice_server()?;
        let slot = self.find_video_slot(fs.track_id)?;
        let owner = self
            .track_owner_label(conn, fs.track_id)
            .unwrap_or_else(|| "Stream".to_string());

        let video = container(
            mouse_area(
                shader(VideoTile::new(fs.track_id, slot))
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .on_double_click(Message::ExitStreamFullscreen),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::video_tile_style);

        let mut controls = row![
            text(owner).size(13).color(theme::TEXT_PRIMARY),
            text("Esc to exit").size(11).color(theme::TEXT_MUTED),
        ]
        .spacing(10)
        .align_y(Alignment::Center);
        if let Some(audio) = self.stream_audio(conn, fs.track_id) {
            controls = controls.push(stream_audio_controls(audio));
        }
        controls = controls.push(
            button(text("Exit Fullscreen").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::ExitStreamFullscreen),
        );
        let bar = container(controls)
            .padding([6, 10])
            .style(theme::fullscreen_bar_style);
        let overlay = container(bar)
            .width(Length::Fill)
            .align_x(Alignment::End)
            .padding(12);

        Some(stack![video, overlay].into())
    }
}

/// `tile`'s video in a rounded `width` × `height` frame (outlined green while its owner
/// speaks), with its badge in the top left corner, who watches it (our own streams) or that we
/// muted it in the top right, its owner's name in the bottom left, and its controls in the
/// bottom right while hovered (or while its volume slider is dragged).
fn view_tile_frame<'a>(
    tile: &ActiveVideoTile,
    width: f32,
    height: f32,
    chrome: TileChrome,
) -> Element<'a, Message> {
    let track_id = tile.track_id;
    let name_always = chrome.name_always;
    let video = mouse_area(
        shader(VideoTile::new(track_id, tile.slot.clone()).rounded(theme::VIDEO_CORNER_RADIUS))
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .on_double_click(Message::ToggleStreamFullscreen(track_id));
    // Drawn over the picture's edge, so it stays visible on a dark one.
    let outline = container(Space::new())
        .width(Length::Fill)
        .height(Length::Fill)
        .style(theme::video_frame_outline_style(tile.speaking));

    let corner = |content: Element<'a, Message>, align_x: Alignment, align_y: Alignment| {
        container(content)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_x(align_x)
            .align_y(align_y)
            .padding(10)
    };
    let name = || {
        container(
            text(format!("{} · {}", tile.owner, tile.kind_tag()))
                .size(12)
                .color(theme::TEXT_PRIMARY),
        )
        .padding([3, 8])
        .style(theme::video_overlay_pill_style)
        .into()
    };

    let mut base = stack![video, outline];
    if let Some(badge) = &tile.badge {
        base = base.push(corner(
            view_stream_stats_badge(track_id, badge, chrome.stats_pinned, chrome.stage_min_x),
            Alignment::Start,
            Alignment::Start,
        ));
    }
    if let Some(viewers) = &tile.viewers {
        base = base.push(corner(
            view_viewer_count(viewers, true),
            Alignment::End,
            Alignment::Start,
        ));
    }
    if tile.audio.is_some_and(|audio| audio.muted) {
        let muted = container(icons::icon(Icon::VolumeX, 13.0, theme::DANGER_RED))
            .padding([4, 8])
            .style(theme::video_overlay_pill_style);
        base = base.push(corner(
            super::with_tooltip(muted, "Stream muted for you", tooltip::Position::Bottom),
            Alignment::End,
            Alignment::Start,
        ));
    }
    let controls = corner(
        view_tile_controls(tile, chrome),
        Alignment::End,
        Alignment::End,
    );
    let mut hovered = stack![];
    // A drag that strays off the tile keeps its slider in view until released.
    if tile.audio.is_some_and(|audio| audio.adjusting) {
        base = base.push(controls);
    } else {
        hovered = hovered.push(controls);
    }
    if name_always {
        base = base.push(corner(name(), Alignment::Start, Alignment::End));
    } else {
        hovered = hovered.push(corner(name(), Alignment::Start, Alignment::End));
    }

    container(hover(base, hovered))
        .width(width)
        .height(height)
        .style(theme::video_frame_style)
        .into()
}

/// How many people watch our stream, as an eye and a count in a pill (`on_video`, or a chip in
/// the sidebar); hovering it lists them.
pub(super) fn view_viewer_count<'a>(names: &[String], on_video: bool) -> Element<'a, Message> {
    let (icon_color, count_color) = if on_video {
        (theme::TEXT_PRIMARY, theme::TEXT_PRIMARY)
    } else {
        (theme::ICON, theme::TEXT_MUTED)
    };
    let pill = container(
        row![
            icons::icon(Icon::Eye, 13.0, icon_color),
            text(names.len().to_string()).size(11).color(count_color),
        ]
        .spacing(5)
        .align_y(Alignment::Center),
    )
    .padding([3, 8]);
    let pill = if on_video {
        pill.style(theme::video_overlay_pill_style)
    } else {
        pill.style(theme::participant_chip_style(false))
    };

    let mut list = Column::new().spacing(5);
    if names.is_empty() {
        list = list.push(
            text("Nobody is watching yet")
                .size(12)
                .color(theme::TEXT_MUTED),
        );
    } else {
        list = list
            .push(text("Watching").size(13).color(theme::TEXT_PRIMARY))
            .push(Space::new().height(2));
        for name in names {
            list = list.push(text(name.clone()).size(12).color(theme::TEXT_PRIMARY));
        }
    }
    let position = if on_video {
        tooltip::Position::Bottom
    } else {
        tooltip::Position::Top
    };
    tooltip(
        pill,
        container(list).padding(12).style(theme::menu_style),
        position,
    )
    .gap(6)
    .into()
}

/// Width of a watched stream's volume slider in its controls.
const STREAM_VOLUME_SLIDER_WIDTH: f32 = 84.0;

/// A watched stream's sound controls: a button muting or unmuting it for us (red while muted),
/// then a slider setting how loud we hear it and the level it is at.
fn stream_audio_controls<'a>(audio: StreamAudio) -> Element<'a, Message> {
    let track_id = audio.track_id;
    let (icon, color, tip) = if audio.muted {
        (Icon::VolumeX, theme::DANGER_RED, "Unmute Stream")
    } else {
        (Icon::Volume2, theme::TEXT_PRIMARY, "Mute Stream")
    };
    let mute = super::with_tooltip(
        button(icons::icon(icon, 16.0, color))
            .padding(6)
            .style(theme::icon_button(audio.muted))
            .on_press(Message::ToggleTrackMute(track_id)),
        tip,
        tooltip::Position::Bottom,
    );
    let volume = slider(0.0..=2.0, audio.volume, move |volume| {
        Message::TrackVolumeChanged { track_id, volume }
    })
    .step(0.05_f32)
    .width(STREAM_VOLUME_SLIDER_WIDTH)
    .style(theme::slider_style)
    .on_release(Message::TrackVolumeReleased(track_id));
    let level = text(format!("{}%", (audio.volume * 100.0).round() as u32))
        .size(11)
        .color(theme::TEXT_PRIMARY)
        .width(34);
    row![mute, volume, level]
        .spacing(6)
        .align_y(Alignment::Center)
        .into()
}

/// The controls shown over a hovered tile: mute and volume (watched streams with sound),
/// spotlight, pop out, fullscreen, hide preview (on our own streams), and stop.
fn view_tile_controls<'a>(tile: &ActiveVideoTile, chrome: TileChrome) -> Element<'a, Message> {
    let track_id = tile.track_id;
    let control = |icon: Icon, tip: &'a str, on_press: Message| {
        super::with_tooltip(
            button(icons::icon(icon, 16.0, theme::TEXT_PRIMARY))
                .padding(6)
                .style(theme::icon_button(false))
                .on_press(on_press),
            tip,
            tooltip::Position::Bottom,
        )
    };

    let mut bar = Row::new().spacing(2).align_y(Alignment::Center);
    if let Some(audio) = tile.audio {
        bar = bar.push(stream_audio_controls(audio));
    }
    if chrome.spotlight {
        bar = bar.push(control(
            Icon::Pin,
            "Spotlight",
            Message::SpotlightStream(track_id),
        ));
    }
    if let Some(pop_out) = chrome.pop_out {
        bar = bar.push(control(Icon::PictureInPicture2, "Pop Out", pop_out));
    }
    bar = bar.push(control(
        Icon::Maximize,
        "Fullscreen",
        Message::ToggleStreamFullscreen(track_id),
    ));
    if matches!(
        tile.source,
        TileSource::LocalScreen | TileSource::LocalWebcam
    ) {
        bar = bar.push(control(
            Icon::EyeOff,
            "Hide Preview",
            Message::SetOwnStreamHidden {
                track_id,
                hidden: true,
            },
        ));
    }
    let (tip, stop) = match tile.source {
        TileSource::Remote => ("Stop Watching", Message::StopWatchingStream(track_id)),
        TileSource::LocalScreen => ("Stop Sharing", Message::StopScreenShare),
        TileSource::LocalWebcam => ("Stop Camera", Message::StopWebcam),
    };
    bar = bar.push(super::danger_icon_button(
        Icon::X,
        tip,
        stop,
        tooltip::Position::Bottom,
    ));

    container(bar)
        .padding(3)
        .style(theme::video_overlay_pill_style)
        .into()
}

/// A stream's format in a few characters, such as `1440p60 • AV1`.
fn format_badge(height: u32, fps: Option<u32>, codec: Option<&str>) -> String {
    let mut label = format!("{height}p");
    if let Some(fps) = fps.filter(|&fps| fps > 0) {
        label.push_str(&fps.to_string());
    }
    if let Some(codec) = codec {
        label.push_str(" • ");
        label.push_str(codec);
    }
    label
}

/// Width over height of a `width` × `height` frame, or 16:9 while the size is unknown.
fn aspect(width: u32, height: u32) -> f32 {
    if width == 0 || height == 0 {
        DEFAULT_ASPECT
    } else {
        width as f32 / height as f32
    }
}

/// Size of the largest frame with the `aspect` ratio that fits in `space`.
fn fit(space: Size, aspect: f32) -> (f32, f32) {
    let width = space.width.max(0.0);
    let height = space.height.max(0.0);
    if !height.is_finite() || width / height < aspect {
        (width, width / aspect)
    } else {
        (height * aspect, height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{connected_app, watching};

    /// The badge of the one watched stream.
    fn tile_badge(app: &EntmootApp) -> Option<TileBadge> {
        let tiles = app.collect_video_tiles(app.voice_server().unwrap());
        assert_eq!(tiles.len(), 1);
        tiles[0].badge.clone()
    }

    #[test]
    fn stream_details_show_only_when_turned_on() {
        let mut app = connected_app();
        let _ = app.update(watching(7));
        let waiting = tile_badge(&app).expect("a stream's status shows either way");
        assert_eq!(waiting.label, "Waiting for a keyframe…");
        assert!(!waiting.live);
        assert!(!waiting.has_stats());

        app.video_telemetry.watching.insert(
            7,
            VideoViewerTelemetry {
                track_id: 7,
                backend_label: "libdav1d (Software)".into(),
                width: 1920,
                height: 1080,
                frames_decoded: 1,
                frames_dropped: 3,
                keyframes_received: 3,
                recovery_requests: 1,
                jitter_ms: 18.5,
                decode_ms: 4.3,
                shown_worst_gap_ms: Some(50.0),
                sender_worst_gap_ms: Some(17.0),
                largest_frame_bytes: 182_400,
                largest_frame_keyframe: true,
                latest_gop_id: Some(1),
                ..VideoViewerTelemetry::default()
            },
        );
        assert_eq!(tile_badge(&app), None, "details start hidden");

        // Pinning is ignored while Show Stream Information is off.
        let _ = app.update(Message::TogglePinStreamStats(7));
        assert_eq!(app.video_stage.pinned_stats_track, None);

        let _ = app.update(Message::ToggleStreamInfo);
        let badge = tile_badge(&app).unwrap();
        assert_eq!(badge.label, "1080p");
        assert!(badge.live);
        assert_eq!(badge.sections.len(), 2, "Format and Timing & Health groups");

        let all_rows: Vec<(&str, String)> = badge
            .sections
            .iter()
            .flat_map(|s| s.rows.iter())
            .map(|r| (r.label, r.plain_value()))
            .collect();
        for row in [
            ("Decoder", "libdav1d (Software)"),
            ("Frame time", "queue 0.0 + decode 4.3 ms"),
            ("Frame rate", "– fps decoded, – shown"),
            ("Frame gaps", "worst 50 ms (sender 17 ms)"),
            ("Keyframes", "3 (1 requested)"),
            ("Frame size", "avg –, largest 182 KB (keyframe)"),
            ("Dropped", "3"),
        ] {
            assert!(
                all_rows.contains(&(row.0, row.1.to_string())),
                "{row:?} in {all_rows:?}"
            );
        }

        // Anomaly highlighting: software decoder, jitter >= 15 ms, worst gap >= 50 ms,
        // requested keyframes > 0 (only requested span), dropped > 0.
        let find_row = |label: &str| {
            badge
                .sections
                .iter()
                .flat_map(|s| s.rows.iter())
                .find(|r| r.label == label)
                .unwrap()
        };
        assert_eq!(find_row("Decoder").spans[0].color, theme::WARN_AMBER);
        assert_eq!(find_row("Jitter").spans[0].color, theme::WARN_AMBER);
        assert_eq!(find_row("Frame gaps").spans[0].color, theme::WARN_AMBER);
        assert_eq!(find_row("Frame gaps").spans[1].color, theme::TEXT_MUTED);
        assert_eq!(find_row("Keyframes").spans[0].color, theme::HUD_VALUE);
        assert_eq!(find_row("Keyframes").spans[2].color, theme::WARN_AMBER);
        assert_eq!(find_row("Dropped").spans[0].color, theme::WARN_AMBER);
    }

    #[test]
    fn stream_stats_pin_toggles_and_auto_clears_on_navigation_or_stream_end() {
        use entmoot_client_core::ClientUpdate;

        let mut app = connected_app();
        let _ = app.update(Message::CoreUpdate(Box::new(ClientUpdate::VoiceJoined {
            channel_id: "lounge".into(),
            assigned_track_id: 1,
            participants: Vec::new(),
            active_streams: Vec::new(),
            active_speakers: Vec::new(),
            bitrate_kbps: 192,
        })));
        let _ = app.update(watching(7));
        let _ = app.update(Message::ToggleStreamInfo);

        // Click pill to pin; renders cleanly in pinned state.
        let _ = app.update(Message::TogglePinStreamStats(7));
        assert_eq!(app.video_stage.pinned_stats_track, Some(7));
        let _ = app.view(app.main_window);

        // Unpin button clears it.
        let _ = app.update(Message::UnpinStreamStats);
        assert_eq!(app.video_stage.pinned_stats_track, None);

        // Re-pin, then switching away from the focused video view (to text chat) clears it.
        let _ = app.update(Message::TogglePinStreamStats(7));
        assert_eq!(app.video_stage.pinned_stats_track, Some(7));
        let _ = app.update(Message::SelectTextChannel("general".into()));
        assert_eq!(app.video_stage.pinned_stats_track, None);

        // Return to voice stage, pin, then stopping the stream clears it.
        let _ = app.update(Message::JoinVoiceChannel("lounge".into()));
        let _ = app.update(Message::TogglePinStreamStats(7));
        assert_eq!(app.video_stage.pinned_stats_track, Some(7));
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::VideoStreamUnwatched { track_id: 7 },
        )));
        assert_eq!(app.video_stage.pinned_stats_track, None);

        // Re-watch, pin, then turning off Show Stream Information clears it.
        let _ = app.update(watching(7));
        let _ = app.update(Message::TogglePinStreamStats(7));
        assert_eq!(app.video_stage.pinned_stats_track, Some(7));
        let _ = app.update(Message::ToggleStreamInfo);
        assert_eq!(app.video_stage.pinned_stats_track, None);
    }

    #[test]
    fn static_screen_vfr_pause_and_zero_fps_do_not_warn_as_frame_gaps() {
        use std::time::{Duration, Instant};

        let mut app = connected_app();
        let _ = app.update(watching(7));
        let _ = app.update(Message::ToggleStreamInfo);
        app.video_telemetry.watching.insert(
            7,
            VideoViewerTelemetry {
                track_id: 7,
                backend_label: "av1 (D3D11VA)".into(),
                width: 1920,
                height: 1080,
                frames_decoded: 10,
                shown_worst_gap_ms: Some(2005.0),
                sender_worst_gap_ms: Some(2000.0),
                ..VideoViewerTelemetry::default()
            },
        );

        let gap_row = |app: &EntmootApp| {
            tile_badge(app)
                .unwrap()
                .sections
                .into_iter()
                .flat_map(|s| s.rows)
                .find(|r| r.label == "Frame gaps")
                .unwrap()
        };

        // Active VFR pause matching sender stays neutral (HUD_VALUE), not amber/red.
        let vfr = gap_row(&app);
        assert_eq!(vfr.plain_value(), "worst 2005 ms (sender 2000 ms)");
        assert_eq!(vfr.spans[0].color, theme::HUD_VALUE);

        // When decoded & shown rates drop to 0 fps (completely static screen), show idle (static).
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        app.rates.sample(Counter::WatchFrames(7), 10, t0);
        app.rates.sample(Counter::WatchFrames(7), 10, t1);
        app.rates.sample(Counter::WatchShown(7), 10, t0);
        app.rates.sample(Counter::WatchShown(7), 10, t1);
        let idle = gap_row(&app);
        assert_eq!(idle.plain_value(), "idle (static)");
        assert_eq!(idle.spans[0].color, theme::TEXT_MUTED);
    }

    #[test]
    fn watched_streams_with_sound_can_be_muted_or_turned_down_for_us() {
        use entmoot_client_core::{ClientCommand, ClientUpdate};

        let mut app = connected_app();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.cmd_tx = Some(tx);
        let with_sound = VideoStreamInfo {
            video_track_id: 7,
            audio_track_id: 8,
            owner_user_id: "bob".into(),
            owner_display_name: "Bob".into(),
            ..VideoStreamInfo::default()
        };
        let silent = VideoStreamInfo {
            video_track_id: 9,
            owner_user_id: "carol".into(),
            ..VideoStreamInfo::default()
        };
        let _ = app.update(Message::CoreUpdate(Box::new(
            ClientUpdate::VideoStreamsUpdated(vec![with_sound, silent]),
        )));
        let _ = app.update(watching(7));
        let _ = app.update(watching(9));
        let audio = |app: &EntmootApp| -> Vec<Option<StreamAudio>> {
            app.collect_video_tiles(app.voice_server().unwrap())
                .iter()
                .map(|tile| tile.audio)
                .collect()
        };
        let unmuted = StreamAudio {
            track_id: 8,
            muted: false,
            volume: 1.0,
            adjusting: false,
        };
        assert_eq!(audio(&app), [Some(unmuted), None]);

        let _ = app.update(Message::ToggleTrackMute(8));
        let muted = StreamAudio {
            muted: true,
            ..unmuted
        };
        assert_eq!(audio(&app), [Some(muted), None]);
        assert!(matches!(
            std::iter::from_fn(|| rx.try_recv().ok())
                .collect::<Vec<_>>()
                .as_slice(),
            [ClientCommand::SetTrackMuted {
                track_id: 8,
                muted: true
            }]
        ));
        let _ = app.view(app.main_window);

        // Dragging the volume slider sets the stream's level and keeps its controls shown.
        let _ = app.update(Message::TrackVolumeChanged {
            track_id: 8,
            volume: 0.4,
        });
        let dragging = StreamAudio {
            volume: 0.4,
            adjusting: true,
            ..muted
        };
        assert_eq!(audio(&app), [Some(dragging), None]);
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientCommand::SetTrackVolume { track_id: 8, volume }) if volume == 0.4
        ));
        let _ = app.view(app.main_window);

        let _ = app.update(Message::TrackVolumeReleased(8));
        let released = StreamAudio {
            adjusting: false,
            ..dragging
        };
        assert_eq!(audio(&app), [Some(released), None]);
    }

    #[test]
    fn badges_are_short() {
        assert_eq!(format_badge(1440, Some(60), Some("AV1")), "1440p60 • AV1");
        assert_eq!(format_badge(720, Some(0), None), "720p");
    }

    #[test]
    fn frames_fit_their_space_at_the_stream_aspect() {
        let wide = Size::new(1000.0, 300.0);
        assert_eq!(fit(wide, 16.0 / 9.0), (300.0 * 16.0 / 9.0, 300.0));
        let tall = Size::new(320.0, 900.0);
        assert_eq!(fit(tall, 16.0 / 9.0), (320.0, 180.0));
        assert_eq!(aspect(0, 1080), DEFAULT_ASPECT);
    }
}
