//! Admin dialogs: confirming that a member is removed or banned, and the Invites & Bans dialog
//! listing the server's usable invites and its bans.

use std::time::{SystemTime, UNIX_EPOCH};

use entmoot_client_core::ListedInvite;
use entmoot_proto::wire::BanInfo;
use iced::widget::{Column, Row, Space, button, column, container, row, scrollable, text, tooltip};
use iced::{Alignment, Element, Font, Length};

use super::icons::{self, Icon};
use super::profile::{role_label, short_key};
use super::{avatar, modal_close_button, with_tooltip};
use crate::chat::format_timestamp_ms;
use crate::{
    AdminDialog, AdminTab, ConfirmRemoval, ConnectedServerState, EntmootApp, Message, theme,
};

/// Height of the Invites & Bans dialog's list, whichever tab is shown and however long the
/// list: it scrolls past this, so switching tabs never resizes the dialog.
const ADMIN_LIST_HEIGHT: f32 = 340.0;
/// Width of the icon over an empty list.
const EMPTY_ICON_SIZE: f32 = 32.0;
/// Width of a banned person's avatar in the ban list.
const BAN_AVATAR_SIZE: f32 = 32.0;

impl EntmootApp {
    /// Asks to confirm that the member in `confirm` is removed, or banned, from the server.
    pub(super) fn view_remove_member_dialog<'a>(
        conn: &'a ConnectedServerState,
        confirm: &'a ConfirmRemoval,
    ) -> Element<'a, Message> {
        let name = conn
            .users
            .iter()
            .find(|u| u.id == confirm.user_id)
            .map_or("this member", |u| u.display_name.as_str());
        let (title, explanation, action) = if confirm.ban {
            (
                format!("Ban {name}?"),
                "They are removed from the server, and no invite lets them back in until the ban \
                 is lifted in Invites & Bans. Their messages stay.",
                "Ban",
            )
        } else {
            (
                format!("Remove {name}?"),
                "They stop being a member, and the server is removed from their list. Their \
                 messages stay. A new invite brings them back.",
                "Remove",
            )
        };
        let mut confirm_button = button(text(action).size(13))
            .padding([7, 16])
            .style(theme::toggle_button(true, false));
        if conn.can_manage_member(&confirm.user_id) {
            confirm_button = confirm_button.on_press(Message::ConfirmRemoveMember);
        }
        let body = column![
            text(title).size(20).color(theme::TEXT_PRIMARY),
            text(explanation).size(13).color(theme::TEXT_MUTED),
            Space::new().height(4),
            row![
                Space::new().width(Length::Fill),
                button(text("Cancel").size(13))
                    .padding([7, 16])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::CancelRemoveMember),
                confirm_button,
            ]
            .spacing(8),
        ]
        .spacing(10);
        container(body)
            .padding(22)
            .width(Length::Fill)
            .max_width(420)
            .style(theme::card_style)
            .into()
    }

    /// The Invites & Bans dialog: who can still join with an invite, and who is banned.
    pub(super) fn view_admin_dialog<'a>(
        conn: &'a ConnectedServerState,
        dialog: &'a AdminDialog,
    ) -> Element<'a, Message> {
        let count = |n: Option<usize>| n.map_or(String::new(), |n| format!(" ({n})"));
        let tabs = [
            (
                AdminTab::Invites,
                format!("Invites{}", count(dialog.invites.as_ref().map(Vec::len))),
            ),
            (
                AdminTab::Bans,
                format!("Bans{}", count(dialog.bans.as_ref().map(Vec::len))),
            ),
        ];
        let mut bar = Row::new().spacing(2);
        for (tab, label) in tabs {
            bar = bar.push(
                button(text(label).size(13))
                    .padding([4, 12])
                    .style(theme::segment_button(tab == dialog.tab))
                    .on_press(Message::ShowAdminTab(tab)),
            );
        }

        let mut tab_row = row![
            container(bar).padding(2).style(theme::segmented_bar_style),
            Space::new().width(Length::Fill),
        ]
        .align_y(Alignment::Center);
        if dialog.tab == AdminTab::Invites {
            let new_invite = button(
                row![
                    icons::icon(Icon::Plus, 14.0, theme::ICON),
                    text("New Invite").size(12),
                ]
                .spacing(4)
                .align_y(Alignment::Center),
            )
            .padding([4, 10])
            .style(theme::subtle_action_button)
            .on_press(Message::CreateInvitePressed);
            tab_row = tab_row.push(with_tooltip(
                new_invite,
                "A Member invite for 5 uses within 24 hours",
                tooltip::Position::Top,
            ));
        }

        let list = match dialog.tab {
            AdminTab::Invites => invite_list(conn, dialog.invites.as_deref()),
            AdminTab::Bans => ban_list(conn, dialog.bans.as_deref()),
        };
        let header = row![
            column![
                text("Invites & Bans").size(20).color(theme::TEXT_PRIMARY),
                text(format!(
                    "Who can still join {} with an invite, and who never can.",
                    conn.server_name
                ))
                .size(13)
                .color(theme::TEXT_MUTED),
            ]
            .spacing(4),
            Space::new().width(Length::Fill),
            modal_close_button(Message::ShowAdminDialog(false)),
        ];
        let body = column![
            header,
            tab_row,
            container(list)
                .width(Length::Fill)
                .height(ADMIN_LIST_HEIGHT),
        ]
        .spacing(14);
        container(body)
            .padding(22)
            .width(Length::Fill)
            .max_width(560)
            .style(theme::elevated_card_style)
            .into()
    }
}

/// The usable invites, newest first, each with buttons copying and revoking it; `None` while
/// loading.
fn invite_list<'a>(
    conn: &'a ConnectedServerState,
    invites: Option<&'a [ListedInvite]>,
) -> Element<'a, Message> {
    let Some(invites) = invites else {
        return empty_state(None, "Loading invites…");
    };
    if invites.is_empty() {
        return empty_state(
            Some(Icon::UserPlus),
            "No invite can be used right now. New Invite makes one.",
        );
    }
    let now = now_ms();
    let mut list = Column::new().spacing(8);
    for invite in invites {
        let info = &invite.info;
        let code: String = info.code.chars().take(8).collect();
        let creator = match &info.created_by_user_id {
            Some(id) => format!("Created by {}", member_name(conn, id)),
            None => "Created by the server".to_string(),
        };
        let details = column![
            row![
                text(format!("{} invite", role_label(info.role)))
                    .size(13)
                    .color(theme::TEXT_PRIMARY),
                text(format!("{code}…"))
                    .size(12)
                    .font(Font::MONOSPACE)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
            text(format!(
                "{} · {}",
                uses_text(info.uses, info.max_uses),
                expiry_text(info.expires_at_ms, now)
            ))
            .size(12)
            .color(theme::TEXT_MUTED),
            text(creator).size(12).color(theme::TEXT_MUTED),
        ]
        .spacing(3);
        list = list.push(list_row(
            row![
                details,
                Space::new().width(Length::Fill),
                button(text("Copy").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::CopyListedInvite(invite.uri.to_string())),
                button(text("Revoke").size(12))
                    .padding([5, 10])
                    .style(theme::soft_danger_button)
                    .on_press(Message::RevokeInvite(info.code.clone())),
            ]
            .spacing(8)
            .align_y(Alignment::Center),
        ));
    }
    scrollable(list).height(Length::Fill).into()
}

/// The people banned, each with a button lifting the ban; `None` while loading.
fn ban_list<'a>(
    conn: &'a ConnectedServerState,
    bans: Option<&'a [BanInfo]>,
) -> Element<'a, Message> {
    let Some(bans) = bans else {
        return empty_state(None, "Loading bans…");
    };
    if bans.is_empty() {
        return empty_state(Some(Icon::Shield), "Nobody is banned.");
    }
    let mut list = Column::new().spacing(8);
    for ban in bans {
        let mut name = row![text(&ban.display_name).size(13).color(theme::TEXT_PRIMARY)]
            .spacing(8)
            .align_y(Alignment::Center);
        if let Some(key) = short_key(&ban.public_key) {
            name = name.push(
                text(key)
                    .size(12)
                    .font(Font::MONOSPACE)
                    .color(theme::TEXT_MUTED),
            );
        }
        let by = match &ban.banned_by_user_id {
            Some(id) => format!("Banned by {}", member_name(conn, id)),
            None => "Banned".to_string(),
        };
        list = list.push(list_row(
            row![
                avatar::member_avatar(conn, &ban.user_id, &ban.display_name, BAN_AVATAR_SIZE),
                column![
                    name,
                    text(format!("{by} · {}", format_timestamp_ms(ban.banned_at_ms)))
                        .size(12)
                        .color(theme::TEXT_MUTED),
                ]
                .spacing(3),
                Space::new().width(Length::Fill),
                button(text("Unban").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::Unban(ban.user_id.clone())),
            ]
            .spacing(10)
            .align_y(Alignment::Center),
        ));
    }
    scrollable(list).height(Length::Fill).into()
}

/// One invite or ban in the Invites & Bans dialog.
fn list_row<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(content)
        .padding([10, 12])
        .width(Length::Fill)
        .style(theme::message_card_style)
        .into()
}

/// What an empty or loading list shows in its place: `note`, under a faint `icon` if any,
/// centred.
fn empty_state<'a>(icon: Option<Icon>, note: &'a str) -> Element<'a, Message> {
    let mut content = Column::new().spacing(10).align_x(Alignment::Center);
    if let Some(icon) = icon {
        content = content.push(icons::icon(icon, EMPTY_ICON_SIZE, theme::TEXT_HINT));
    }
    container(content.push(text(note).size(13).color(theme::TEXT_MUTED)))
        .center(Length::Fill)
        .into()
}

/// The name of member `user_id`, or a stand-in once they are no member.
fn member_name<'a>(conn: &'a ConnectedServerState, user_id: &str) -> &'a str {
    conn.users
        .iter()
        .find(|u| u.id == user_id)
        .map_or("a former member", |u| u.display_name.as_str())
}

/// How much of an invite allowing `max_uses` uses (`0` = any number) is used.
fn uses_text(uses: u32, max_uses: u32) -> String {
    match max_uses {
        0 => format!("{uses} used, no limit"),
        1 => format!("{uses} of 1 use"),
        _ => format!("{uses} of {max_uses} uses"),
    }
}

/// When an invite expiring at `expires_at_ms` does, as seen at `now_ms`.
fn expiry_text(expires_at_ms: Option<i64>, now_ms: i64) -> String {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let Some(at) = expires_at_ms else {
        return "never expires".to_string();
    };
    let left = at.saturating_sub(now_ms);
    if left < HOUR {
        format!("expires in {} min", (left / MINUTE).max(1))
    } else if left < 2 * DAY {
        format!("expires in {} h", left / HOUR)
    } else {
        format!("expires in {} days", left / DAY)
    }
}

/// The current time in Unix milliseconds.
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_uses_and_expiry_read_naturally() {
        assert_eq!(uses_text(3, 0), "3 used, no limit");
        assert_eq!(uses_text(0, 1), "0 of 1 use");
        assert_eq!(uses_text(2, 5), "2 of 5 uses");

        let hour = 3_600_000;
        assert_eq!(expiry_text(None, 0), "never expires");
        assert_eq!(expiry_text(Some(10_000), 0), "expires in 1 min");
        assert_eq!(
            expiry_text(Some(23 * hour + 59 * 60_000), 0),
            "expires in 23 h"
        );
        assert_eq!(expiry_text(Some(47 * hour), 0), "expires in 47 h");
        assert_eq!(expiry_text(Some(7 * 24 * hour), 0), "expires in 7 days");
    }
}
