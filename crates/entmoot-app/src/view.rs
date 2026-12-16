//! View layer: the window shell (server rail, channel sidebar, voice bar, main stage) and the
//! screens it hosts.

mod admin;
mod audio_hud;
mod avatar;
mod channel_dialog;
mod chat;
mod context_menu;
mod emoji_picker;
mod icons;
mod image_viewer;
mod popover;
mod profile;
mod reorder;
mod search;
mod selectable_text;
mod server_menu;
mod server_settings;
mod server_status;
mod settings;
mod share_dialog;
mod sidebar;
mod soundboard;
mod stream_stats;
mod update;
mod video;
mod voice;
mod widgets;

use std::time::Instant;

use iced::widget::{Column, Space, button, center, column, container, row, scrollable, text};
use iced::{Alignment, Color, Element, Length, Padding, window};

use self::widgets::{
    BOLD, danger_icon_button, divider, dock_button, dropdown, hairline, hangup_button, header_bar,
    live_pill, menu_divider, menu_item, modal, modal_close_button, with_tooltip,
};
use crate::channel_dialog::ChannelDialogMsg;
use crate::share_dialog::ShareDialogMsg;
use crate::{ActiveStage, EntmootApp, Message, theme};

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
            Some(conn) if let Some(user_id) = &conn.confirm_owner => modal(
                shell,
                Self::view_make_owner_dialog(conn, user_id),
                Message::CancelMakeOwner,
            ),
            Some(conn) if conn.soundboard_open => modal(
                shell,
                self.view_soundboard_modal(conn),
                Message::ShowSoundboard(false),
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
            && conn.server_settings.is_none()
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
            && conn.server_settings.is_none()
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
        let banners = container(banners).padding(Padding {
            bottom: if has_banners { 16.0 } else { 0.0 },
            ..Padding::ZERO
        });
        let page = if let Some(page) = self.settings_page {
            self.view_settings(page)
        } else if let Some(conn) = &self.connected
            && let Some(settings) = &conn.server_settings
        {
            self.view_server_settings(conn, settings)
        } else if let Some((idx, srv)) = self.shown_offline_server() {
            // A server we are not connected to: its status card, in the middle of the stage.
            let card = center(self.view_offline_server(idx, srv));
            return container(column![banners, card].padding(24))
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::stage_style)
                .into();
        } else {
            self.view_join_panel()
        };
        let content = column![banners, page].padding(24).width(Length::Fill);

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
}
