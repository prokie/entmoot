//! Server dropdown menu, join/saved-server panel, and leave/remove confirmation dialogs.

use entmoot_client_core::SavedServer;
use iced::widget::{Space, button, column, container, image, row, text, text_input, tooltip};
use iced::{Alignment, Element, Font, Length};

use super::icons::{self, Icon};
use super::{SIDEBAR_PADDING, SIDEBAR_WIDTH, menu_divider, menu_item, server_status, with_tooltip};
use crate::state::ServerStatus;
use crate::{ConnectedServerState, EntmootApp, Message, ServerSettingsPage, SettingsPage, theme};

impl EntmootApp {
    /// The menu under the sidebar's server name, for quick actions: the server's address,
    /// connection state and TLS fingerprint (copied when clicked), then invite and the server's
    /// settings, which hold its administration and soundboard; then disconnect and leave.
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

        let items = column![
            details,
            menu_divider(),
            menu_item(
                Icon::UserPlus,
                "Invite People",
                false,
                Some(Message::CreateInvitePressed)
            ),
            menu_item(
                Icon::Settings,
                "Server Settings",
                false,
                (!reconnecting)
                    .then_some(Message::ShowServerSettings(ServerSettingsPage::Overview))
            ),
            menu_item(
                Icon::Unplug,
                "Disconnect",
                false,
                Some(Message::DisconnectPressed)
            ),
            menu_divider(),
            menu_item(
                Icon::LogOut,
                "Leave Server",
                true,
                (!reconnecting).then_some(Message::ShowLeaveServer(true))
            ),
        ]
        .spacing(4);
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
        let connect_label = match self.connecting.iter().next() {
            Some((host, port)) => format!("Connecting to {host}:{port}…"),
            None => "Connect".to_string(),
        };

        let has_uri = !self.invite_uri_input.trim().is_empty();
        let mut connect_btn = button(text(connect_label).size(14))
            .padding([10, 18])
            .style(theme::toggle_button(false, has_uri));
        if has_uri && self.connecting.is_empty() {
            connect_btn = connect_btn.on_press(Message::ConnectSubmitted);
        }

        let join_header = column![
            text("Join a Server").size(22).color(theme::TEXT_PRIMARY),
            text("Paste an invite link or enter a server address.")
                .size(13)
                .color(theme::TEXT_MUTED),
        ]
        .spacing(2);

        let name = self.display_name_input.trim();
        let name_label = if name.is_empty() { "Ent" } else { name };
        let mut joining_row = row![
            self.own_avatar_view(name_label, 24.0),
            text("Joining as").size(12).color(theme::TEXT_MUTED),
            text(name_label).size(12).color(theme::TEXT_PRIMARY),
            button(text("Edit").size(12))
                .padding(0)
                .style(theme::copyable_text_button)
                .on_press(Message::ShowSettingsPage(SettingsPage::Profile)),
            Space::new().width(Length::Fill),
            connect_btn,
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if let Some((host, port)) = self.connecting.iter().next() {
            joining_row = joining_row.push(
                button(text("Cancel").size(14))
                    .padding([10, 18])
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::CancelConnect {
                        host: host.clone(),
                        port: *port,
                    }),
            );
        }
        let mut card = column![
            join_header,
            Space::new().height(8),
            text("Server / Invite URI")
                .size(12)
                .color(theme::TEXT_MUTED),
            text_input(
                "entmoot://home.example.com:4433#fp=...&invite=...",
                &self.invite_uri_input,
            )
            .on_input(Message::InviteUriChanged)
            .on_submit(Message::ConnectSubmitted)
            .size(13)
            .font(Font::MONOSPACE)
            .padding([6, 10]),
            Space::new().height(4),
            joining_row,
        ]
        .spacing(8);

        if !self.saved_servers.is_empty() {
            card = card
                .push(Space::new().height(12))
                .push(text("SAVED SERVERS").size(11).color(theme::TEXT_MUTED));
            for (idx, srv) in self.saved_servers.iter().enumerate() {
                let status = self.server_status(&srv.host, srv.port);
                let mut name = row![
                    server_status::list_dot(status),
                    text(&srv.name).size(14).color(theme::TEXT_PRIMARY),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                match status {
                    ServerStatus::Connecting => {
                        name = name.push(text("Connecting…").size(12).color(theme::TEXT_MUTED));
                    }
                    ServerStatus::Reconnecting => {
                        name = name.push(text("Reconnecting…").size(12).color(theme::TEXT_MUTED));
                    }
                    _ => {}
                }
                let connect = button(
                    row![
                        name,
                        Space::new().width(Length::Fill),
                        text(format!("{}:{}", srv.host, srv.port))
                            .size(12)
                            .font(Font::MONOSPACE)
                            .color(theme::TEXT_MUTED),
                    ]
                    .align_y(Alignment::Center),
                )
                .width(Length::Fill)
                .padding([8, 12])
                .style(theme::channel_button(false))
                .on_press(Message::ConnectSavedServer(idx));
                let mut server_row = row![connect].spacing(4).align_y(Alignment::Center);
                if self.can_remove_saved(srv) {
                    server_row = server_row.push(
                        button(text("✕").size(13))
                            .padding([4, 8])
                            .style(theme::ghost_danger_button)
                            .on_press(Message::ShowRemoveSavedServer(idx)),
                    );
                }
                card = card.push(
                    container(server_row)
                        .padding(4)
                        .width(Length::Fill)
                        .style(theme::card_style),
                );
            }
        }

        container(card)
            .padding(24)
            .max_width(580)
            .style(theme::card_style)
            .into()
    }
}
