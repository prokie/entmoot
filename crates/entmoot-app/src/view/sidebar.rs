//! Server rail, channel sidebar (voice & text lists, drag-and-drop), and bottom voice dock.

use entmoot_proto::wire::{ChannelKind, VideoStreamKind, VoiceParticipant};
use iced::widget::button::Button;
use iced::widget::text::Wrapping;
use iced::widget::{
    Column, Row, Space, button, container, hover, image, progress_bar, row, scrollable, text,
    tooltip,
};
use iced::{Alignment, Color, Element, Length, Padding};

use super::icons::{self, Icon};
use super::reorder::reorderable;
use super::{
    CHANNEL_ACTION_SIZE, CHANNEL_LIST_SPACING, HEADER_BAR_HEIGHT, RAIL_WIDTH, SERVER_HEADER_HEIGHT,
    SIDEBAR_PADDING, SIDEBAR_WIDTH, avatar, divider, dock_button, hangup_button, live_pill,
    server_settings, server_status, settings, video, with_tooltip,
};
use crate::state::ServerStatus;
use crate::{
    ActiveStage, ConnectedServerState, EntmootApp, LocalVideoState, MenuPlace, Message,
    SettingsPage, theme,
};

/// Width and height of a server's icon in the rail.
const RAIL_PILL_SIZE: f32 = 44.0;

/// The initials of server `name`, shown in place of its picture until it has one: `EN` if it has
/// none.
pub(super) fn server_monogram(name: &str) -> String {
    let monogram: String = name
        .split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase();
    if monogram.is_empty() {
        "EN".to_string()
    } else {
        monogram
    }
}

impl EntmootApp {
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

    pub(super) fn view_server_rail(&self) -> Element<'_, Message> {
        let mut items = Column::new()
            .spacing(10)
            .align_x(Alignment::Center)
            .padding([14, 8]);

        let shown_offline = self.shown_offline_server().map(|(idx, _)| idx);
        for (idx, srv) in self.saved_servers.iter().enumerate() {
            let is_active = self.settings_page.is_none()
                && (shown_offline == Some(idx)
                    || (!self.show_join_panel
                        && self
                            .connected
                            .as_ref()
                            .is_some_and(|c| c.host == srv.host && c.port == srv.port)));
            // Servers we hold no session with are dimmed, yet stay clickable: a click
            // connects at once.
            let status = self.server_status(&srv.host, srv.port);
            let opacity = match status {
                ServerStatus::NotConnected | ServerStatus::Failed(_) => {
                    server_status::OFFLINE_OPACITY
                }
                _ => 1.0,
            };
            let pill_content: Element<'_, Message> =
                if let Some(handle) = self.server_avatars.get(&(srv.host.clone(), srv.port)) {
                    image(handle.clone())
                        .width(Length::Fill)
                        .height(Length::Fill)
                        .border_radius(11.0)
                        .opacity(opacity)
                        .into()
                } else {
                    container(text(server_monogram(&srv.name)).size(15).color(Color {
                        a: opacity,
                        ..theme::TEXT_PRIMARY
                    }))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill)
                    .into()
                };
            let pill = button(pill_content)
                .width(RAIL_PILL_SIZE)
                .height(RAIL_PILL_SIZE)
                .padding(0)
                .style(theme::server_pill_button(is_active))
                .on_press(Message::ConnectSavedServer(idx));

            items = items.push(with_tooltip(
                server_status::with_rail_dot(pill, RAIL_PILL_SIZE, status),
                server_status::rail_tip(&srv.name, status),
                tooltip::Position::Right,
            ));
        }

        items = items.push(
            button(
                container(text("+").size(22))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .center_x(Length::Fill)
                    .center_y(Length::Fill),
            )
            .width(RAIL_PILL_SIZE)
            .height(RAIL_PILL_SIZE)
            .style(theme::server_pill_button(
                self.show_join_panel && self.settings_page.is_none() && shown_offline.is_none(),
            ))
            .on_press(Message::ShowJoinView),
        );

        container(scrollable(items))
            .width(RAIL_WIDTH)
            .height(Length::Fill)
            .style(theme::rail_style)
            .into()
    }

    pub(super) fn view_sidebar(&self) -> Element<'_, Message> {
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
        } else if let Some(conn) = &self.connected
            && let Some(server_settings) = &conn.server_settings
        {
            // The server's settings take the place of its channels, under its name.
            sidebar = sidebar
                .push(
                    container(server_settings::view_server_settings_title(conn))
                        .width(Length::Fill)
                        .center_y(HEADER_BAR_HEIGHT)
                        .padding([0.0, SIDEBAR_PADDING + 10.0]),
                )
                .push(divider());
            body = body.push(server_settings::view_server_settings_nav(
                conn,
                server_settings.page,
            ));
        } else if let Some((_, srv)) = self.shown_offline_server() {
            // A server we are not connected to has no channels to list: only its name.
            sidebar = sidebar
                .push(
                    container(
                        text(&srv.name)
                            .size(16)
                            .color(theme::TEXT_MUTED)
                            .wrapping(Wrapping::None),
                    )
                    .width(Length::Fill)
                    .center_y(HEADER_BAR_HEIGHT)
                    .padding([0.0, SIDEBAR_PADDING + 10.0])
                    .clip(true),
                )
                .push(divider());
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
                    let sharing_screen = p.screen_sharing
                        || (in_this_voice
                            && (conn.video_streams.iter().any(|s| {
                                s.owner_user_id == p.user_id
                                    && s.kind() == VideoStreamKind::VideoStreamScreen
                            }) || (is_self
                                && matches!(conn.screen_share, LocalVideoState::Live { .. }))));
                    if sharing_screen {
                        member_row = member_row.push(live_pill(9.0, [2, 6]));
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
            body = body.push(brand_row).push(Space::new().height(Length::Fill));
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
            if viewed {
                voice_hdr = voice_hdr.push(with_tooltip(
                    button(icons::icon(
                        Icon::AudioLines,
                        14.0,
                        if conn.soundboard_open {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::ICON
                        },
                    ))
                    .padding(4)
                    .style(theme::icon_button(conn.soundboard_open))
                    .on_press(Message::ShowSoundboard(!conn.soundboard_open)),
                    "Soundboard",
                    tooltip::Position::Top,
                ));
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
            .unwrap_or(self.display_name.as_str());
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
}
