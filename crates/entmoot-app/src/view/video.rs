//! Multi-tile video stage views: balanced Grid, Spotlight + Filmstrip, Popout window, and
//! Fullscreen overlay.

use super::voice::kind_label;
use crate::stats::Counter;
use crate::video_stage::{
    FILMSTRIP_TILE_HEIGHT, FILMSTRIP_TILE_WIDTH, VIDEO_TILE_HEIGHT, VideoLayout, grid_columns,
    grid_row_height,
};
use crate::video_tile::VideoTile;
use crate::{ConnectedServerState, EntmootApp, LocalVideoState, Message, theme};
use entmoot_client_core::VideoFrameSlot;
use entmoot_proto::wire::VideoStreamKind;
use iced::widget::{
    Column, Row, Space, button, column, container, mouse_area, row, scrollable, shader, stack, text,
};
use iced::{Alignment, Element, Length, mouse, window};

/// Origin of a tile rendered on the video stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TileSource {
    Remote,
    LocalScreen,
    LocalWebcam,
}

/// View model for one live video tile (watched remote stream or local self-preview).
struct ActiveVideoTile {
    track_id: u32,
    slot: VideoFrameSlot,
    owner: String,
    kind: VideoStreamKind,
    source: TileSource,
    /// Full stats shown on wide single/spotlight headers. `None` when stream information is hidden
    /// and there is no status to show.
    stats: Option<String>,
    /// Compact stats shown as an overlay badge on multi-column grid tiles.
    compact_stats: Option<String>,
    speaking: bool,
}

impl ActiveVideoTile {
    fn kind_tag(&self) -> &'static str {
        kind_label(self.kind)
    }

    fn is_local(&self) -> bool {
        !matches!(self.source, TileSource::Remote)
    }
}

impl EntmootApp {
    /// Collects all currently active video tiles (watched remote streams first, then local
    /// live screen share and webcam previews).
    fn collect_video_tiles(&self, conn: &ConnectedServerState) -> Vec<ActiveVideoTile> {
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

            // Waiting for a keyframe is a status, so it shows even with stream information hidden.
            let (stats, compact_stats) = match self.video_telemetry.watching.get(&track_id) {
                Some(t) if t.frames_decoded > 0 && !self.show_stream_info => (None, None),
                Some(t) if t.frames_decoded > 0 => {
                    let fps = self
                        .rates
                        .rate(Counter::WatchFrames(track_id))
                        .map_or_else(|| "–".to_string(), |fps| format!("{fps:.0}"));
                    (
                        Some(format!(
                            "{}×{}  •  {}  •  {fps} fps  •  {} dropped",
                            t.width, t.height, t.backend_label, t.frames_dropped
                        )),
                        Some(format!("{}×{} • {fps} fps", t.width, t.height)),
                    )
                }
                _ => (
                    Some("Waiting for a keyframe…".to_string()),
                    Some("Waiting…".to_string()),
                ),
            };

            tiles.push(ActiveVideoTile {
                track_id,
                slot: slot.clone(),
                owner,
                kind,
                source: TileSource::Remote,
                stats,
                compact_stats,
                speaking,
            });
        }

        let self_speaking = !self.self_muted && self.telemetry.local_speaking;
        let self_owner = format!("{} (You)", conn.self_user.display_name);

        if let LocalVideoState::Live {
            info,
            backend_label,
            preview,
        } = &conn.screen_share
        {
            tiles.push(ActiveVideoTile {
                track_id: info.video_track_id,
                slot: preview.clone(),
                owner: self_owner.clone(),
                kind: VideoStreamKind::VideoStreamScreen,
                source: TileSource::LocalScreen,
                stats: self.show_stream_info.then(|| {
                    format!(
                        "Local preview  •  {}×{}  •  {backend_label}",
                        info.width, info.height
                    )
                }),
                compact_stats: self
                    .show_stream_info
                    .then(|| format!("Preview • {}×{}", info.width, info.height)),
                speaking: self_speaking,
            });
        }

        if let LocalVideoState::Live {
            info,
            backend_label,
            preview,
        } = &conn.webcam
        {
            tiles.push(ActiveVideoTile {
                track_id: info.video_track_id,
                slot: preview.clone(),
                owner: self_owner,
                kind: VideoStreamKind::VideoStreamWebcam,
                source: TileSource::LocalWebcam,
                stats: self.show_stream_info.then(|| {
                    format!(
                        "Local preview  •  {}×{}  •  {backend_label}",
                        info.width, info.height
                    )
                }),
                compact_stats: self
                    .show_stream_info
                    .then(|| format!("Preview • {}×{}", info.width, info.height)),
                speaking: self_speaking,
            });
        }

        tiles
    }

    /// Video stage section rendered inside the main window's Voice Stage.
    ///
    /// Returns `None` when there are no active watched streams or local previews. When the popout
    /// window is open, renders a compact dock/focus banner instead of duplicating the video tiles.
    pub(super) fn view_video_stage_section<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Option<Element<'a, Message>> {
        let tiles = self.collect_video_tiles(conn);
        if tiles.is_empty() {
            return None;
        }

        if self.popout_window.is_some() {
            let count = tiles.len();
            let noun = if count == 1 { "stream" } else { "streams" };
            let banner = container(
                row![
                    text(format!(
                        "Video stage is open in a popout window ({count} {noun})."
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
            .style(theme::card_style);
            return Some(banner.into());
        }

        let toolbar = self.view_stage_toolbar(tiles.len(), false, None);
        let body = self.view_video_stage_body(&tiles, false);

        Some(column![toolbar, body].spacing(8).width(Length::Fill).into())
    }

    /// Full-bleed video stage rendered inside the separate popout window.
    pub(super) fn view_popout_window(&self) -> Element<'_, Message> {
        let Some(conn) = self.voice_server() else {
            return container(
                text("Not connected to a voice channel.")
                    .size(14)
                    .color(theme::TEXT_MUTED),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(theme::stage_style)
            .into();
        };

        let ch_name = conn
            .active_voice_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id))
            .map(|c| c.name.as_str());

        let tiles = self.collect_video_tiles(conn);
        let toolbar = self.view_stage_toolbar(tiles.len(), true, ch_name);

        let content: Element<'_, Message> = if tiles.is_empty() {
            container(
                text("No active video streams.")
                    .size(14)
                    .color(theme::TEXT_MUTED),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .into()
        } else {
            self.view_video_stage_body(&tiles, true)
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

    /// Layout toolbar shared by the inline video stage and the popout window.
    fn view_stage_toolbar<'a>(
        &'a self,
        tile_count: usize,
        in_popout: bool,
        channel_name: Option<&'a str>,
    ) -> Element<'a, Message> {
        let heading = match (in_popout, channel_name, tile_count) {
            (true, Some(ch), n) if n > 1 => format!("{ch}  •  {n} tiles"),
            (true, Some(ch), _) => ch.to_string(),
            (_, _, n) if n > 1 => format!("Video Stage ({n})"),
            _ => "Video Stage".to_string(),
        };

        let mut bar = row![
            text(heading).size(13).color(theme::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if tile_count > 1 {
            bar = bar
                .push(
                    button(text("Grid").size(12))
                        .padding([4, 10])
                        .style(theme::toggle_button(
                            false,
                            self.video_stage.layout == VideoLayout::Grid,
                        ))
                        .on_press(Message::SetVideoLayout(VideoLayout::Grid)),
                )
                .push(
                    button(text("Spotlight").size(12))
                        .padding([4, 10])
                        .style(theme::toggle_button(
                            false,
                            self.video_stage.layout == VideoLayout::Spotlight,
                        ))
                        .on_press(Message::SetVideoLayout(VideoLayout::Spotlight)),
                );

            if self.video_stage.layout == VideoLayout::Spotlight {
                bar = bar.push(
                    button(
                        text(if self.video_stage.show_filmstrip {
                            "Filmstrip"
                        } else {
                            "Show Filmstrip"
                        })
                        .size(12),
                    )
                    .padding([4, 10])
                    .style(theme::toggle_button(false, self.video_stage.show_filmstrip))
                    .on_press(Message::ToggleFilmstrip),
                );
            }
        }

        if in_popout {
            bar = bar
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
                );
        } else {
            bar = bar.push(
                button(text("Pop Out").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::OpenPopoutWindow),
            );
        }

        bar.into()
    }

    /// Renders `tiles` in either Grid mode or Spotlight + Filmstrip mode.
    fn view_video_stage_body<'a>(
        &'a self,
        tiles: &[ActiveVideoTile],
        in_popout: bool,
    ) -> Element<'a, Message> {
        if tiles.len() == 1 {
            let tile = &tiles[0];
            let height = if in_popout {
                Length::Fill
            } else {
                Length::Fixed(grid_row_height(1, tile.is_local()))
            };
            return self.view_featured_tile(tile, height, in_popout);
        }

        match self.video_stage.layout {
            VideoLayout::Grid => self.view_video_grid(tiles, in_popout),
            VideoLayout::Spotlight => self.view_video_spotlight(tiles, in_popout),
        }
    }

    /// Balanced multi-column grid; incomplete final rows are centered at exact column width.
    fn view_video_grid<'a>(
        &'a self,
        tiles: &[ActiveVideoTile],
        in_popout: bool,
    ) -> Element<'a, Message> {
        let cols = grid_columns(tiles.len());
        let tile_height = if in_popout {
            Length::Fill
        } else {
            Length::Fixed(grid_row_height(tiles.len(), false))
        };

        let mut rows = Column::new().spacing(10).width(Length::Fill);
        if in_popout {
            rows = rows.height(Length::Fill);
        }

        for chunk in tiles.chunks(cols) {
            let mut row_el = Row::new().spacing(10).width(Length::Fill);
            if in_popout {
                row_el = row_el.height(Length::FillPortion(1));
            }
            let missing = cols - chunk.len();
            if missing > 0 {
                row_el = row_el.push(Space::new().width(Length::FillPortion(missing as u16)));
            }
            for tile in chunk {
                row_el = row_el.push(
                    container(self.view_grid_tile(tile, tile_height, in_popout))
                        .width(Length::FillPortion(2))
                        .height(if in_popout {
                            Length::Fill
                        } else {
                            Length::Shrink
                        }),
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

        let primary_height = if in_popout {
            Length::Fill
        } else {
            Length::Fixed(VIDEO_TILE_HEIGHT)
        };
        let mut col = Column::new()
            .spacing(10)
            .width(Length::Fill)
            .push(self.view_featured_tile(primary, primary_height, in_popout));
        if in_popout {
            col = col.height(Length::Fill);
        }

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
                scrollable(strip)
                    .direction(scrollable::Direction::Horizontal(
                        scrollable::Scrollbar::default(),
                    ))
                    .width(Length::Fill),
            );
        }

        col.into()
    }

    /// Wide single or spotlight tile with full header stats and actions.
    fn view_featured_tile<'a>(
        &'a self,
        tile: &ActiveVideoTile,
        video_height: Length,
        in_popout: bool,
    ) -> Element<'a, Message> {
        let track_id = tile.track_id;
        let mut header = row![
            container(Space::new().width(8).height(8))
                .style(theme::speaking_dot_style(tile.speaking)),
            text(format!("{} · {}", tile.owner, tile.kind_tag()))
                .size(13)
                .color(theme::TEXT_PRIMARY),
        ]
        .push(
            tile.stats
                .clone()
                .map(|stats| text(stats).size(11).color(theme::TEXT_MUTED)),
        )
        .push(Space::new().width(Length::Fill))
        .spacing(8)
        .align_y(Alignment::Center);

        if !in_popout {
            header = header.push(
                button(text("Pop Out").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::PopOutStream(track_id)),
            );
        }
        header = header.push(
            button(text("Fullscreen").size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::ToggleStreamFullscreen(track_id)),
        );
        if let Some(stop_btn) = tile_stop_button(tile, false) {
            header = header.push(stop_btn);
        }

        let video = container(
            mouse_area(
                shader(VideoTile::new(track_id, tile.slot.clone()))
                    .width(Length::Fill)
                    .height(video_height),
            )
            .on_double_click(Message::ToggleStreamFullscreen(track_id)),
        )
        .width(Length::Fill)
        .height(video_height)
        .style(theme::video_tile_frame_style(tile.speaking));

        let mut col = column![header, video].spacing(6).width(Length::Fill);
        if in_popout {
            col = col.height(Length::Fill);
        }
        col.into()
    }

    /// Compact multi-column grid tile: 1-line header + translucent bottom-left stats pill.
    fn view_grid_tile<'a>(
        &'a self,
        tile: &ActiveVideoTile,
        video_height: Length,
        in_popout: bool,
    ) -> Element<'a, Message> {
        let track_id = tile.track_id;
        let mut header = row![
            container(Space::new().width(8).height(8))
                .style(theme::speaking_dot_style(tile.speaking)),
            text(format!("{} · {}", tile.owner, tile.kind_tag()))
                .size(12)
                .color(theme::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
            button(text("Spotlight").size(11))
                .padding([3, 7])
                .style(theme::toggle_button(false, false))
                .on_press(Message::SpotlightStream(track_id)),
        ]
        .spacing(6)
        .align_y(Alignment::Center);

        if !in_popout {
            header = header.push(
                button(text("Pop Out").size(11))
                    .padding([3, 7])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::PopOutStream(track_id)),
            );
        }
        header = header.push(
            button(text("Full").size(11))
                .padding([3, 7])
                .style(theme::toggle_button(false, false))
                .on_press(Message::ToggleStreamFullscreen(track_id)),
        );
        if let Some(stop_btn) = tile_stop_button(tile, true) {
            header = header.push(stop_btn);
        }

        let video = mouse_area(
            shader(VideoTile::new(track_id, tile.slot.clone()))
                .width(Length::Fill)
                .height(video_height),
        )
        .on_double_click(Message::ToggleStreamFullscreen(track_id));

        let stats_pill = tile.compact_stats.clone().map(|stats| {
            container(
                container(text(stats).size(11).color(theme::TEXT_PRIMARY))
                    .padding([3, 7])
                    .style(theme::video_overlay_pill_style),
            )
            .width(Length::Fill)
            .height(video_height)
            .align_x(Alignment::Start)
            .align_y(Alignment::End)
            .padding(8)
        });

        let framed = container(stack![video].push(stats_pill))
            .width(Length::Fill)
            .height(video_height)
            .style(theme::video_tile_frame_style(tile.speaking));

        let mut col = column![header, framed].spacing(5).width(Length::Fill);
        if in_popout {
            col = col.height(Length::Fill);
        }
        col.into()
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

/// Optional stop action button for a video tile (Stop Watching / Stop Sharing / Stop Camera).
fn tile_stop_button<'a>(tile: &ActiveVideoTile, compact: bool) -> Option<Element<'a, Message>> {
    let (label, msg, danger) = match tile.source {
        TileSource::Remote => (
            if compact { "Stop" } else { "Stop Watching" },
            Message::StopWatchingStream(tile.track_id),
            false,
        ),
        TileSource::LocalScreen => (
            if compact { "Stop" } else { "Stop Sharing" },
            Message::StopScreenShare,
            true,
        ),
        TileSource::LocalWebcam => (
            if compact { "Stop" } else { "Stop Camera" },
            Message::StopWebcam,
            true,
        ),
    };
    let (font_size, pad) = if compact { (11, [3, 7]) } else { (12, [4, 10]) };
    Some(
        button(text(label).size(font_size))
            .padding(pad)
            .style(theme::toggle_button(danger, false))
            .on_press(msg)
            .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{connected_app, watching};
    use entmoot_client_core::VideoViewerTelemetry;

    /// Header and grid-badge stats of the one watched stream.
    fn tile_stats(app: &EntmootApp) -> (Option<String>, Option<String>) {
        let tiles = app.collect_video_tiles(app.voice_server().unwrap());
        assert_eq!(tiles.len(), 1);
        (tiles[0].stats.clone(), tiles[0].compact_stats.clone())
    }

    #[test]
    fn stream_details_show_only_when_turned_on() {
        let mut app = connected_app();
        let _ = app.update(watching(7));
        assert_eq!(
            tile_stats(&app).0.as_deref(),
            Some("Waiting for a keyframe…"),
            "a stream's status shows either way"
        );

        app.video_telemetry.watching.insert(
            7,
            VideoViewerTelemetry {
                track_id: 7,
                codec: None,
                backend_label: "av1".into(),
                width: 1920,
                height: 1080,
                frames_decoded: 1,
                frames_dropped: 0,
                latest_gop_id: Some(1),
            },
        );
        assert_eq!(tile_stats(&app), (None, None), "details start hidden");

        let _ = app.update(Message::ToggleStreamInfo);
        let (stats, compact) = tile_stats(&app);
        assert!(stats.is_some_and(|s| s.starts_with("1920×1080  •  av1")));
        assert!(compact.is_some_and(|s| s.starts_with("1920×1080")));
    }
}
