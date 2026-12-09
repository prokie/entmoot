//! Modal dialog creating a channel, or renaming, re-capping, moving and deleting one.

use entmoot_proto::wire::ChannelKind;
use iced::widget::{
    Column, Row, Space, button, center, column, container, mouse_area, opaque, row, rule, stack,
    text, text_input,
};
use iced::{Alignment, Element, Length};

use crate::channel_dialog::{
    BITRATE_CAP_PRESETS_KBPS, ChannelDialog, ChannelDialogMode, ChannelDialogMsg,
};
use crate::{CHANNEL_NAME_INPUT_ID, ConnectedServerState, EntmootApp, Message, theme};

/// Shows `dialog` centered over `base`, which is dimmed and closes the dialog when clicked.
pub(super) fn modal<'a>(
    base: Element<'a, Message>,
    dialog: Element<'a, Message>,
) -> Element<'a, Message> {
    let backdrop = mouse_area(
        center(opaque(dialog))
            .padding(24)
            .style(theme::modal_backdrop_style),
    )
    .on_press(Message::ChannelDialog(ChannelDialogMsg::Close));
    stack![base, opaque(backdrop)].into()
}

fn dialog_msg(msg: ChannelDialogMsg) -> Message {
    Message::ChannelDialog(msg)
}

fn section_label(label: &str) -> Element<'_, Message> {
    text(label).size(11).color(theme::TEXT_MUTED).into()
}

impl EntmootApp {
    pub(super) fn view_channel_dialog<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        dialog: &'a ChannelDialog,
    ) -> Element<'a, Message> {
        let is_voice = dialog.kind == ChannelKind::ChannelVoice;
        let editing = conn
            .channels
            .iter()
            .find(|c| dialog.editing_channel_id() == Some(c.id.as_str()));

        let title = match editing {
            None => "Create Channel".to_string(),
            Some(ch) if is_voice => format!("{} Settings", ch.name),
            Some(ch) => format!("# {} Settings", ch.name),
        };
        let mut body = Column::new()
            .spacing(10)
            .push(text(title).size(20).color(theme::TEXT_PRIMARY));

        if dialog.mode == ChannelDialogMode::Create {
            let kind_button = |label, kind| {
                button(text(label).size(13))
                    .padding([6, 14])
                    .style(theme::toggle_button(false, dialog.kind == kind))
                    .on_press(dialog_msg(ChannelDialogMsg::Kind(kind)))
            };
            body = body.push(section_label("CHANNEL TYPE")).push(
                row![
                    kind_button("# Text", ChannelKind::ChannelText),
                    kind_button("Voice", ChannelKind::ChannelVoice),
                ]
                .spacing(6),
            );
        }

        body = body.push(section_label("CHANNEL NAME")).push(
            text_input(
                if is_voice { "Lounge" } else { "new-channel" },
                &dialog.name,
            )
            .id(CHANNEL_NAME_INPUT_ID)
            .on_input(|name| dialog_msg(ChannelDialogMsg::Name(name)))
            .on_submit(dialog_msg(ChannelDialogMsg::Submit))
            .padding(10),
        );
        if let Some(err) = dialog.name_error() {
            body = body.push(text(err).size(12).color(theme::DANGER_RED));
        }

        if is_voice {
            let mut presets = Row::new().spacing(6);
            for kbps in BITRATE_CAP_PRESETS_KBPS {
                presets = presets.push(
                    button(text(format!("{kbps}k")).size(12))
                        .padding([4, 9])
                        .style(theme::toggle_button(false, dialog.bitrate_cap_kbps == kbps))
                        .on_press(dialog_msg(ChannelDialogMsg::BitrateCap(kbps))),
                );
            }
            body = body
                .push(section_label("VOICE BITRATE CAP"))
                .push(presets)
                .push(
                    text("Everyone here sends voice at this bitrate or below.")
                        .size(11)
                        .color(theme::TEXT_MUTED),
                );
        }

        if let Some(channel) = editing {
            body = body.push(self.view_channel_position(conn, &channel.id, dialog.kind));
        }

        let submit_label = match dialog.mode {
            ChannelDialogMode::Create => "Create",
            ChannelDialogMode::Edit { .. } => "Save",
        };
        let mut submit = button(text(submit_label).size(13))
            .padding([7, 16])
            .style(theme::toggle_button(false, true));
        if dialog.can_submit() {
            submit = submit.on_press(dialog_msg(ChannelDialogMsg::Submit));
        }
        body = body.push(Space::new().height(4)).push(
            row![
                Space::new().width(Length::Fill),
                button(text("Cancel").size(13))
                    .padding([7, 16])
                    .style(theme::toggle_button(false, false))
                    .on_press(dialog_msg(ChannelDialogMsg::Close)),
                submit,
            ]
            .spacing(8),
        );

        if let Some(channel) = editing {
            body = body
                .push(rule::horizontal(1))
                .push(if dialog.confirm_delete {
                    let warning = if is_voice {
                        format!("Delete {}? Anyone in it is disconnected.", channel.name)
                    } else {
                        format!(
                            "Delete # {} and all of its messages? This cannot be undone.",
                            channel.name
                        )
                    };
                    Element::from(
                        column![
                            text(warning).size(13).color(theme::TEXT_PRIMARY),
                            row![
                                Space::new().width(Length::Fill),
                                button(text("Keep Channel").size(13))
                                    .padding([7, 16])
                                    .style(theme::toggle_button(false, false))
                                    .on_press(dialog_msg(ChannelDialogMsg::ArmDelete(false))),
                                button(text("Delete").size(13))
                                    .padding([7, 16])
                                    .style(theme::toggle_button(true, false))
                                    .on_press(dialog_msg(ChannelDialogMsg::ConfirmDelete)),
                            ]
                            .spacing(8),
                        ]
                        .spacing(10),
                    )
                } else {
                    row![
                        Space::new().width(Length::Fill),
                        button(text("Delete Channel").size(13))
                            .padding([7, 16])
                            .style(theme::toggle_button(true, false))
                            .on_press(dialog_msg(ChannelDialogMsg::ArmDelete(true))),
                    ]
                    .into()
                });
        }

        container(body)
            .padding(22)
            .width(Length::Fill)
            .max_width(460)
            .style(theme::card_style)
            .into()
    }

    /// Where `channel_id` sits among channels of `kind`, with buttons moving it a step.
    fn view_channel_position<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        channel_id: &str,
        kind: ChannelKind,
    ) -> Element<'a, Message> {
        let siblings: Vec<&str> = conn
            .channels
            .iter()
            .filter(|c| c.kind == kind as i32)
            .map(|c| c.id.as_str())
            .collect();
        let index = siblings
            .iter()
            .position(|id| *id == channel_id)
            .unwrap_or(0);
        let kind_label = match kind {
            ChannelKind::ChannelText => "text",
            ChannelKind::ChannelVoice => "voice",
        };
        let move_button = |label, target: Option<usize>| {
            let mut b = button(text(label).size(12))
                .padding([4, 10])
                .style(theme::toggle_button(false, false));
            if let Some(target) = target {
                b = b.on_press(dialog_msg(ChannelDialogMsg::Move(target as u32)));
            }
            b
        };
        column![
            section_label("POSITION"),
            row![
                text(format!(
                    "{} of {} {kind_label} channels",
                    index + 1,
                    siblings.len()
                ))
                .size(13)
                .color(theme::TEXT_PRIMARY),
                Space::new().width(Length::Fill),
                move_button("Move Up", index.checked_sub(1)),
                move_button("Move Down", Some(index + 1).filter(|i| *i < siblings.len())),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        ]
        .spacing(6)
        .into()
    }
}
