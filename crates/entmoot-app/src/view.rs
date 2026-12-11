//! View layer: the window shell (server rail, channel sidebar, voice bar, main stage) and the
//! screens it hosts.

mod admin;
mod avatar;
mod channel_dialog;
mod chat;
mod context_menu;
mod icons;
mod image_viewer;
mod profile;
mod reorder;
mod settings;
mod share_dialog;
mod update;
mod video;
mod voice;

use std::time::Instant;

use entmoot_client_core::SavedServer;
use entmoot_proto::wire::{ChannelKind, VoiceParticipant};
use iced::widget::button::Button;
use iced::widget::text::Wrapping;
use iced::widget::{
    Column, Row, Space, button, center, column, container, hover, image, mouse_area, opaque,
    progress_bar, row, scrollable, stack, text, text_input, tooltip,
};
use iced::{Alignment, Color, Element, Font, Length, Padding, window};

use crate::channel_dialog::ChannelDialogMsg;
use crate::share_dialog::ShareDialogMsg;
use crate::{
    ActiveStage, ConnectedServerState, EntmootApp, MenuPlace, Message, SettingsPage, theme,
};
use icons::Icon;
use reorder::reorderable;

/// Width of the server rail at the window's left edge.
const RAIL_WIDTH: f32 = 64.0;
/// Width of the channel sidebar next to the rail.
const SIDEBAR_WIDTH: f32 = 260.0;
/// Padding around the sidebar's channel list and server header.
const SIDEBAR_PADDING: f32 = 14.0;
/// Height of the bars across the top of the sidebar and the stage, which line up.
const HEADER_BAR_HEIGHT: f32 = 56.0;
/// Space between the rows of the sidebar's channel lists.
const CHANNEL_LIST_SPACING: f32 = 4.0;
/// Height of the server name button in the sidebar's header bar, which opens the server menu.
const SERVER_HEADER_HEIGHT: f32 = 40.0;
/// Width and height of the settings button shown over a hovered channel row.
const CHANNEL_ACTION_SIZE: f32 = 24.0;

/// Shows `dialog` centered over `base`, which is dimmed and sends `on_close` when clicked.
fn modal<'a>(
    base: Element<'a, Message>,
    dialog: Element<'a, Message>,
    on_close: Message,
) -> Element<'a, Message> {
    let backdrop = mouse_area(
        center(opaque(dialog))
            .padding(24)
            .style(theme::modal_backdrop_style),
    )
    .on_press(on_close);
    stack![base, opaque(backdrop)].into()
}

/// Shows `menu` over `base`, `offset` from the window's top left; a click anywhere else sends
/// `on_close`.
fn dropdown<'a>(
    base: Element<'a, Message>,
    menu: Element<'a, Message>,
    offset: Padding,
    on_close: Message,
) -> Element<'a, Message> {
    let backdrop = mouse_area(
        container(opaque(menu))
            .padding(offset)
            .width(Length::Fill)
            .height(Length::Fill),
    )
    .on_press(on_close);
    stack![base, opaque(backdrop)].into()
}

/// An item of a dropdown or right-click menu: `icon` and `label`, red if `danger`, muted and
/// inert without `on_press`.
fn menu_item<'a>(
    icon: Icon,
    label: &'a str,
    danger: bool,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    let color = match (&on_press, danger) {
        (None, _) => theme::TEXT_MUTED,
        (Some(_), true) => theme::DANGER_RED,
        (Some(_), false) => theme::ICON,
    };
    button(
        row![icons::icon(icon, 16.0, color), text(label).size(13)]
            .spacing(10)
            .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([7, 10])
    .style(theme::menu_item_button(danger))
    .on_press_maybe(on_press)
    .into()
}

/// A thin line between groups of a menu's items.
fn menu_divider<'a>() -> Element<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(1)
        .style(theme::menu_divider_style)
        .into()
}

/// `content` with `tip` shown next to it, at `position`, while hovered.
fn with_tooltip<'a>(
    content: impl Into<Element<'a, Message>>,
    tip: impl text::IntoFragment<'a>,
    position: tooltip::Position,
) -> Element<'a, Message> {
    tooltip(
        content,
        container(text(tip).size(12))
            .padding([4, 8])
            .style(theme::tooltip_style),
        position,
    )
    .gap(6)
    .into()
}

/// The × in a dialog's top right corner, sending `on_press` to close it.
fn modal_close_button<'a>(on_press: Message) -> Element<'a, Message> {
    button(icons::icon(Icon::X, 16.0, theme::ICON))
        .padding(4)
        .style(theme::subtle_action_button)
        .on_press(on_press)
        .into()
}

/// A bar across the top of the stage holding `content` (a channel's name and actions), level
/// with the sidebar's header bar and underlined like it.
fn header_bar<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    column![
        container(content)
            .width(Length::Fill)
            .center_y(HEADER_BAR_HEIGHT)
            .padding([0, 18])
            .style(theme::header_bar_style),
        divider(),
    ]
    .into()
}

/// A faint one-pixel line across the available width.
fn divider<'a>() -> Element<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(1)
        .style(theme::divider_style)
        .into()
}

/// A borderless icon button with `tip` shown above it on hover. `danger` draws the icon red
/// (muted, deafened); `active` highlights the button while what it opens is shown.
fn dock_button<'a>(
    icon: Icon,
    tip: &'a str,
    danger: bool,
    active: bool,
    on_press: Message,
) -> Element<'a, Message> {
    let color = if danger {
        theme::DANGER_RED
    } else if active {
        theme::TEXT_PRIMARY
    } else {
        theme::ICON
    };
    with_tooltip(
        button(icons::icon(icon, 16.0, color))
            .padding(6)
            .style(theme::icon_button(active))
            .on_press(on_press),
        tip,
        tooltip::Position::Top,
    )
}

/// A quiet icon button that turns red on hover, for actions that end something, with `tip`
/// shown at `position`.
fn danger_icon_button<'a>(
    icon: Icon,
    tip: &'a str,
    on_press: Message,
    position: tooltip::Position,
) -> Element<'a, Message> {
    let base = button(icons::icon(icon, 16.0, theme::ICON))
        .padding(6)
        .style(theme::hangup_button)
        .on_press(on_press);
    // Drawn over the base's icon while hovered; it takes no input, so clicks reach the button.
    let red = container(icons::icon(icon, 16.0, theme::DANGER_RED)).center(Length::Fill);
    with_tooltip(hover(base, red), tip, position)
}

/// The voice dock's button leaving the call: a quiet hang-up icon that turns red on hover.
fn hangup_button<'a>() -> Element<'a, Message> {
    danger_icon_button(
        Icon::PhoneOff,
        "Leave Voice",
        Message::LeaveVoicePressed,
        tooltip::Position::Top,
    )
}

impl EntmootApp {
    pub(super) fn view(&self, window_id: window::Id) -> Element<'_, Message> {
        if let Some(fullscreen) = self.view_fullscreen_stream(window_id) {
            return fullscreen;
        }
        if self.popout_window == Some(window_id) {
            return self.view_popout_window();
        }
        let rail = self.view_server_rail();
        let sidebar = self.view_sidebar();
        let stage = self.view_main_stage();

        let shell: Element<'_, Message> = row![rail, sidebar, stage]
            .width(Length::Fill)
            .height(Length::Fill)
            .into();
        if let Some(srv) = &self.confirm_remove_saved {
            return modal(
                shell,
                Self::view_remove_saved_server_dialog(srv),
                Message::CancelRemoveSavedServer,
            );
        }
        match &self.connected {
            Some(conn) if let Some(dialog) = &conn.channel_dialog => modal(
                shell,
                self.view_channel_dialog(conn, dialog),
                Message::ChannelDialog(ChannelDialogMsg::Close),
            ),
            Some(conn) if let Some(dialog) = &conn.share_dialog => modal(
                shell,
                self.view_share_dialog(dialog),
                Message::ShareDialog(ShareDialogMsg::Close),
            ),
            Some(conn) if conn.confirm_leave => modal(
                shell,
                Self::view_leave_server_dialog(conn),
                Message::ShowLeaveServer(false),
            ),
            Some(conn) if let Some(confirm) = &conn.confirm_removal => modal(
                shell,
                Self::view_remove_member_dialog(conn, confirm),
                Message::CancelRemoveMember,
            ),
            Some(conn) if let Some(dialog) = &conn.admin_dialog => modal(
                shell,
                Self::view_admin_dialog(conn, dialog),
                Message::ShowAdminDialog(false),
            ),
            Some(conn) if let Some(user_id) = &conn.profile => modal(
                shell,
                self.view_member_profile(conn, user_id),
                Message::ShowProfile(None),
            ),
            Some(conn) if let Some(attachment) = &conn.image_viewer => modal(
                shell,
                self.view_image_viewer(conn, attachment),
                Message::CloseImageViewer,
            ),
            Some(conn) if conn.server_menu_open => dropdown(
                shell,
                self.view_server_menu(conn),
                Padding {
                    top: (HEADER_BAR_HEIGHT + SERVER_HEADER_HEIGHT) / 2.0 + 4.0,
                    right: 0.0,
                    bottom: 0.0,
                    left: RAIL_WIDTH + SIDEBAR_PADDING,
                },
                Message::ShowServerMenu(false),
            ),
            _ => shell,
        }
    }

    /// The menu under the sidebar's server name: the server's address, connection state and
    /// TLS fingerprint (copied when clicked), then invite, the Invites & Bans dialog for Admins
    /// and Owners, disconnect and leave.
    fn view_server_menu<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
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
    fn view_leave_server_dialog(conn: &ConnectedServerState) -> Element<'_, Message> {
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
    fn view_remove_saved_server_dialog(srv: &SavedServer) -> Element<'_, Message> {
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

    /// A section heading in the channel list, with a button creating a channel of `kind` for
    /// those who may.
    fn channel_section_header(
        label: &str,
        kind: ChannelKind,
        can_manage: bool,
    ) -> Element<'_, Message> {
        let mut header = row![
            text(label).size(11).color(theme::TEXT_MUTED),
            Space::new().width(Length::Fill),
        ]
        .align_y(Alignment::Center);
        if can_manage {
            header = header.push(
                button(text("+").size(14))
                    .padding([0, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::OpenCreateChannel(kind)),
            );
        }
        header.into()
    }

    /// `channel_button`, with a settings button over its right end while hovered for those who
    /// may manage channels. `selected` says whether the row is highlighted as the current one.
    fn channel_row<'a>(
        channel_button: Button<'a, Message>,
        channel_id: &str,
        selected: bool,
        can_manage: bool,
    ) -> Element<'a, Message> {
        let channel_button = channel_button.width(Length::Fill);
        if !can_manage {
            return channel_button.into();
        }
        let settings = button(
            container(
                icons::icon(Icon::Settings, 14.0, theme::ICON).style(|_, status| {
                    iced::widget::svg::Style {
                        color: Some(match status {
                            iced::widget::svg::Status::Hovered => theme::TEXT_PRIMARY,
                            iced::widget::svg::Status::Idle => theme::ICON,
                        }),
                    }
                }),
            )
            .center(Length::Fill),
        )
        .width(CHANNEL_ACTION_SIZE)
        .height(CHANNEL_ACTION_SIZE)
        .padding(0)
        .style(theme::channel_row_action_button(selected))
        .on_press(Message::OpenChannelSettings(channel_id.to_string()));
        hover(
            channel_button,
            row![Space::new().width(Length::Fill), settings]
                .height(Length::Fill)
                .padding([0, 4])
                .align_y(Alignment::Center),
        )
    }

    /// `item`, the sidebar entry of voice channel `channel_id`: acts as a drop target while a
    /// voice participant is dragged, otherwise as a reorderable channel for admins/owners.
    fn voice_channel_item<'a>(
        conn: &ConnectedServerState,
        item: impl Into<Element<'a, Message>>,
        channel_id: &str,
        siblings: &[&str],
        can_manage: bool,
    ) -> Element<'a, Message> {
        if let Some(drag) = &conn.voice_user_drag {
            if drag.from_channel_id == channel_id {
                return item.into();
            }
            let over_id = channel_id.to_string();
            let leave_id = channel_id.to_string();
            return reorderable(item, CHANNEL_LIST_SPACING)
                .on_hover(move |_| Message::VoiceUserDragOver(over_id.clone()))
                .on_leave(Message::VoiceUserDragLeave(leave_id))
                .drop_highlight(drag.over_channel_id.as_deref() == Some(channel_id))
                .into();
        }
        Self::draggable_channel(conn, item, channel_id, siblings, can_manage)
    }

    /// `item`, the sidebar entry of the channel `channel_id`, made draggable to reorder the
    /// channel for those who may manage channels. `siblings` are the IDs of the channels of
    /// its kind, in order.
    fn draggable_channel<'a>(
        conn: &ConnectedServerState,
        item: impl Into<Element<'a, Message>>,
        channel_id: &str,
        siblings: &[&str],
        can_manage: bool,
    ) -> Element<'a, Message> {
        if !can_manage {
            return item.into();
        }
        let mut item = reorderable(item, CHANNEL_LIST_SPACING)
            .on_drag(Message::ChannelDragStarted(channel_id.to_string()));
        if let Some(drag) = &conn.channel_drag
            && siblings.contains(&drag.channel_id.as_str())
        {
            let id = channel_id.to_string();
            item = item
                .on_hover(move |edge| Message::ChannelDragOver(id.clone(), edge))
                .drop_edge(drag.drop_edge(channel_id, siblings.iter().copied()));
            if drag.channel_id == channel_id {
                item = item.on_drop(Message::ChannelDropped).lifted(true);
            }
        }
        item.into()
    }

    fn view_server_rail(&self) -> Element<'_, Message> {
        let mut items = Column::new()
            .spacing(10)
            .align_x(Alignment::Center)
            .padding([14, 8]);

        for (idx, srv) in self.saved_servers.iter().enumerate() {
            let is_active = self.connected.as_ref().is_some_and(|c| {
                c.host == srv.host
                    && c.port == srv.port
                    && !self.show_join_panel
                    && self.settings_page.is_none()
            });
            let pill_content: Element<'_, Message> =
                if let Some(handle) = self.server_avatars.get(&(srv.host.clone(), srv.port)) {
                    image(handle.clone())
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .border_radius(11.0)
                        .into()
                } else {
                    let monogram: String = srv
                        .name
                        .split_whitespace()
                        .filter_map(|w| w.chars().next())
                        .take(2)
                        .collect::<String>()
                        .to_uppercase();
                    let label = if monogram.is_empty() {
                        "EN".to_string()
                    } else {
                        monogram
                    };
                    container(text(label).size(15))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .center_x(Length::Fill)
                        .center_y(Length::Fill)
                        .into()
                };

            items = items.push(
                button(pill_content)
                    .width(44)
                    .height(44)
                    .padding(0)
                    .style(theme::server_pill_button(is_active))
                    .on_press(Message::ConnectSavedServer(idx)),
            );
        }

        items = items.push(
            button(
                container(text("+").size(22))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .width(44)
            .height(44)
            .style(theme::server_pill_button(
                self.show_join_panel && self.settings_page.is_none(),
            ))
            .on_press(Message::ShowJoinView),
        );

        container(scrollable(items))
            .width(RAIL_WIDTH)
            .height(Length::Fill)
            .style(theme::rail_style)
            .into()
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let mut sidebar = Column::new().height(Length::Fill);
        let mut body = Column::new()
            .spacing(12)
            .padding(SIDEBAR_PADDING)
            .height(Length::Fill);

        if let Some(page) = self.settings_page {
            // The settings' pages take the place of the channels, under a header level with the
            // stage's.
            sidebar = sidebar
                .push(
                    container(text("Settings").size(16).color(theme::TEXT_PRIMARY))
                        .width(Length::Fill)
                        .center_y(HEADER_BAR_HEIGHT)
                        .padding([0.0, SIDEBAR_PADDING + 10.0]),
                )
                .push(divider());
            body = body.push(settings::view_settings_nav(page));
        } else if let Some(conn) = &self.connected {
            // The server menu (see `view_server_menu`) opens just below this button.
            let menu_open = conn.server_menu_open;
            let server_button = button(
                row![
                    container(
                        text(&conn.server_name)
                            .size(16)
                            .color(theme::TEXT_PRIMARY)
                            .wrapping(Wrapping::None),
                    )
                    .width(Length::Fill)
                    .clip(true),
                    icons::icon(Icon::ChevronDown, 16.0, theme::ICON),
                ]
                .spacing(6)
                .height(Length::Fill)
                .align_y(Alignment::Center),
            )
            .width(Length::Fill)
            .height(SERVER_HEADER_HEIGHT)
            .padding([0, 10])
            .style(theme::channel_button(menu_open))
            .on_press(Message::ShowServerMenu(!menu_open));
            sidebar = sidebar
                .push(
                    container(server_button)
                        .width(Length::Fill)
                        .center_y(HEADER_BAR_HEIGHT)
                        .padding([0.0, SIDEBAR_PADDING]),
                )
                .push(divider());

            let can_manage = conn.can_manage_channels();
            let sibling_ids = |kind: ChannelKind| -> Vec<&str> {
                conn.channels
                    .iter()
                    .filter(|c| c.kind == kind as i32)
                    .map(|c| c.id.as_str())
                    .collect()
            };

            // Voice channels
            let voice_ids = sibling_ids(ChannelKind::ChannelVoice);
            let mut voice_list = Column::new().spacing(CHANNEL_LIST_SPACING);
            voice_list = voice_list.push(Self::channel_section_header(
                "VOICE CHANNELS",
                ChannelKind::ChannelVoice,
                can_manage,
            ));
            for ch in conn
                .channels
                .iter()
                .filter(|c| c.kind == ChannelKind::ChannelVoice as i32)
            {
                let in_this_voice = conn.active_voice_channel.as_deref() == Some(ch.id.as_str());
                let mut name_row = row![
                    icons::icon(
                        Icon::Volume2,
                        15.0,
                        if in_this_voice {
                            theme::SPEAKING_GREEN
                        } else {
                            theme::TEXT_MUTED
                        },
                    ),
                    text(&ch.name).size(14),
                ]
                .spacing(8)
                .align_y(Alignment::Center);
                if ch.afk_timeout_secs > 0 {
                    // Next to the name: a hovered row's gear covers its right end.
                    name_row = name_row.push(
                        container(text("AFK").size(10).color(theme::TEXT_MUTED))
                            .padding([1, 5])
                            .style(theme::afk_tag_style),
                    );
                }
                // A channel is dragged together with the people in it.
                let mut item = Column::new().spacing(CHANNEL_LIST_SPACING);
                item = item.push(Self::channel_row(
                    button(name_row)
                        .padding([6, 10])
                        .style(theme::channel_button(in_this_voice))
                        .on_press(Message::JoinVoiceChannel(ch.id.clone())),
                    &ch.id,
                    in_this_voice,
                    can_manage,
                ));

                // Our own room's list comes from its room events, which also carry our own
                // mute/deafen changes right away; other rooms come from server-wide updates.
                let participants: &[VoiceParticipant] = if in_this_voice {
                    &conn.voice_participants
                } else {
                    conn.voice_channel_participants
                        .get(&ch.id)
                        .map_or(&[], Vec::as_slice)
                };
                for p in participants {
                    let is_self = p.user_id == conn.self_user.id;
                    // Speaking state is only known for the room we are in.
                    let speaking = in_this_voice && self.is_participant_speaking(p, is_self);
                    let face = avatar::with_speaking_ring(
                        avatar::member_avatar(conn, &p.user_id, &p.display_name, 18.0),
                        speaking,
                    );
                    let mut member_row = row![
                        face,
                        container(
                            text(&p.display_name)
                                .size(13)
                                .color(if speaking {
                                    theme::SPEAKING_GREEN
                                } else {
                                    theme::TEXT_MUTED
                                })
                                .wrapping(Wrapping::None),
                        )
                        .width(Length::Fill)
                        .clip(true),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center);
                    if p.self_muted {
                        member_row =
                            member_row.push(icons::icon(Icon::MicOff, 14.0, theme::DANGER_RED));
                    }
                    if p.self_deafened {
                        member_row = member_row.push(icons::icon(
                            Icon::HeadphoneOff,
                            14.0,
                            theme::DANGER_RED,
                        ));
                    }
                    // The right padding centers the icons under a hovered channel's gear.
                    let member_row: Element<'_, Message> = container(member_row)
                        .width(Length::Fill)
                        .padding(Padding {
                            top: 1.0,
                            right: 9.0,
                            bottom: 1.0,
                            left: 18.0,
                        })
                        .into();
                    let member_row = if voice_ids.len() > 1 && conn.can_move_voice_user(&p.user_id)
                    {
                        let mut draggable =
                            reorderable(member_row, 0.0).on_drag(Message::VoiceUserDragStarted {
                                user_id: p.user_id.clone(),
                                from_channel_id: ch.id.clone(),
                            });
                        if conn
                            .voice_user_drag
                            .as_ref()
                            .is_some_and(|d| d.user_id == p.user_id && d.from_channel_id == ch.id)
                        {
                            draggable = draggable.on_drop(Message::VoiceUserDropped).lifted(true);
                        }
                        draggable.into()
                    } else {
                        member_row
                    };
                    item = item.push(self.participant_context(
                        conn,
                        member_row,
                        &p.user_id,
                        MenuPlace::Sidebar,
                    ));
                }
                voice_list = voice_list.push(Self::voice_channel_item(
                    conn, item, &ch.id, &voice_ids, can_manage,
                ));
            }
            body = body.push(voice_list);

            // Text channels
            let text_ids = sibling_ids(ChannelKind::ChannelText);
            let mut text_list = Column::new().spacing(CHANNEL_LIST_SPACING);
            text_list = text_list.push(Self::channel_section_header(
                "TEXT CHANNELS",
                ChannelKind::ChannelText,
                can_manage,
            ));
            for ch in conn
                .channels
                .iter()
                .filter(|c| c.kind == ChannelKind::ChannelText as i32)
            {
                let selected = conn.selected_text_channel.as_deref() == Some(ch.id.as_str())
                    && conn.active_stage == ActiveStage::TextChat
                    && self.settings_page.is_none()
                    && !self.show_join_panel;
                let unread = conn.chat.unread_count(&ch.id);
                let mentions = conn.chat.mention_count(&ch.id);
                let mut ch_row = row![
                    text(format!("# {}", ch.name))
                        .size(14)
                        .color(if selected || unread > 0 {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::TEXT_MUTED
                        }),
                    Space::new().width(Length::Fill),
                ]
                .align_y(Alignment::Center);
                if mentions > 0 {
                    ch_row = ch_row.push(
                        container(
                            text(format!("@{mentions}"))
                                .size(11)
                                .color(theme::TEXT_PRIMARY),
                        )
                        .padding([1, 6])
                        .style(theme::mention_badge_style),
                    );
                } else if unread > 0 {
                    ch_row = ch_row.push(
                        container(text(unread.to_string()).size(11).color(theme::TEXT_PRIMARY))
                            .padding([1, 6])
                            .style(theme::unread_badge_style),
                    );
                }
                let item = Self::channel_row(
                    button(ch_row)
                        .padding([6, 10])
                        .style(theme::channel_button(selected))
                        .on_press(Message::SelectTextChannel(ch.id.clone())),
                    &ch.id,
                    selected,
                    can_manage,
                );
                text_list = text_list.push(Self::draggable_channel(
                    conn, item, &ch.id, &text_ids, can_manage,
                ));
            }
            body = body.push(scrollable(text_list).height(Length::Fill));
        } else {
            let mut brand_row = Row::new().spacing(10).align_y(Alignment::Center);
            if let Some(handle) = &self.brand_icon {
                brand_row = brand_row.push(image(handle.clone()).width(32).height(32));
            }
            brand_row = brand_row.push(text("Entmoot").size(20).color(theme::TEXT_PRIMARY));
            body = body
                .push(brand_row)
                .push(
                    text("Self-hosted high-bitrate voice & streaming")
                        .size(12)
                        .color(theme::TEXT_MUTED),
                )
                .push(Space::new().height(Length::Fill));
        }

        let voice_bar = self.view_bottom_voice_bar();

        container(sidebar.push(body).push(voice_bar))
            .width(SIDEBAR_WIDTH)
            .height(Length::Fill)
            .style(theme::sidebar_style)
            .into()
    }

    fn view_bottom_voice_bar(&self) -> Element<'_, Message> {
        let mut col = Column::new().spacing(8).padding(12);

        if let Some(conn) = self.voice_server()
            && let Some(voice_id) = &conn.active_voice_channel
        {
            let mut ch_name = conn
                .channels
                .iter()
                .find(|c| &c.id == voice_id)
                .map_or_else(|| "Voice".to_string(), |c| c.name.clone());
            let viewed = self.background.is_none();
            if !viewed {
                ch_name = format!("{ch_name} on {}", conn.server_name);
            }

            let level = (self.telemetry.local_mic_rms * 4.0).clamp(0.0, 1.0);
            let status = if conn.reconnect_attempt.is_some() {
                text("Reconnecting…").size(12).color(theme::WARN_AMBER)
            } else {
                text("Voice Connected")
                    .size(12)
                    .color(theme::SPEAKING_GREEN)
            };
            let mut voice_hdr = row![status, Space::new().width(Length::Fill)]
                .spacing(4)
                .align_y(Alignment::Center);
            let stage_shown = viewed && conn.active_stage == ActiveStage::VoiceStage;
            if !stage_shown {
                voice_hdr = voice_hdr.push(
                    button(text("Stage").size(11))
                        .padding([4, 7])
                        .style(theme::subtle_action_button)
                        .on_press(Message::ShowVoiceStage),
                );
            }
            voice_hdr = voice_hdr.push(hangup_button());
            col = col.push(voice_hdr);
            let capped = if conn.voice_bitrate_kbps < self.bitrate_kbps {
                " (channel cap)"
            } else {
                ""
            };
            let mut details = row![
                text(format!(
                    "{ch_name}  •  {} kbps stereo{capped}",
                    conn.voice_bitrate_kbps
                ))
                .size(11)
                .color(theme::TEXT_MUTED)
                .width(Length::Fill),
            ]
            .spacing(6)
            .align_y(Alignment::Center);
            // Off the stage, or while a local preview is hidden, our viewer count stays in sight.
            if (!stage_shown || conn.has_hidden_own_stream())
                && let Some(viewers) = conn.own_viewer_names()
            {
                details = details.push(video::view_viewer_count(&viewers, false));
            }
            col = col.push(details);
            col = col.push(progress_bar(0.0..=1.0, level).girth(5));
        }

        let name = self
            .connected
            .as_ref()
            .map(|c| c.self_user.display_name.as_str())
            .unwrap_or(self.display_name_input.as_str());
        let name_label = if name.is_empty() { "Ent" } else { name };

        let (mic_icon, mic_tip) = if self.self_muted {
            (Icon::MicOff, "Unmute")
        } else {
            (Icon::Mic, "Mute")
        };
        let (speaker_icon, speaker_tip) = if self.self_deafened {
            (Icon::HeadphoneOff, "Undeafen")
        } else {
            (Icon::Headphones, "Deafen")
        };
        let other_settings_page = self
            .settings_page
            .filter(|&page| page != SettingsPage::Audio);
        col = col.push(
            row![
                self.own_avatar_view(name_label, 30.0),
                container(
                    text(name_label)
                        .size(13)
                        .color(theme::TEXT_PRIMARY)
                        .wrapping(Wrapping::None),
                )
                .width(Length::Fill)
                .padding([0, 4])
                .clip(true),
                row![
                    dock_button(
                        mic_icon,
                        mic_tip,
                        self.self_muted,
                        false,
                        Message::ToggleSelfMute
                    ),
                    dock_button(
                        speaker_icon,
                        speaker_tip,
                        self.self_deafened,
                        false,
                        Message::ToggleSelfDeafen,
                    ),
                    dock_button(
                        Icon::AudioLines,
                        "Audio Settings",
                        false,
                        self.settings_page == Some(SettingsPage::Audio),
                        Message::ToggleSettings(SettingsPage::Audio),
                    ),
                    // Lit on every page but the one the audio button opens; closes the
                    // settings from there, or opens them at the profile.
                    dock_button(
                        Icon::Settings,
                        "Settings",
                        false,
                        other_settings_page.is_some(),
                        Message::ToggleSettings(
                            other_settings_page.unwrap_or(SettingsPage::Profile)
                        ),
                    ),
                ]
                .spacing(2),
            ]
            .spacing(4)
            .align_y(Alignment::Center),
        );

        container(col)
            .width(Length::Fill)
            .style(theme::voice_bar_style)
            .into()
    }

    fn view_main_stage(&self) -> Element<'_, Message> {
        let mut banners = Column::new().spacing(8).width(Length::Fill);
        let mut has_banners = false;

        if let Some(err) = &self.error_banner {
            has_banners = true;
            banners = banners.push(
                container(
                    row![
                        text(err).size(13).color(theme::TEXT_PRIMARY),
                        Space::new().width(Length::Fill),
                        button(text("Dismiss").size(12))
                            .padding([4, 8])
                            .style(theme::toggle_button(false, false))
                            .on_press(Message::DismissError),
                    ]
                    .align_y(Alignment::Center),
                )
                .padding([10, 14])
                .width(Length::Fill)
                .style(theme::error_banner_style),
            );
        }

        if let Some(conn) = &self.connected
            && let Some(attempt) = conn.reconnect_attempt
        {
            has_banners = true;
            let status = if attempt == 0 {
                format!("Lost the connection to {}. Reconnecting…", conn.server_name)
            } else {
                format!(
                    "Lost the connection to {}. Reconnecting (attempt {attempt})…",
                    conn.server_name
                )
            };
            banners = banners.push(
                container(
                    row![
                        text(status).size(13).color(theme::WARN_AMBER),
                        Space::new().width(Length::Fill),
                        button(text("Retry Now").size(12))
                            .padding([4, 8])
                            .style(theme::toggle_button(false, false))
                            .on_press(Message::RetryReconnect),
                        button(text("Disconnect").size(12))
                            .padding([4, 8])
                            .style(theme::toggle_button(true, false))
                            .on_press(Message::DisconnectPressed),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([10, 14])
                .width(Length::Fill)
                .style(theme::error_banner_style),
            );
        }

        if let Some(update) = self.view_update_banner() {
            has_banners = true;
            banners = banners.push(update);
        }

        if let Some(toast) = &self.status_toast {
            has_banners = true;
            let color = Color {
                a: toast.opacity(Instant::now()),
                ..theme::SPEAKING_GREEN
            };
            banners = banners.push(text(&toast.text).size(12).color(color));
        }

        if let Some(conn) = &self.connected
            && let Some(inv_uri) = &conn.latest_invite
            && self.settings_page.is_none()
        {
            has_banners = true;
            banners = banners.push(
                container(
                    row![
                        column![
                            text("Shareable Invite URI (5 uses / 24h)")
                                .size(12)
                                .color(theme::TEXT_MUTED),
                            text(inv_uri).size(13).color(theme::TEXT_PRIMARY),
                        ]
                        .spacing(4)
                        .width(Length::Fill),
                        button(text("Copy").size(13))
                            .padding([6, 12])
                            .style(theme::toggle_button(false, true))
                            .on_press(Message::CopyInvitePressed(inv_uri.clone())),
                        button(text("Dismiss").size(13))
                            .padding([6, 12])
                            .style(theme::toggle_button(false, false))
                            .on_press(Message::DismissInvite),
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                )
                .padding(12)
                .width(Length::Fill)
                .style(theme::card_style),
            );
        }

        // A channel's stage starts with its header bar, level with the sidebar's; the banners
        // go below it.
        if self.settings_page.is_none()
            && !self.show_join_panel
            && let Some(conn) = &self.connected
        {
            // There even without banners, so the stage keeps its place in the widget tree (and
            // with it the composer's focus and the timeline's scroll position) as banners come
            // and go.
            let banners = container(banners)
                .padding(if has_banners {
                    Padding::from([12, 16])
                } else {
                    Padding::ZERO
                })
                .width(Length::Fill)
                .into();
            let stage = match conn.active_stage {
                ActiveStage::TextChat => self.view_text_chat_stage(conn, banners),
                ActiveStage::VoiceStage => self.view_voice_stage(conn, banners),
            };
            return container(stage)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::stage_style)
                .into();
        }

        // The banners' container is there even without them, so the page's text fields keep
        // their focus as banners come and go.
        let page = match self.settings_page {
            Some(page) => self.view_settings(page),
            None => self.view_join_panel(),
        };
        let content = column![
            container(banners).padding(Padding {
                bottom: if has_banners { 16.0 } else { 0.0 },
                ..Padding::ZERO
            }),
            page,
        ]
        .padding(24)
        .width(Length::Fill);

        container(scrollable(content))
            .width(Length::Fill)
            .height(Length::Fill)
            .style(theme::stage_style)
            .into()
    }

    /// Our avatar, `size` pixels wide, for `name`.
    fn own_avatar_view<'a>(&self, name: &str, size: f32) -> Element<'a, Message> {
        let seed = self
            .connected
            .as_ref()
            .map_or(self.public_key_short.as_str(), |c| c.self_user.id.as_str());
        avatar::avatar(self.own_avatar.as_ref(), seed, name, size)
    }

    /// Our avatar with buttons choosing and removing it, and `note` under them.
    fn view_avatar_picker(&self, note: &'static str) -> Element<'_, Message> {
        let name = self.display_name_input.trim();
        let mut buttons = row![
            button(text("Choose Image…").size(12))
                .padding([5, 10])
                .style(theme::toggle_button(false, false))
                .on_press(Message::PickAvatar),
        ]
        .spacing(8);
        if self.own_avatar.is_some() {
            buttons = buttons.push(
                button(text("Remove").size(12))
                    .padding([5, 10])
                    .style(theme::ghost_danger_button)
                    .on_press(Message::RemoveAvatar),
            );
        }
        row![
            self.own_avatar_view(if name.is_empty() { "Ent" } else { name }, 56.0),
            column![buttons, text(note).size(11).color(theme::TEXT_MUTED),].spacing(6),
        ]
        .spacing(14)
        .align_y(Alignment::Center)
        .into()
    }

    fn view_join_panel(&self) -> Element<'_, Message> {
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
