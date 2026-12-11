//! Server dropdown menu, join/saved-server panel, and leave/remove confirmation dialogs.

use entmoot_client_core::SavedServer;
use iced::widget::{Row, Space, button, column, container, image, row, text, text_input, tooltip};
use iced::{Alignment, Element, Font, Length};

use super::icons::{self, Icon};
use super::{SIDEBAR_PADDING, SIDEBAR_WIDTH, menu_divider, menu_item, with_tooltip};
use crate::{ConnectedServerState, EntmootApp, Message, theme};

impl EntmootApp {
    /// The menu under the sidebar's server name: the server's address, connection state and
    /// TLS fingerprint (copied when clicked), then invite, the Invites & Bans dialog for Admins
    /// and Owners, disconnect and leave.
    pub(super) fn view_server_menu<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Element<'a, Message> {
        let reconnecting = conn.reconnect_attempt.is_some();
        let status = if reconnecting {
            text("Reconnecting…").color(theme::WARN_AMBER)
        } else {
            text("Connected").color(theme::SPEAKING_GREEN)
        };
        let fingerprint = conn.fingerprint.to_colon_hex();
        let fingerprint = button(
            row![
                icons::icon(Icon::Lock, 11.0, theme::TEXT_MUTED),
                text(format!("{}…", &fingerprint[..fingerprint.len().min(17)]))
                    .size(11)
                    .font(Font::MONOSPACE),
                icons::icon(Icon::Copy, 11.0, theme::TEXT_MUTED),
            ]
            .spacing(5)
            .align_y(Alignment::Center),
        )
        .padding(0)
        .style(theme::copyable_text_button)
        .on_press(Message::CopyServerFingerprint);
        let server_badge: Element<'_, Message> =
            if let Some(handle) = self.server_avatars.get(&(conn.host.clone(), conn.port)) {
                image(handle.clone())
                    .width(32)
                    .height(32)
                    .border_radius(8.0)
                    .into()
            } else {
                icons::icon(Icon::Server, 16.0, theme::TEXT_MUTED).into()
            };
        let details = row![
            server_badge,
            column![
                text(format!("{}:{}", conn.host, conn.port))
                    .size(12)
                    .color(theme::TEXT_PRIMARY),
                status.size(11),
                Space::new().height(2),
                with_tooltip(
                    fingerprint,
                    "TLS fingerprint: click to copy",
                    tooltip::Position::Bottom
                ),
            ]
            .spacing(1),
        ]
        .spacing(10)
        .align_y(Alignment::Center)
        .padding([6, 10]);

        let mut items = column![
            details,
            menu_divider(),
            menu_item(
                Icon::UserPlus,
                "Invite People",
                false,
                Some(Message::CreateInvitePressed)
            ),
            menu_item(
                Icon::AudioLines,
                "Soundboard",
                false,
                (!reconnecting).then_some(Message::ShowSoundboard(true))
            ),
        ]
        .spacing(4);
        if conn.can_manage_channels() {
            items = items.push(menu_item(
                Icon::Shield,
                "Invites & Bans",
                false,
                (!reconnecting).then_some(Message::ShowAdminDialog(true)),
            ));
            items = items.push(menu_item(
                Icon::Pencil,
                "Change Server Avatar",
                false,
                (!reconnecting).then_some(Message::PickServerAvatar),
            ));
            if conn.server_avatar_hash.is_some() {
                items = items.push(menu_item(
                    Icon::Trash2,
                    "Remove Server Avatar",
                    false,
                    (!reconnecting).then_some(Message::RemoveServerAvatar),
                ));
            }
        }
        items = items
            .push(menu_item(
                Icon::Unplug,
                "Disconnect",
                false,
                Some(Message::DisconnectPressed),
            ))
            .push(menu_divider())
            .push(menu_item(
                Icon::LogOut,
                "Leave Server",
                true,
                (!reconnecting).then_some(Message::ShowLeaveServer(true)),
            ));
        container(items)
            .padding(6)
            .width(SIDEBAR_WIDTH - 2.0 * SIDEBAR_PADDING)
            .style(theme::menu_style)
            .into()
    }

    /// Asks to confirm that we leave `conn`'s server, or says why we may not.
    pub(super) fn view_leave_server_dialog(conn: &ConnectedServerState) -> Element<'_, Message> {
        let mut leave = button(text("Leave Server").size(13))
            .padding([7, 16])
            .style(theme::toggle_button(true, false));
        let mut body = column![
            text(format!("Leave {}?", conn.server_name))
                .size(20)
                .color(theme::TEXT_PRIMARY),
            text(
                "You will no longer be a member, and it is removed from your servers. Your \
                 messages stay. To come back, you need a new invite."
            )
            .size(13)
            .color(theme::TEXT_MUTED),
        ]
        .spacing(10);
        if conn.is_last_owner() {
            body = body.push(
                text("You are this server's only owner. Invite another owner before you leave.")
                    .size(13)
                    .color(theme::DANGER_RED),
            );
        } else {
            leave = leave.on_press(Message::ConfirmLeaveServer);
        }
        body = body.push(Space::new().height(4)).push(
            row![
                Space::new().width(Length::Fill),
                button(text("Cancel").size(13))
                    .padding([7, 16])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::ShowLeaveServer(false)),
                leave,
            ]
            .spacing(8),
        );
        container(body)
            .padding(22)
            .width(Length::Fill)
            .max_width(420)
            .style(theme::card_style)
            .into()
    }

    /// Asks to confirm that we remove the saved server `srv`.
    pub(super) fn view_remove_saved_server_dialog(srv: &SavedServer) -> Element<'_, Message> {
        let body = column![
            text(format!("Remove {}?", srv.name))
                .size(20)
                .color(theme::TEXT_PRIMARY),
            text(format!(
                "It is removed from your servers. You stay a member: to come back, connect to \
                 {}:{} again.",
                srv.host, srv.port
            ))
            .size(13)
            .color(theme::TEXT_MUTED),
            Space::new().height(4),
            row![
                Space::new().width(Length::Fill),
                button(text("Cancel").size(13))
                    .padding([7, 16])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::CancelRemoveSavedServer),
                button(text("Remove").size(13))
                    .padding([7, 16])
                    .style(theme::toggle_button(true, false))
                    .on_press(Message::ConfirmRemoveSavedServer),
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

    pub(super) fn view_join_panel(&self) -> Element<'_, Message> {
        let connect_label = match &self.connecting_target {
            Some(target) => format!("Connecting to {target}…"),
            None => "Connect".to_string(),
        };

        let mut connect_btn = button(text(connect_label).size(14))
            .padding([10, 18])
            .style(theme::toggle_button(false, true));
        if self.connecting_target.is_none() {
            connect_btn = connect_btn.on_press(Message::ConnectSubmitted);
        }

        let mut join_header = Row::new().spacing(12).align_y(Alignment::Center);
        if let Some(handle) = &self.brand_icon {
            join_header = join_header.push(image(handle.clone()).width(40).height(40));
        }
        join_header = join_header.push(
            column![
                text("Join a Self-Hosted Entmoot Server")
                    .size(22)
                    .color(theme::TEXT_PRIMARY),
                text(
                    "Paste an entmoot:// invite URI (with TOFU TLS fingerprint) or pick a saved server."
                )
                .size(13)
                .color(theme::TEXT_MUTED),
            ]
            .spacing(2),
        );

        let mut card = column![
            join_header,
            Space::new().height(8),
            text("Display Name").size(12).color(theme::TEXT_MUTED),
            text_input("Your display name", &self.display_name_input)
                .on_input(Message::DisplayNameChanged)
                .padding(10),
            text("Avatar").size(12).color(theme::TEXT_MUTED),
            self.view_avatar_picker(
                "Shown on every server you join. The middle square of the image is used.",
            ),
            text("Server / Invite URI")
                .size(12)
                .color(theme::TEXT_MUTED),
            text_input(
                "entmoot://home.example.com:4433#fp=...&invite=...",
                &self.invite_uri_input,
            )
            .on_input(Message::InviteUriChanged)
            .on_submit(Message::ConnectSubmitted)
            .padding(10),
            Space::new().height(4),
            connect_btn,
        ]
        .spacing(8);

        if !self.saved_servers.is_empty() {
            card = card
                .push(Space::new().height(12))
                .push(text("SAVED SERVERS").size(11).color(theme::TEXT_MUTED));
            for (idx, srv) in self.saved_servers.iter().enumerate() {
                let connect = button(
                    row![
                        text(&srv.name).size(14).color(theme::TEXT_PRIMARY),
                        Space::new().width(Length::Fill),
                        text(format!("{}:{}", srv.host, srv.port))
                            .size(12)
                            .color(theme::TEXT_MUTED),
                    ]
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::channel_button(false))
                .on_press(Message::ConnectSavedServer(idx));
                // A connected server is left with Leave Server instead.
                let mut remove = button(text("✕").size(13))
                    .padding([4, 8])
                    .style(theme::subtle_action_button);
                if !self.is_connected_to(srv) {
                    remove = remove.on_press(Message::ShowRemoveSavedServer(idx));
                }
                card = card.push(row![connect, remove].spacing(4).align_y(Alignment::Center));
            }
        }

        container(card)
            .padding(24)
            .max_width(580)
            .style(theme::card_style)
            .into()
    }
}
