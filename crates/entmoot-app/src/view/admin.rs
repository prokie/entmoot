//! Admin dialogs: confirming that a member is removed or banned from the server, or made an
//! Owner.

use entmoot_proto::wire::Role;
use iced::widget::{Space, button, column, container, row, text};
use iced::{Element, Length};

use crate::{ConfirmRemoval, ConnectedServerState, EntmootApp, Message, theme};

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
                 is lifted in Server Settings → Invites & Bans. Their messages stay.",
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
        confirm_dialog(body)
    }

    /// Asks to confirm that member `user_id` is made an Owner, who may do anything we may.
    pub(super) fn view_make_owner_dialog<'a>(
        conn: &'a ConnectedServerState,
        user_id: &'a str,
    ) -> Element<'a, Message> {
        let name = conn
            .users
            .iter()
            .find(|u| u.id == user_id)
            .map_or("this member", |u| u.display_name.as_str());
        let mut confirm_button = button(text("Make Owner").size(13))
            .padding([7, 16])
            .style(theme::toggle_button(true, false));
        if conn.assignable_roles(user_id).contains(&Role::Owner) {
            confirm_button = confirm_button.on_press(Message::ConfirmMakeOwner);
        }
        let body = column![
            text(format!("Make {name} an Owner?"))
                .size(20)
                .color(theme::TEXT_PRIMARY),
            text(format!(
                "They can do everything you can on {}, including changing your role or removing \
                 you from the server.",
                conn.server_name
            ))
            .size(13)
            .color(theme::TEXT_MUTED),
            Space::new().height(4),
            row![
                Space::new().width(Length::Fill),
                button(text("Cancel").size(13))
                    .padding([7, 16])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::CancelMakeOwner),
                confirm_button,
            ]
            .spacing(8),
        ]
        .spacing(10);
        confirm_dialog(body)
    }
}

/// The card a confirmation dialog's `body` is shown on.
fn confirm_dialog<'a>(body: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    container(body)
        .padding(22)
        .width(Length::Fill)
        .max_width(420)
        .style(theme::card_style)
        .into()
}
