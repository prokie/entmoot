//! Modal dialog creating a channel, or renaming, re-capping, moving and deleting one, or making
//! a voice channel the AFK channel.

use entmoot_proto::wire::ChannelKind;
use iced::widget::{Column, Row, Space, button, column, container, row, rule, text, text_input};
use iced::{Alignment, Element, Length};

use crate::channel_dialog::{
    AFK_TIMEOUT_PRESETS_SECS, BITRATE_CAP_PRESETS_KBPS, ChannelDialog, ChannelDialogMode,
    ChannelDialogMsg,
};
use crate::{CHANNEL_NAME_INPUT_ID, ConnectedServerState, EntmootApp, Message, theme};

fn dialog_msg(msg: ChannelDialogMsg) -> Message {
    Message::ChannelDialog(msg)
}

fn section_label(label: &str) -> Element<'_, Message> {
    text(label).size(11).color(theme::TEXT_MUTED).into()
}

/// An AFK timeout as a preset button shows it: "Off", "5 min", "1 hour".
pub(crate) fn afk_timeout_label(secs: u32) -> String {
    match secs {
        0 => "Off".to_string(),
        s if s % 3600 == 0 => match s / 3600 {
            1 => "1 hour".to_string(),
            h => format!("{h} hours"),
        },
        s if s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{s} s"),
    }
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

        if let Some(channel) = editing
            && is_voice
        {
            body = body.push(view_afk_timeout(conn, &channel.id, dialog.afk_timeout_secs));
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

/// Presets making voice channel `channel_id` the AFK channel, with what picking one does.
fn view_afk_timeout<'a>(
    conn: &'a ConnectedServerState,
    channel_id: &str,
    picked: u32,
) -> Element<'a, Message> {
    let mut presets: Vec<u32> = AFK_TIMEOUT_PRESETS_SECS.to_vec();
    if !presets.contains(&picked) {
        // Set to something the presets do not offer, for example by another client.
        presets.push(picked);
        presets.sort_unstable();
    }
    let mut buttons = Row::new().spacing(6);
    for secs in presets {
        buttons = buttons.push(
            button(text(afk_timeout_label(secs)).size(12))
                .padding([4, 9])
                .style(theme::toggle_button(false, picked == secs))
                .on_press(dialog_msg(ChannelDialogMsg::AfkTimeout(secs))),
        );
    }
    let other_afk = conn
        .channels
        .iter()
        .find(|c| c.afk_timeout_secs > 0 && c.id != channel_id);
    let note = match other_afk {
        Some(other) if picked > 0 => format!(
            "Replaces {} as the AFK channel. Members who do not speak for this long are moved here.",
            other.name
        ),
        _ if picked > 0 => "Members who do not speak for this long are moved here.".to_string(),
        Some(other) => format!("{} is the AFK channel.", other.name),
        None => "Pick a time to move members here after they stop speaking.".to_string(),
    };
    column![
        section_label("AFK CHANNEL"),
        buttons,
        text(note).size(11).color(theme::TEXT_MUTED),
    ]
    .spacing(6)
    .into()
}
