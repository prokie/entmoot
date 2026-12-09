//! Text chat stage: message timeline, composer and members drawer.

use crate::chat::{QUICK_REACTIONS, format_timestamp_ms, single_line_snippet};
use entmoot_proto::wire::{Role, UserInfo};
use iced::widget::{
    Column, Row, Space, button, column, container, markdown, row, scrollable, text, text_input,
};
use iced::{Alignment, Element, Length, Theme};

use crate::{CHAT_TIMELINE_ID, ConnectedServerState, EntmootApp, Message, theme};

impl EntmootApp {
    pub(super) fn view_text_chat_stage<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
    ) -> Element<'a, Message> {
        let selected_ch = conn
            .selected_text_channel
            .as_deref()
            .and_then(|id| conn.channels.iter().find(|c| c.id == id));
        let ch_id = selected_ch.map(|c| c.id.as_str()).unwrap_or("");
        let ch_name = selected_ch.map(|c| c.name.as_str()).unwrap_or("general");

        let self_role = Role::try_from(conn.self_user.role).unwrap_or(Role::Member);
        let can_moderate = matches!(self_role, Role::Admin | Role::Owner);
        let online_count = conn.users.iter().filter(|u| u.online).count();

        let mut header_row = row![
            text(format!("# {ch_name}"))
                .size(18)
                .color(theme::TEXT_PRIMARY),
            Space::new().width(Length::Fill),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if conn.active_voice_channel.is_some() {
            header_row = header_row.push(
                button(text("Voice Stage").size(12))
                    .padding([5, 10])
                    .style(theme::toggle_button(false, true))
                    .on_press(Message::ShowVoiceStage),
            );
        }

        header_row = header_row.push(
            button(text(format!("Members ({online_count}/{})", conn.users.len())).size(12))
                .padding([5, 10])
                .style(theme::toggle_button(false, conn.show_members))
                .on_press(Message::ToggleMembersDrawer),
        );

        let header = container(header_row)
            .padding([12, 18])
            .width(Length::Fill)
            .style(theme::chat_header_style);

        // Message history timeline
        let ch_state = conn.chat.channel(ch_id);
        let mut timeline = Column::new().spacing(10).padding(18).width(Length::Fill);

        if let Some(state) = ch_state {
            if state.has_more {
                let load_label = if state.loading {
                    "Loading older messages…"
                } else {
                    "Load older messages"
                };
                let mut load_btn = button(text(load_label).size(12))
                    .padding([6, 12])
                    .style(theme::toggle_button(false, false));
                if !state.loading {
                    load_btn = load_btn.on_press(Message::LoadOlderMessages);
                }
                timeline = timeline.push(
                    container(load_btn)
                        .width(Length::Fill)
                        .center_x(Length::Fill),
                );
            }

            if state.messages.is_empty() {
                let empty_copy = if state.loading {
                    "Loading messages…".to_string()
                } else {
                    format!(
                        "Welcome to #{ch_name}! Send a message below — Markdown (**bold**, *italic*, `code`, lists, and quotes) is rendered live."
                    )
                };
                timeline = timeline.push(
                    container(text(empty_copy).size(13).color(theme::TEXT_MUTED))
                        .padding(16)
                        .width(Length::Fill)
                        .style(theme::card_style),
                );
            } else {
                let md_settings = markdown::Settings::with_text_size(14, Theme::Dark);
                for rendered in &state.messages {
                    timeline = timeline.push(self.view_chat_message(
                        conn,
                        ch_id,
                        rendered,
                        can_moderate,
                        md_settings,
                    ));
                }
            }
        } else {
            timeline = timeline.push(
                container(
                    text("Select a text channel in the sidebar to view chat history.")
                        .size(13)
                        .color(theme::TEXT_MUTED),
                )
                .padding(16)
                .width(Length::Fill)
                .style(theme::card_style),
            );
        }

        let timeline_scroll = scrollable(timeline)
            .id(CHAT_TIMELINE_ID)
            .width(Length::Fill)
            .height(Length::Fill);

        // Pinned message composer at the bottom
        let mut composer_col = Column::new()
            .spacing(8)
            .padding([12, 18])
            .width(Length::Fill);

        if let Some(reply) = conn
            .chat
            .replying_to
            .as_ref()
            .filter(|r| r.channel_id == ch_id)
        {
            composer_col = composer_col.push(
                container(
                    row![
                        text(format!(
                            "Replying to {}: {}",
                            reply.author_name, reply.snippet
                        ))
                        .size(12)
                        .color(theme::TEXT_PRIMARY)
                        .width(Length::Fill),
                        button(text("Cancel").size(11))
                            .padding([2, 8])
                            .style(theme::subtle_action_button)
                            .on_press(Message::CancelReply),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([6, 10])
                .width(Length::Fill)
                .style(theme::reply_banner_style),
            );
        }

        let draft = conn.chat.draft(ch_id);
        let can_send = !ch_id.is_empty() && !draft.trim().is_empty();
        let mut send_btn = button(text("Send").size(13))
            .padding([9, 16])
            .style(theme::toggle_button(false, can_send));
        if can_send {
            send_btn = send_btn.on_press(Message::SendChat);
        }

        composer_col = composer_col
            .push(
                row![
                    text_input(&format!("Message #{ch_name} (Markdown supported)…"), draft)
                        .on_input(Message::ChatDraftChanged)
                        .on_submit(Message::SendChat)
                        .padding(10)
                        .width(Length::Fill),
                    send_btn,
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            )
            .push(
                text(
                    "Enter to send  •  **bold**  *italic*  `code`  > quote  •  Click links to copy",
                )
                .size(11)
                .color(theme::TEXT_MUTED),
            );

        let chat_column = column![
            timeline_scroll,
            container(composer_col)
                .width(Length::Fill)
                .style(theme::voice_bar_style),
        ]
        .width(Length::Fill)
        .height(Length::Fill);

        let mut body_row = Row::new()
            .width(Length::Fill)
            .height(Length::Fill)
            .push(chat_column);

        if conn.show_members {
            body_row = body_row.push(self.view_members_drawer(conn));
        }

        column![header, body_row]
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn view_chat_message<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        channel_id: &'a str,
        rendered: &'a crate::chat::RenderedMessage,
        can_moderate: bool,
        md_settings: markdown::Settings,
    ) -> Element<'a, Message> {
        let msg = &rendered.msg;
        let is_author = msg.author_id == conn.self_user.id;
        let is_editing = conn
            .chat
            .editing
            .as_ref()
            .is_some_and(|e| e.message_id == msg.id);
        let picker_open = conn.chat.reaction_picker_for.as_deref() == Some(msg.id.as_str());

        let mut card = Column::new().spacing(6).width(Length::Fill);

        // Optional reply reference line
        if let Some(parent_id) = &msg.reply_to_id {
            let reply_label = match conn.chat.find_message(channel_id, parent_id) {
                Some(parent) => format!(
                    "↳ {}: {}",
                    parent.author_name,
                    single_line_snippet(&parent.content, 80)
                ),
                None => "↳ Replying to an earlier or deleted message".to_string(),
            };
            card = card.push(text(reply_label).size(11).color(theme::TEXT_MUTED));
        }

        // Author + timestamp + action strip
        let ts = format_timestamp_ms(msg.created_at_ms);
        let mut meta_row = row![
            text(&msg.author_name).size(14).color(if is_author {
                theme::ACCENT
            } else {
                theme::TEXT_PRIMARY
            }),
            text(ts).size(11).color(theme::TEXT_MUTED),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        if msg.edited_at_ms.is_some() {
            meta_row = meta_row.push(text("(edited)").size(11).color(theme::TEXT_MUTED));
        }

        meta_row = meta_row
            .push(Space::new().width(Length::Fill))
            .push(
                button(text("Reply").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::StartReply {
                        channel_id: channel_id.to_string(),
                        message_id: msg.id.clone(),
                        author_name: msg.author_name.clone(),
                        snippet: single_line_snippet(&msg.content, 80),
                    }),
            )
            .push(
                button(text("+ React").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::ToggleReactionPicker(msg.id.clone())),
            );

        if is_author && !is_editing {
            meta_row = meta_row.push(
                button(text("Edit").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::StartEdit {
                        message_id: msg.id.clone(),
                        content: msg.content.clone(),
                    }),
            );
        }

        if is_author || can_moderate {
            meta_row = meta_row.push(
                button(text("Delete").size(11))
                    .padding([2, 6])
                    .style(theme::subtle_action_button)
                    .on_press(Message::DeleteChat(msg.id.clone())),
            );
        }

        card = card.push(meta_row);

        // Message body: inline edit box OR cached Iced Markdown widget
        if is_editing && let Some(edit) = &conn.chat.editing {
            card = card.push(
                row![
                    text_input("Edit message…", &edit.draft)
                        .on_input(Message::EditDraftChanged)
                        .on_submit(Message::SubmitEdit)
                        .padding(8)
                        .width(Length::Fill),
                    button(text("Save").size(12))
                        .padding([6, 10])
                        .style(theme::toggle_button(false, true))
                        .on_press(Message::SubmitEdit),
                    button(text("Cancel").size(12))
                        .padding([6, 10])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::CancelEdit),
                ]
                .spacing(6)
                .align_y(Alignment::Center),
            );
        } else {
            card = card.push(match &rendered.markdown {
                Some(items) => markdown::view(items, md_settings).map(Message::MarkdownLinkClicked),
                // Shown for the moment its code blocks are highlighted off the UI thread.
                None => text(&msg.content).size(14).into(),
            });
        }

        // Reaction pills
        if !msg.reactions.is_empty() {
            let mut pills = Row::new().spacing(6).align_y(Alignment::Center);
            for reaction in &msg.reactions {
                let reacted = reaction.user_ids.iter().any(|u| u == &conn.self_user.id);
                let label = format!("{} {}", reaction.emoji, reaction.user_ids.len());
                pills = pills.push(
                    button(text(label).size(12))
                        .padding([3, 8])
                        .style(theme::reaction_pill_button(reacted))
                        .on_press(Message::ToggleReaction {
                            message_id: msg.id.clone(),
                            emoji: reaction.emoji.clone(),
                        }),
                );
            }
            card = card.push(pills);
        }

        // Expandable quick-reaction emoji palette
        if picker_open {
            let mut picker = Row::new().spacing(4).align_y(Alignment::Center);
            for &emoji in QUICK_REACTIONS {
                picker = picker.push(
                    button(text(emoji).size(13))
                        .padding([3, 7])
                        .style(theme::reaction_pill_button(false))
                        .on_press(Message::ToggleReaction {
                            message_id: msg.id.clone(),
                            emoji: emoji.to_string(),
                        }),
                );
            }
            card = card.push(picker);
        }

        container(card)
            .padding([10, 14])
            .width(Length::Fill)
            .style(theme::message_card_style)
            .into()
    }

    fn view_members_drawer<'a>(&'a self, conn: &'a ConnectedServerState) -> Element<'a, Message> {
        let mut roster = Column::new()
            .spacing(8)
            .padding(14)
            .width(Length::Fill)
            .push(text("MEMBERS").size(11).color(theme::TEXT_MUTED));

        let mut sorted_users: Vec<&UserInfo> = conn.users.iter().collect();
        sorted_users.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.display_name.cmp(&b.display_name))
        });

        for u in sorted_users {
            let role = Role::try_from(u.role).unwrap_or(Role::Member);
            let role_tag = match role {
                Role::Owner => "Owner",
                Role::Admin => "Admin",
                Role::Member => "Member",
            };
            roster = roster.push(
                row![
                    container(Space::new().width(8).height(8))
                        .style(theme::speaking_dot_style(u.online)),
                    text(&u.display_name).size(13).color(if u.online {
                        theme::TEXT_PRIMARY
                    } else {
                        theme::TEXT_MUTED
                    }),
                    Space::new().width(Length::Fill),
                    text(role_tag).size(11).color(theme::TEXT_MUTED),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
            );
        }

        let fp_hex = conn.fingerprint.to_colon_hex();
        let fp_short = &fp_hex[..fp_hex.len().min(17)];
        let footer = container(
            text(format!("TLS {fp_short}…"))
                .size(10)
                .color(theme::TEXT_MUTED),
        )
        .padding([10, 14])
        .width(Length::Fill);

        container(
            column![scrollable(roster).height(Length::Fill), footer]
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(220)
        .height(Length::Fill)
        .style(theme::sidebar_style)
        .into()
    }
}
