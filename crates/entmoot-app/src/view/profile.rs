//! A voice participant's right-click menu, and the profile card it and the member list open.

use entmoot_proto::wire::{Role, VoiceParticipant};
use iced::widget::{Column, Row, Space, button, column, container, row, slider, text, tooltip};
use iced::{Alignment, Element, Font, Length, Theme};

use super::context_menu::context_area;
use super::icons::{self, Icon};
use super::{avatar, menu_divider, menu_item, modal_close_button, with_tooltip};
use crate::{ConnectedServerState, EntmootApp, MenuPlace, Message, ParticipantMenu, theme};

/// Width of a voice participant's menu.
const MENU_WIDTH: f32 = 220.0;
/// Width of the avatar on a profile card.
const PROFILE_AVATAR_SIZE: f32 = 80.0;
/// Width of the online dot on a profile card's avatar.
const PROFILE_DOT_SIZE: f32 = 20.0;
/// Space around a profile card's content.
const CARD_PADDING: f32 = 20.0;
/// Space between a profile card's sections (header, details, volume, moderation) and the faint
/// lines between them.
const SECTION_SPACING: f32 = 14.0;
/// Width of the labels in front of a profile card's details.
const DETAIL_LABEL_WIDTH: f32 = 72.0;
/// Height of each row of a profile card's details, so they line up as a grid whether they hold
/// text or a control.
const DETAIL_ROW_HEIGHT: f32 = 28.0;

/// What a member with `role` is called.
pub(super) fn role_label(role: i32) -> &'static str {
    match Role::try_from(role).unwrap_or(Role::Member) {
        Role::Owner => "Owner",
        Role::Admin => "Admin",
        Role::Member => "Member",
    }
}

/// The first four and last two bytes of a public key, which tell members apart even when
/// they share a name: `ab12cd34…ef01`.
pub(super) fn short_key(key: &[u8]) -> Option<String> {
    match key {
        [a, b, c, d, .., y, z] if key.len() >= 8 => {
            Some(format!("{a:02x}{b:02x}{c:02x}{d:02x}…{y:02x}{z:02x}"))
        }
        _ => None,
    }
}

impl EntmootApp {
    /// `content`, showing voice participant `user_id` at `place`, opening their menu when
    /// right-clicked.
    pub(super) fn participant_context<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        content: impl Into<Element<'a, Message>>,
        user_id: &'a str,
        place: MenuPlace,
    ) -> Element<'a, Message> {
        let menu = ParticipantMenu {
            user_id: user_id.to_string(),
            place,
        };
        let open = conn.participant_menu.as_ref() == Some(&menu);
        let area = context_area(content, Message::OpenParticipantMenu(menu));
        if open {
            area.menu(
                self.view_participant_menu(conn, user_id),
                Message::CloseParticipantMenu,
            )
            .into()
        } else {
            area.into()
        }
    }

    /// The menu of voice participant `user_id`: their profile, then muting them and how loud
    /// we hear them while they are in our channel, then removing them from voice for Admins
    /// and Owners.
    fn view_participant_menu<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        user_id: &'a str,
    ) -> Element<'a, Message> {
        let mut items = Column::new().spacing(4).push(menu_item(
            Icon::User,
            "View Profile",
            false,
            Some(Message::ShowProfile(Some(user_id.to_string()))),
        ));
        if let Some(track_id) = conn.voice_track_of(user_id) {
            let muted = self.track_mutes.get(&track_id).copied().unwrap_or(false);
            let (icon, label) = if muted {
                (Icon::VolumeX, "Unmute for Me")
            } else {
                (Icon::Volume2, "Mute for Me")
            };
            items = items
                .push(menu_divider())
                .push(menu_item(
                    icon,
                    label,
                    false,
                    Some(Message::ToggleTrackMute(track_id)),
                ))
                .push(container(self.view_track_volume(track_id)).padding([4, 10]));
        }
        if conn.can_kick_from_voice(user_id) {
            items = items.push(menu_divider()).push(menu_item(
                Icon::PhoneOff,
                "Kick from Voice",
                true,
                Some(Message::KickFromVoice(user_id.to_string())),
            ));
        }
        container(items)
            .padding(6)
            .width(MENU_WIDTH)
            .style(theme::menu_style)
            .into()
    }

    /// A labelled slider setting how loud we hear voice track `track_id`, with the level it is
    /// at.
    fn view_track_volume(&self, track_id: u32) -> Element<'_, Message> {
        row![
            text("Volume").size(12).color(theme::TEXT_MUTED),
            self.track_volume_slider(track_id),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into()
    }

    /// A slider setting how loud we hear voice track `track_id`, then the level it is at.
    fn track_volume_slider(&self, track_id: u32) -> Row<'_, Message> {
        let volume = self.track_volumes.get(&track_id).copied().unwrap_or(1.0);
        row![
            slider(0.0..=2.0, volume, move |volume| {
                Message::TrackVolumeChanged { track_id, volume }
            })
            .step(0.05_f32)
            .style(theme::slider_style)
            .on_release(Message::TrackVolumeReleased(track_id)),
            text(format!("{}%", (volume * 100.0).round() as u32))
                .size(11)
                .color(theme::TEXT_MUTED)
                .width(34),
        ]
        .spacing(8)
        .width(Length::Fill)
        .align_y(Alignment::Center)
    }

    /// The profile card of member `user_id`: their avatar, name, role and whether they are
    /// online; the voice channel they are in, their key and the role we may give them; how loud
    /// we hear them while they are in our voice channel; and, at the bottom, removing them from
    /// voice or the server where we may.
    pub(super) fn view_member_profile<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        user_id: &'a str,
    ) -> Element<'a, Message> {
        let close = modal_close_button(Message::ShowProfile(None));
        let Some(user) = conn.users.iter().find(|u| u.id == user_id) else {
            return profile_card(
                row![
                    text("This member left the server.")
                        .size(14)
                        .color(theme::TEXT_MUTED),
                    Space::new().width(Length::Fill),
                    close,
                ]
                .align_y(Alignment::Center),
            );
        };

        let mut standing = format!(
            "{} · {}",
            role_label(user.role),
            if user.online { "Online" } else { "Offline" }
        );
        if user.id == conn.self_user.id {
            standing.push_str(" · You");
        }
        let identity = row![
            avatar::with_presence_dot_on(
                avatar::member_avatar(conn, &user.id, &user.display_name, PROFILE_AVATAR_SIZE),
                PROFILE_AVATAR_SIZE,
                user.online,
                PROFILE_DOT_SIZE,
                theme::BG_CARD,
            ),
            column![
                text(&user.display_name).size(20).color(theme::TEXT_PRIMARY),
                text(standing).size(12).color(theme::TEXT_MUTED),
            ]
            .spacing(4),
        ]
        .spacing(16)
        .align_y(Alignment::Center);
        let header = row![identity, Space::new().width(Length::Fill), close];

        let voice_channel = conn.voice_channel_of(&user.id);
        let voice: Element<'a, Message> = match voice_channel {
            Some(channel) => {
                let mut value = row![
                    icons::icon(Icon::Volume2, 14.0, theme::ICON),
                    text(&channel.name).size(13).color(theme::TEXT_PRIMARY),
                ]
                .spacing(6)
                .align_y(Alignment::Center);
                if let Some(p) = voice_participant(conn, &user.id) {
                    if p.self_muted {
                        value = value.push(icons::icon(Icon::MicOff, 14.0, theme::DANGER_RED));
                    }
                    if p.self_deafened {
                        value =
                            value.push(icons::icon(Icon::HeadphoneOff, 14.0, theme::DANGER_RED));
                    }
                }
                value.into()
            }
            None => text("Not in voice")
                .size(13)
                .color(theme::TEXT_MUTED)
                .into(),
        };
        let mut details = Column::new().spacing(4).push(detail_row("VOICE", voice));
        if let Some(key) = short_key(&user.public_key) {
            details = details.push(detail_row("KEY", copyable_key(key, &user.public_key)));
        }
        let roles = conn.assignable_roles(&user.id);
        if !roles.is_empty() {
            details = details.push(detail_row("ROLE", role_picker(&user.id, user.role, roles)));
        }

        let mut body = Column::new()
            .spacing(SECTION_SPACING)
            .push(header)
            .push(section_divider())
            .push(details);

        if let Some(track_id) = conn.voice_track_of(&user.id) {
            let muted = self.track_mutes.get(&track_id).copied().unwrap_or(false);
            let (icon, color, tip) = if muted {
                (Icon::VolumeX, theme::DANGER_RED, "Unmute for Me")
            } else {
                (Icon::Volume2, theme::ICON, "Mute for Me")
            };
            let toggle = button(icons::icon(icon, 16.0, color))
                .padding(6)
                .style(theme::icon_button(muted))
                .on_press(Message::ToggleTrackMute(track_id));
            body = body.push(section_divider()).push(detail_row(
                "VOLUME",
                row![
                    with_tooltip(toggle, tip, tooltip::Position::Top),
                    self.track_volume_slider(track_id),
                ]
                .spacing(10)
                .align_y(Alignment::Center)
                .into(),
            ));
        }

        let mut moderation = Row::new().spacing(8).align_y(Alignment::Center);
        let mut moderates = false;
        if voice_channel.is_some() && conn.can_kick_from_voice(&user.id) {
            moderation = moderation.push(moderation_button(
                "Kick from Voice",
                theme::ghost_warn_button,
                Message::KickFromVoice(user.id.clone()),
            ));
            moderates = true;
        }
        if conn.can_manage_member(&user.id) {
            for (label, ban) in [("Remove from Server", false), ("Ban", true)] {
                moderation = moderation.push(moderation_button(
                    label,
                    theme::ghost_danger_button,
                    Message::AskRemoveMember {
                        user_id: user.id.clone(),
                        ban,
                    },
                ));
            }
            moderates = true;
        }
        if moderates {
            body = body.push(section_divider()).push(moderation);
        }
        profile_card(body)
    }
}

/// A segmented control giving member `user_id`, who has `current` role, one of `roles`.
pub(super) fn role_picker<'a>(
    user_id: &'a str,
    current: i32,
    roles: &[Role],
) -> Element<'a, Message> {
    let mut bar = Row::new().spacing(2);
    for &role in roles {
        let selected = role as i32 == current;
        let mut segment = button(text(role_label(role as i32)).size(12))
            .padding([4, 12])
            .style(theme::segment_button(selected));
        if !selected {
            segment = segment.on_press(Message::SetMemberRole {
                user_id: user_id.to_string(),
                role,
            });
        }
        bar = bar.push(segment);
    }
    container(bar)
        .padding(2)
        .style(theme::segmented_bar_style)
        .into()
}

/// The card a profile is shown on, raised over the dimmed window.
fn profile_card<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content)
        .padding(CARD_PADDING)
        .width(Length::Fill)
        .max_width(380)
        .style(theme::elevated_card_style)
        .into()
}

/// A faint line between a profile card's sections.
fn section_divider<'a>() -> Element<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(1)
        .style(theme::divider_style)
        .into()
}

/// A profile detail: `label` in a column of its own, then `value`, in a row as tall as the
/// others so the details line up as a grid.
fn detail_row<'a>(label: &'a str, value: Element<'a, Message>) -> Element<'a, Message> {
    row![
        text(label)
            .size(11)
            .color(theme::TEXT_MUTED)
            .width(DETAIL_LABEL_WIDTH),
        value,
    ]
    .height(DETAIL_ROW_HEIGHT)
    .align_y(Alignment::Center)
    .into()
}

/// A member's shortened key `short`, copying their whole `public_key` as hex when clicked.
fn copyable_key<'a>(short: String, public_key: &[u8]) -> Element<'a, Message> {
    let full: String = public_key.iter().map(|b| format!("{b:02x}")).collect();
    let key = button(
        row![
            text(short).size(12).font(Font::MONOSPACE),
            icons::icon(Icon::Copy, 12.0, theme::TEXT_MUTED),
        ]
        .spacing(6)
        .align_y(Alignment::Center),
    )
    .padding(0)
    .style(theme::copyable_text_button)
    .on_press(Message::CopyMemberKey(full));
    with_tooltip(key, "Copy full key", tooltip::Position::Top)
}

/// A compact ghost button for a moderation action, tinted by `style` while hovered.
pub(super) fn moderation_button<'a>(
    label: &'a str,
    style: fn(&Theme, button::Status) -> button::Style,
    on_press: Message,
) -> Element<'a, Message> {
    button(text(label).size(12))
        .padding([6, 10])
        .style(style)
        .on_press(on_press)
        .into()
}

/// `user_id` as a participant of the voice channel they are in, for their mute and deafen
/// state.
fn voice_participant<'a>(
    conn: &'a ConnectedServerState,
    user_id: &str,
) -> Option<&'a VoiceParticipant> {
    conn.voice_participants
        .iter()
        .chain(conn.voice_channel_participants.values().flatten())
        .find(|p| p.user_id == user_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_shortened_to_their_ends() {
        let key: Vec<u8> = (0..32).collect();
        assert_eq!(short_key(&key).as_deref(), Some("00010203…1e1f"));
        assert_eq!(short_key(&[1, 2, 3]), None);
    }
}
