//! Modal dialog letting the user pick a screen/window (with live preview thumbnails on Windows)
//! and stream audio before sharing.
//!
//! It uses the controls of the settings pages: a segmented control for Screens and Windows,
//! switches for on/off options, dropdowns sized like the settings' ones, and solid green only
//! for Start Sharing.

use std::fmt;

use entmoot_client_core::{CaptureSourceKind, CaptureTargetInfo, StreamQuality};
use entmoot_proto::wire::VideoStreamKind;
use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::{
    Column, Row, Space, button, column, container, image, pick_list, responsive, row, rule,
    scrollable, stack, text, tooltip,
};
use iced::{Alignment, ContentFit, Element, Length, Padding, Size};

use super::icons::{self, Icon};
use super::settings::{
    BODY_SIZE, SCREEN_FRAMERATES, SCREEN_HEIGHTS, resolution_label, secondary_button, segmented,
    switch_row,
};
use super::{modal_close_button, with_tooltip};
use crate::share_dialog::{ShareDialog, ShareDialogMsg, ShareTab, truncate_label};
use crate::{EntmootApp, Message, theme};

/// Preview tiles per row.
const COLUMNS: usize = 2;
/// Space between tiles, across and down.
const GRID_GAP: f32 = 10.0;
/// Padding inside a tile, around its preview and caption.
const CARD_PADDING: f32 = 8.0;
/// Space between a tile's preview and its caption.
const CAPTION_GAP: f32 = 8.0;
/// Height of a tile's caption row.
const CAPTION_HEIGHT: f32 = 18.0;
/// Space under the last row, so scrolling to the end shows the tiles' bottom edges whole.
const GRID_BOTTOM_PADDING: f32 = 8.0;
/// Width of the grid's scrollbar.
const SCROLLBAR_WIDTH: f32 = 6.0;
/// Space between the tiles and the scrollbar, so it never sits on a tile's edge.
const SCROLLBAR_SPACING: f32 = 10.0;
/// Width the scrollbar takes from the tiles while the grid scrolls.
const SCROLLBAR_RESERVE: f32 = SCROLLBAR_WIDTH + SCROLLBAR_SPACING;
/// Height of the dialog's parts under the grid (audio, quality and buttons), not counting the
/// spacing between them, with a few pixels to spare.
const BELOW_GRID_HEIGHT: f32 = 112.0;
/// The grid's height when the window is too short to say.
const FALLBACK_GRID_HEIGHT: f32 = 360.0;
/// Lowest the grid gets, however short the window.
const MIN_GRID_HEIGHT: f32 = 160.0;
/// How much of the first hidden row shows below the last whole one, so the cut reads as more
/// to scroll to rather than a clipped edge.
const PEEK: f32 = 0.5;

fn dialog_msg(msg: ShareDialogMsg) -> Message {
    Message::ShareDialog(msg)
}

fn section_label(label: &str) -> Element<'_, Message> {
    text(label).size(11).color(theme::TEXT_MUTED).into()
}

/// A screen share resolution in the dialog's dropdown, as its maximum height.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Resolution(u32);

impl fmt::Display for Resolution {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&resolution_label(self.0))
    }
}

/// A screen share framerate in the dialog's dropdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Framerate(u32);

impl fmt::Display for Framerate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} fps", self.0)
    }
}

/// Sizes of the preview grid for the space it is given.
#[derive(Debug, Clone, Copy, PartialEq)]
struct GridLayout {
    /// Height of each tile's 16:9 preview.
    preview_height: f32,
    /// Height of the scroll area, or `None` when every tile fits.
    viewport: Option<f32>,
}

impl GridLayout {
    /// Lays out `count` tiles across `width`, in at most `max_height` (the dialog's room for the
    /// grid and everything under it). When they don't all fit, the scroll area ends halfway
    /// down a row.
    fn new(count: usize, width: f32, max_height: f32) -> Self {
        let rows = count.div_ceil(COLUMNS) as f32;
        let available = if max_height.is_finite() {
            (max_height - BELOW_GRID_HEIGHT).max(MIN_GRID_HEIGHT)
        } else {
            FALLBACK_GRID_HEIGHT
        };

        let (preview_height, card_height) = Self::tile(width);
        let content = rows * card_height + (rows - 1.0) * GRID_GAP + GRID_BOTTOM_PADDING;
        if content <= available {
            return Self {
                preview_height,
                viewport: None,
            };
        }

        let (preview_height, card_height) = Self::tile(width - SCROLLBAR_RESERVE);
        let pitch = card_height + GRID_GAP;
        let whole_rows = ((available - PEEK * card_height) / pitch).floor().max(1.0);
        Self {
            preview_height,
            viewport: Some((whole_rows * pitch + PEEK * card_height).min(available)),
        }
    }

    /// Heights of a tile's preview and of the whole tile, for tiles sharing `width`.
    fn tile(width: f32) -> (f32, f32) {
        let columns = COLUMNS as f32;
        let card_width = (width - GRID_GAP * (columns - 1.0)) / columns;
        let preview = ((card_width - 2.0 * CARD_PADDING) * 9.0 / 16.0).max(0.0);
        let card = preview + 2.0 * CARD_PADDING + CAPTION_GAP + CAPTION_HEIGHT;
        (preview, card)
    }
}

impl EntmootApp {
    pub(super) fn view_share_dialog<'a>(&'a self, dialog: &'a ShareDialog) -> Element<'a, Message> {
        let mut body = Column::new().spacing(12).push(
            row![
                text("Share Screen").size(20).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                modal_close_button(dialog_msg(ShareDialogMsg::Close)),
            ]
            .align_y(Alignment::Center),
        );

        let has_targets = !self.capture_targets.is_empty();
        let refresh = || secondary_button("Refresh", dialog_msg(ShareDialogMsg::Refresh));
        if has_targets {
            let count = |kind| {
                self.capture_targets
                    .iter()
                    .filter(|t| t.kind == kind)
                    .count()
            };
            let tabs = [
                (
                    ShareTab::Screens,
                    format!("Screens ({})", count(CaptureSourceKind::Monitor)),
                ),
                (
                    ShareTab::Windows,
                    format!("Windows ({})", count(CaptureSourceKind::Window)),
                ),
            ];
            body = body.push(
                row![
                    segmented(tabs, dialog.tab, |tab| dialog_msg(ShareDialogMsg::Tab(tab))),
                    Space::new().width(Length::Fill),
                    refresh(),
                ]
                .align_y(Alignment::Center),
            );

            let tab_targets: Vec<&CaptureTargetInfo> = self
                .capture_targets
                .iter()
                .filter(|t| t.kind == dialog.tab.kind())
                .collect();
            body = body.push(if tab_targets.is_empty() {
                let empty_msg = match dialog.tab {
                    ShareTab::Screens => "No displays found.",
                    ShareTab::Windows => "No shareable windows found.",
                };
                Element::from(text(empty_msg).size(12).color(theme::TEXT_MUTED))
            } else {
                self.view_share_grid(dialog, tab_targets)
            });
        } else {
            let note = if self.screen_source_remembered && !dialog.choose_new_source {
                "Your last shared screen or window will be reused automatically."
            } else {
                "Your system will ask which screen or window to share after you click Start Sharing."
            };
            body = body.push(text(note).size(13).color(theme::TEXT_MUTED));
            if self.screen_source_remembered {
                body = body.push(switch_row(
                    "Pick a different screen or window",
                    dialog.choose_new_source,
                    dialog_msg(ShareDialogMsg::ToggleChooseNewSource),
                ));
            }
        }

        let audio_opts = dialog.audio_options(&self.capture_targets, &self.app_audio_sources);
        let selected_audio =
            dialog.selected_audio_option(&self.capture_targets, &self.app_audio_sources);
        // Without targets, Refresh still finds new audio sources; it sits by the audio picker.
        let audio_label: Element<'a, Message> = if has_targets {
            section_label("STREAM AUDIO")
        } else {
            row![
                section_label("STREAM AUDIO"),
                Space::new().width(Length::Fill),
                refresh(),
            ]
            .align_y(Alignment::Center)
            .into()
        };

        body = body
            .push(rule::horizontal(1))
            .push(audio_label)
            .push(
                pick_list(audio_opts, Some(selected_audio), |opt| {
                    dialog_msg(ShareDialogMsg::SelectAudio(opt))
                })
                .text_size(BODY_SIZE)
                .padding([6, 10])
                .width(Length::Fill),
            )
            .push(
                row![
                    switch_row(
                        "Include Cursor",
                        dialog.include_cursor,
                        dialog_msg(ShareDialogMsg::ToggleCursor),
                    ),
                    Space::new().width(Length::Fill),
                    self.view_share_quality(),
                ]
                .spacing(10)
                .align_y(Alignment::Center),
            );

        let start_btn = button(text("Start Sharing").size(13))
            .padding([7, 16])
            .style(theme::primary_button(false))
            .on_press_maybe(
                dialog
                    .can_start(&self.capture_targets)
                    .then(|| dialog_msg(ShareDialogMsg::Start)),
            );

        body = body.push(Space::new().height(4)).push(
            row![
                Space::new().width(Length::Fill),
                button(text("Cancel").size(13))
                    .padding([7, 16])
                    .style(theme::toggle_button(false, false))
                    .on_press(dialog_msg(ShareDialogMsg::Close)),
                start_btn,
            ]
            .spacing(8),
        );

        container(body)
            .padding(22)
            .width(Length::Fill)
            .max_width(if has_targets { 680 } else { 540 })
            .style(theme::card_style)
            .into()
    }

    /// The screen share's resolution and framerate as dropdowns, and the bitrate they set.
    fn view_share_quality(&self) -> Element<'_, Message> {
        const KIND: VideoStreamKind = VideoStreamKind::VideoStreamScreen;
        let quality = self.screen_quality;
        let resolution = pick_list(
            SCREEN_HEIGHTS.map(Resolution),
            Some(Resolution(quality.max_height)),
            move |Resolution(height)| {
                Message::SetStreamQuality(
                    KIND,
                    StreamQuality::recommended(KIND, height, quality.fps),
                )
            },
        )
        .text_size(12)
        .padding([4, 8]);
        let framerate = pick_list(
            SCREEN_FRAMERATES.map(Framerate),
            Some(Framerate(quality.fps)),
            move |Framerate(fps)| {
                Message::SetStreamQuality(
                    KIND,
                    StreamQuality::recommended(KIND, quality.max_height, fps),
                )
            },
        )
        .text_size(12)
        .padding([4, 8]);
        let bitrate = with_tooltip(
            text(format!(
                "{:.1} Mbps",
                f64::from(quality.bitrate_kbps) / 1000.0
            ))
            .size(12)
            .color(theme::TEXT_MUTED),
            "Set from the resolution and framerate. Fine-tune it in Settings → Video.",
            tooltip::Position::Top,
        );
        row![resolution, framerate, bitrate]
            .spacing(6)
            .align_y(Alignment::Center)
            .into()
    }

    /// The preview tiles of `targets`, two to a row with 16:9 previews, scrolling when they
    /// don't all fit.
    fn view_share_grid<'a>(
        &'a self,
        dialog: &'a ShareDialog,
        targets: Vec<&'a CaptureTargetInfo>,
    ) -> Element<'a, Message> {
        responsive(move |size: Size| {
            let layout = GridLayout::new(targets.len(), size.width, size.height);
            let mut grid = Column::new()
                .spacing(GRID_GAP)
                .padding(Padding::ZERO.bottom(GRID_BOTTOM_PADDING))
                .width(Length::Fill);
            for chunk in targets.chunks(COLUMNS) {
                let mut grid_row = Row::new().spacing(GRID_GAP).width(Length::Fill);
                for &target in chunk {
                    grid_row = grid_row.push(self.view_share_target_card(
                        dialog,
                        target,
                        layout.preview_height,
                    ));
                }
                for _ in chunk.len()..COLUMNS {
                    grid_row = grid_row.push(Space::new().width(Length::Fill));
                }
                grid = grid.push(grid_row);
            }
            scrollable(grid)
                .direction(Direction::Vertical(
                    Scrollbar::new()
                        .width(SCROLLBAR_WIDTH)
                        .scroller_width(SCROLLBAR_WIDTH)
                        .spacing(SCROLLBAR_SPACING),
                ))
                .width(Length::Fill)
                .height(layout.viewport.map_or(Length::Shrink, Length::Fixed))
                .into()
        })
        .height(Length::Shrink)
        .into()
    }

    /// One clickable preview tile representing a display monitor or application window, its
    /// preview `preview_height` tall.
    fn view_share_target_card<'a>(
        &'a self,
        dialog: &'a ShareDialog,
        target: &'a CaptureTargetInfo,
        preview_height: f32,
    ) -> Element<'a, Message> {
        let selected = dialog.selected_target_id.as_deref() == Some(target.id.as_str());
        let size_label = format!("{}×{}", target.width, target.height);

        let frame: Element<'a, Message> = match self.capture_thumbnails.get(&target.id) {
            Some(handle) => container(
                image(handle.clone())
                    .content_fit(ContentFit::Contain)
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .width(Length::Fill)
            .height(preview_height)
            .style(theme::video_tile_style)
            .into(),
            None => container(text(size_label.clone()).size(12).color(theme::TEXT_MUTED))
                .center_x(Length::Fill)
                .center_y(preview_height)
                .style(theme::image_placeholder_style)
                .into(),
        };
        let preview: Element<'a, Message> = if selected {
            let badge = container(icons::icon(Icon::Check, 12.0, theme::BG_SIDEBAR))
                .center(20)
                .style(theme::selected_badge_style);
            stack![
                frame,
                container(badge)
                    .align_right(Length::Fill)
                    .align_top(Length::Fill)
                    .padding(6),
            ]
            .into()
        } else {
            frame
        };

        let title = match target.kind {
            CaptureSourceKind::Monitor => target.name.clone(),
            CaptureSourceKind::Window => truncate_label(&target.name, 34),
        };
        let mut caption = row![
            text(title).size(12).color(theme::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
        ]
        .spacing(6)
        .height(CAPTION_HEIGHT)
        .align_y(Alignment::Center);
        if target.kind == CaptureSourceKind::Window {
            caption = caption.push(text(size_label).size(11).color(theme::TEXT_MUTED));
        }

        button(
            column![preview, caption]
                .spacing(CAPTION_GAP)
                .width(Length::Fill),
        )
        .width(Length::Fill)
        .padding(CARD_PADDING)
        .style(theme::share_preview_card(selected))
        .on_press(dialog_msg(ShareDialogMsg::SelectTarget(target.id.clone())))
        .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_that_fit_are_shown_whole_with_16_9_previews() {
        let layout = GridLayout::new(2, 636.0, 800.0);
        assert_eq!(layout.viewport, None);
        let preview_width = (636.0 - GRID_GAP) / 2.0 - 2.0 * CARD_PADDING;
        assert!((layout.preview_height / preview_width - 9.0 / 16.0).abs() < 1e-4);
    }

    #[test]
    fn overflowing_tiles_scroll_with_the_cut_halfway_down_a_row() {
        let layout = GridLayout::new(7, 636.0, 520.0);
        let viewport = layout.viewport.expect("seven windows overflow");
        let (_, card) = GridLayout::tile(636.0 - SCROLLBAR_RESERVE);
        let into_row = viewport % (card + GRID_GAP);
        assert!((into_row - PEEK * card).abs() < 1e-3);
        assert!(viewport <= 520.0 - BELOW_GRID_HEIGHT);
    }
}
