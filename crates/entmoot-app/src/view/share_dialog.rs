//! Modal dialog letting the user pick a screen/window (with live preview thumbnails on Windows)
//! and stream audio before sharing.

use entmoot_client_core::{CaptureSourceKind, CaptureTargetInfo};
use iced::widget::{
    Column, Row, Space, button, column, container, image, pick_list, row, rule, scrollable, text,
};
use iced::{Alignment, ContentFit, Element, Length};

use crate::share_dialog::{ShareDialog, ShareDialogMsg, ShareTab, truncate_label};
use crate::{EntmootApp, Message, theme};

fn dialog_msg(msg: ShareDialogMsg) -> Message {
    Message::ShareDialog(msg)
}

fn section_label(label: &str) -> Element<'_, Message> {
    text(label).size(11).color(theme::TEXT_MUTED).into()
}

impl EntmootApp {
    pub(super) fn view_share_dialog<'a>(&'a self, dialog: &'a ShareDialog) -> Element<'a, Message> {
        let mut body = Column::new().spacing(12).push(
            row![
                text("Share Screen").size(20).color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                button(text("Refresh").size(12))
                    .padding([4, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(dialog_msg(ShareDialogMsg::Refresh)),
            ]
            .align_y(Alignment::Center),
        );

        let has_targets = !self.capture_targets.is_empty();
        if has_targets {
            let screen_count = self
                .capture_targets
                .iter()
                .filter(|t| t.kind == CaptureSourceKind::Monitor)
                .count();
            let window_count = self
                .capture_targets
                .iter()
                .filter(|t| t.kind == CaptureSourceKind::Window)
                .count();

            let tab_btn = |label: String, tab: ShareTab| {
                button(text(label).size(13))
                    .padding([6, 14])
                    .style(theme::toggle_button(false, dialog.tab == tab))
                    .on_press(dialog_msg(ShareDialogMsg::Tab(tab)))
            };

            body = body.push(
                row![
                    tab_btn(format!("Screens ({screen_count})"), ShareTab::Screens),
                    tab_btn(format!("Windows ({window_count})"), ShareTab::Windows),
                ]
                .spacing(8),
            );

            let tab_targets: Vec<&CaptureTargetInfo> = self
                .capture_targets
                .iter()
                .filter(|t| t.kind == dialog.tab.kind())
                .collect();

            let mut grid = Column::new().spacing(10).width(Length::Fill);
            if tab_targets.is_empty() {
                let empty_msg = match dialog.tab {
                    ShareTab::Screens => "No displays found.",
                    ShareTab::Windows => "No shareable windows found.",
                };
                grid = grid.push(text(empty_msg).size(12).color(theme::TEXT_MUTED));
            } else {
                for pair in tab_targets.chunks(2) {
                    let mut grid_row = Row::new().spacing(10).width(Length::Fill);
                    for target in pair {
                        grid_row = grid_row.push(self.view_share_target_card(dialog, target));
                    }
                    if pair.len() == 1 {
                        grid_row = grid_row.push(Space::new().width(Length::Fill));
                    }
                    grid = grid.push(grid_row);
                }
            }

            body = body.push(
                container(scrollable(grid).width(Length::Fill))
                    .max_height(360)
                    .width(Length::Fill),
            );
        } else {
            let note = if self.screen_source_remembered && !dialog.choose_new_source {
                "Your last shared screen or window will be reused automatically."
            } else {
                "Your system will ask which screen or window to share after you click Start Sharing."
            };
            body = body.push(text(note).size(13).color(theme::TEXT_MUTED));
            if self.screen_source_remembered {
                body = body.push(
                    button(text("Pick a different screen or window").size(12))
                        .padding([5, 10])
                        .style(theme::toggle_button(false, dialog.choose_new_source))
                        .on_press(dialog_msg(ShareDialogMsg::ToggleChooseNewSource)),
                );
            }
        }

        let audio_opts = dialog.audio_options(&self.capture_targets, &self.app_audio_sources);
        let selected_audio =
            dialog.selected_audio_option(&self.capture_targets, &self.app_audio_sources);

        body = body
            .push(rule::horizontal(1))
            .push(section_label("STREAM AUDIO"))
            .push(
                pick_list(audio_opts, Some(selected_audio), |opt| {
                    dialog_msg(ShareDialogMsg::SelectAudio(opt))
                })
                .width(Length::Fill),
            );

        let res_label = match self.screen_quality.max_height {
            0 => "Source".to_string(),
            2160 => "4K".to_string(),
            h => format!("{h}p"),
        };
        let quality_summary = format!(
            "{res_label}  •  {} fps  •  {:.1} Mbps  (change in Settings)",
            self.screen_quality.fps,
            f64::from(self.screen_quality.bitrate_kbps) / 1000.0
        );
        body = body.push(
            row![
                button(text("Include Cursor").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, dialog.include_cursor))
                    .on_press(dialog_msg(ShareDialogMsg::ToggleCursor)),
                Space::new().width(Length::Fill),
                text(quality_summary).size(11).color(theme::TEXT_MUTED),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        );

        let mut start_btn = button(text("Start Sharing").size(13))
            .padding([7, 16])
            .style(theme::toggle_button(false, true));
        if dialog.can_start(&self.capture_targets) {
            start_btn = start_btn.on_press(dialog_msg(ShareDialogMsg::Start));
        }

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

    /// One clickable preview tile representing a display monitor or application window.
    fn view_share_target_card<'a>(
        &'a self,
        dialog: &'a ShareDialog,
        target: &'a CaptureTargetInfo,
    ) -> Element<'a, Message> {
        let selected = dialog.selected_target_id.as_deref() == Some(target.id.as_str());
        let size_label = format!("{}×{}", target.width, target.height);

        let preview: Element<'a, Message> = match self.capture_thumbnails.get(&target.id) {
            Some(handle) => container(
                image(handle.clone())
                    .content_fit(ContentFit::Contain)
                    .width(Length::Fill)
                    .height(Length::Fill),
            )
            .center_x(Length::Fill)
            .center_y(140)
            .style(theme::video_tile_style)
            .into(),
            None => container(text(size_label.clone()).size(12).color(theme::TEXT_MUTED))
                .center_x(Length::Fill)
                .center_y(140)
                .style(theme::image_placeholder_style)
                .into(),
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
        .align_y(Alignment::Center);
        if target.kind == CaptureSourceKind::Window {
            caption = caption.push(text(size_label).size(11).color(theme::TEXT_MUTED));
        }

        button(column![preview, caption].spacing(8).width(Length::Fill))
            .width(Length::Fill)
            .padding(8)
            .style(theme::share_preview_card(selected))
            .on_press(dialog_msg(ShareDialogMsg::SelectTarget(target.id.clone())))
            .into()
    }
}
