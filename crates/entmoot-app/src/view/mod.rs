//! View layer: the window shell (server rail, channel sidebar, voice bar, main stage) and the
//! screens it hosts.

mod avatar;
mod channel_dialog;
mod chat;
mod image_viewer;
mod settings;
mod share_dialog;
mod update;
mod video;
mod voice;

use entmoot_client_core::SavedServer;
use entmoot_proto::wire::{ChannelKind, VoiceParticipant};
use iced::widget::button::Button;
use iced::widget::{
    Column, Row, Space, button, center, column, container, image, mouse_area, opaque, progress_bar,
    row, scrollable, stack, text, text_input,
};
use iced::{Alignment, Element, Length, window};

use crate::channel_dialog::ChannelDialogMsg;
use crate::share_dialog::ShareDialogMsg;
use crate::{ActiveStage, ConnectedServerState, EntmootApp, Message, theme};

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
            Some(conn) if let Some(attachment) = &conn.image_viewer => modal(
                shell,
                self.view_image_viewer(conn, attachment),
                Message::CloseImageViewer,
            ),
            _ => shell,
        }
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

    /// `channel_button`, followed by a settings button for those who may manage channels.
    fn channel_row<'a>(
        channel_button: Button<'a, Message>,
        channel_id: &str,
        can_manage: bool,
    ) -> Element<'a, Message> {
        let channel_button = channel_button.width(Length::Fill);
        if !can_manage {
            return channel_button.into();
        }
        row![
            channel_button,
            button(text("⚙").size(13))
                .padding([4, 6])
                .style(theme::subtle_action_button)
                .on_press(Message::OpenChannelSettings(channel_id.to_string())),
        ]
        .spacing(2)
        .align_y(Alignment::Center)
        .into()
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
                    && !self.show_audio_settings
            });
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

            items = items.push(
                button(
                    container(text(label).size(15))
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .center_x(Length::Fill)
                        .center_y(Length::Fill),
                )
                .width(44)
                .height(44)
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
                self.show_join_panel && !self.show_audio_settings,
            ))
            .on_press(Message::ShowJoinView),
        );

        container(scrollable(items))
            .width(64)
            .height(Length::Fill)
            .style(theme::rail_style)
            .into()
    }

    fn view_sidebar(&self) -> Element<'_, Message> {
        let mut body = Column::new().spacing(12).padding(14).height(Length::Fill);

        if let Some(conn) = &self.connected {
            let mut leave = button(text("Leave Server").size(11))
                .padding([2, 6])
                .style(theme::subtle_action_button);
            if conn.reconnect_attempt.is_none() {
                leave = leave.on_press(Message::ShowLeaveServer(true));
            }
            let mut header_col = column![
                text(&conn.server_name).size(19).color(theme::TEXT_PRIMARY),
                row![
                    text(format!("{}:{}", conn.host, conn.port))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                    Space::new().width(Length::Fill),
                    leave,
                ]
                .align_y(Alignment::Center),
            ]
            .spacing(2);

            let action_row = Row::new()
                .spacing(6)
                .push(
                    button(text("Invite").size(12))
                        .padding([4, 8])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::CreateInvitePressed),
                )
                .push(
                    button(text("Disconnect").size(12))
                        .padding([4, 8])
                        .style(theme::toggle_button(true, false))
                        .on_press(Message::DisconnectPressed),
                );
            header_col = header_col.push(Space::new().height(4)).push(action_row);
            body = body.push(header_col);

            let can_manage = conn.can_manage_channels();

            // Voice channels
            let mut voice_list = Column::new().spacing(4);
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
                voice_list = voice_list.push(Self::channel_row(
                    button(
                        row![
                            text(if in_this_voice { "●" } else { "○" }).size(12).color(
                                if in_this_voice {
                                    theme::SPEAKING_GREEN
                                } else {
                                    theme::TEXT_MUTED
                                }
                            ),
                            text(&ch.name).size(14),
                        ]
                        .spacing(8)
                        .align_y(Alignment::Center),
                    )
                    .padding([6, 10])
                    .style(theme::channel_button(in_this_voice))
                    .on_press(Message::JoinVoiceChannel(ch.id.clone())),
                    &ch.id,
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
                    let mut status_tags = String::new();
                    if p.self_deafened {
                        status_tags.push_str(" [deaf]");
                    } else if p.self_muted {
                        status_tags.push_str(" [muted]");
                    }
                    let face = avatar::with_speaking_ring(
                        avatar::member_avatar(conn, &p.user_id, &p.display_name, 18.0),
                        speaking,
                    );
                    voice_list = voice_list.push(
                        container(
                            row![
                                face,
                                text(format!("{}{}", p.display_name, status_tags))
                                    .size(13)
                                    .color(if speaking {
                                        theme::SPEAKING_GREEN
                                    } else {
                                        theme::TEXT_MUTED
                                    }),
                            ]
                            .spacing(8)
                            .align_y(Alignment::Center),
                        )
                        .padding([1, 18]),
                    );
                }
            }
            body = body.push(voice_list);

            // Text channels
            let mut text_list = Column::new().spacing(4);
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
                    && !self.show_audio_settings
                    && !self.show_join_panel;
                let unread = conn.chat.unread_count(&ch.id);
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
                if unread > 0 {
                    ch_row = ch_row.push(
                        container(text(unread.to_string()).size(11).color(theme::TEXT_PRIMARY))
                            .padding([1, 6])
                            .style(theme::unread_badge_style),
                    );
                }
                text_list = text_list.push(Self::channel_row(
                    button(ch_row)
                        .padding([6, 10])
                        .style(theme::channel_button(selected))
                        .on_press(Message::SelectTextChannel(ch.id.clone())),
                    &ch.id,
                    can_manage,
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

        container(column![body, voice_bar].height(Length::Fill))
            .width(260)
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
            if !viewed || conn.active_stage != ActiveStage::VoiceStage {
                voice_hdr = voice_hdr.push(
                    button(text("Stage").size(11))
                        .padding([3, 7])
                        .style(theme::toggle_button(false, true))
                        .on_press(Message::ShowVoiceStage),
                );
            }
            voice_hdr = voice_hdr.push(
                button(text("Leave").size(11))
                    .padding([3, 7])
                    .style(theme::toggle_button(true, false))
                    .on_press(Message::LeaveVoicePressed),
            );
            col = col.push(voice_hdr);
            let capped = if conn.voice_bitrate_kbps < self.bitrate_kbps {
                " (channel cap)"
            } else {
                ""
            };
            col = col.push(
                text(format!(
                    "{ch_name}  •  {} kbps stereo{capped}",
                    conn.voice_bitrate_kbps
                ))
                .size(11)
                .color(theme::TEXT_MUTED),
            );
            col = col.push(progress_bar(0.0..=1.0, level).girth(5));
        }

        let name = self
            .connected
            .as_ref()
            .map(|c| c.self_user.display_name.as_str())
            .unwrap_or(self.display_name_input.as_str());
        let name_label = if name.is_empty() { "Ent" } else { name };

        col = col.push(
            row![
                self.own_avatar_view(name_label, 30.0),
                column![
                    text(name_label).size(13).color(theme::TEXT_PRIMARY),
                    text(format!("key {}", self.public_key_short))
                        .size(10)
                        .color(theme::TEXT_MUTED),
                ]
                .spacing(1),
                Space::new().width(Length::Fill),
                button(text(if self.self_muted { "Muted" } else { "Mic" }).size(11))
                    .padding([5, 7])
                    .style(theme::toggle_button(self.self_muted, false))
                    .on_press(Message::ToggleSelfMute),
                button(text(if self.self_deafened { "Deaf" } else { "Spk" }).size(11))
                    .padding([5, 7])
                    .style(theme::toggle_button(self.self_deafened, false))
                    .on_press(Message::ToggleSelfDeafen),
                button(text("Audio").size(11))
                    .padding([5, 7])
                    .style(theme::toggle_button(false, self.show_audio_settings))
                    .on_press(Message::ToggleAudioSettings),
            ]
            .spacing(5)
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
            banners = banners.push(text(toast).size(12).color(theme::SPEAKING_GREEN));
        }

        if let Some(conn) = &self.connected
            && let Some(inv_uri) = &conn.latest_invite
            && !self.show_audio_settings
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
                    ]
                    .spacing(12)
                    .align_y(Alignment::Center),
                )
                .padding(12)
                .width(Length::Fill)
                .style(theme::card_style),
            );
        }

        let is_text_chat = !self.show_audio_settings
            && !self.show_join_panel
            && self
                .connected
                .as_ref()
                .is_some_and(|c| c.active_stage == ActiveStage::TextChat);

        if is_text_chat && let Some(conn) = &self.connected {
            let mut root = Column::new().width(Length::Fill).height(Length::Fill);
            if has_banners {
                root = root.push(container(banners).padding([12, 16]).width(Length::Fill));
            }
            root = root.push(self.view_text_chat_stage(conn));
            return container(root)
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::stage_style)
                .into();
        }

        let mut content = Column::new().spacing(16).padding(24).width(Length::Fill);
        if has_banners {
            content = content.push(banners);
        }

        if self.show_audio_settings {
            content = content.push(self.view_audio_settings());
        } else if self.show_join_panel || self.connected.is_none() {
            content = content.push(self.view_join_panel());
        } else if let Some(conn) = &self.connected {
            content = content.push(self.view_voice_stage(conn));
        }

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

    /// Our avatar with buttons choosing and removing it.
    fn view_avatar_picker(&self) -> Element<'_, Message> {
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
                    .style(theme::toggle_button(false, false))
                    .on_press(Message::RemoveAvatar),
            );
        }
        row![
            self.own_avatar_view(if name.is_empty() { "Ent" } else { name }, 56.0),
            column![
                buttons,
                text("Shown on every server you join. The middle square of the image is used.")
                    .size(11)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(6),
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
            self.view_avatar_picker(),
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
