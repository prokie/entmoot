//! Text chat stage: message timeline, composer and members drawer.

use std::sync::Arc;

use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{AttachmentInfo, Role, UserInfo};
use iced::advanced::text::Highlight;
use iced::widget::text::Span;
use iced::widget::{
    Column, Row, Space, button, column, container, image, markdown, mouse_area, rich_text, row,
    scrollable, stack, text, text_input,
};
use iced::{Alignment, Border, ContentFit, Element, Length, Padding, Theme, mouse};

use super::avatar;
use crate::attachments::{
    ImageSlot, PendingUpload, SaveState, UploadState, fit_within, format_size, inline_image,
    percent,
};
use crate::chat::{QUICK_REACTIONS, format_timestamp_ms};
use crate::{
    CHAT_TIMELINE_ID, COMPOSER_INPUT_ID, ConnectedServerState, EntmootApp, Message, mentions, theme,
};

/// Inline images are scaled down to fit this box.
const INLINE_IMAGE_MAX: (f32, f32) = (400.0, 300.0);
/// Widest a file card gets.
const FILE_CARD_MAX_WIDTH: f32 = 420.0;
/// Size of the avatars in the mention suggestions.
const SUGGESTION_AVATAR: f32 = 22.0;

/// Draws message Markdown, with mentions as pills rather than links.
struct ChatMarkdown;

impl<'a> markdown::Viewer<'a, Message> for ChatMarkdown {
    fn on_link_click(url: markdown::Uri) -> Message {
        Message::MarkdownLinkClicked(url)
    }

    fn paragraph(
        &self,
        settings: markdown::Settings,
        text: &markdown::Text,
    ) -> Element<'a, Message> {
        rich_text(mention_pills(text.spans(settings.style)))
            .size(settings.text_size)
            .on_link_click(Self::on_link_click)
            .into()
    }
}

/// `spans` with the mention links turned into pills, which do nothing when clicked.
fn mention_pills(
    spans: Arc<[Span<'static, markdown::Uri>]>,
) -> Arc<[Span<'static, markdown::Uri>]> {
    let is_mention = |span: &Span<'_, markdown::Uri>| {
        span.link
            .as_deref()
            .is_some_and(|link| link.starts_with(mentions::LINK_SCHEME))
    };
    if !spans.iter().any(is_mention) {
        return spans;
    }
    spans
        .iter()
        .map(|span| {
            let mut span = span.clone();
            if is_mention(&span) {
                span.link = None;
                span.color = Some(theme::MENTION_TEXT);
                span.highlight = Some(Highlight {
                    background: theme::MENTION_PILL.into(),
                    border: Border {
                        radius: 4.0.into(),
                        ..Border::default()
                    },
                });
                span.padding = Padding::from([0, 3]);
            }
            span
        })
        .collect()
}

impl EntmootApp {
    /// The selected text channel: its header bar, then `banners`, then the timeline, composer
    /// and members drawer.
    pub(super) fn view_text_chat_stage<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        banners: Element<'a, Message>,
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

        let header = super::header_bar(header_row);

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

        // Pinned message composer at the bottom. The reply banner, mention suggestions and files
        // go above the input in a column of their own that is always there: the input must keep
        // its place in the widget tree, or it loses its focus (and Enter) as they come and go.
        let mut above_input = Column::new().spacing(8).width(Length::Fill);

        let reply = conn
            .chat
            .replying_to
            .as_ref()
            .filter(|r| r.channel_id == ch_id);
        if let Some(reply) = reply {
            above_input = above_input.push(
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

        let suggestions = conn.mention_suggestions();
        if let Some((_, found)) = &suggestions {
            let selected = conn.mention_picker.selected.min(found.len() - 1);
            let mut list = Column::new().spacing(2);
            for (index, user) in found.iter().enumerate() {
                let face = avatar::with_presence_dot(
                    avatar::member_avatar(conn, &user.id, &user.display_name, SUGGESTION_AVATAR),
                    SUGGESTION_AVATAR,
                    user.online,
                );
                list = list.push(
                    button(
                        row![face, text(&user.display_name).size(13)]
                            .spacing(8)
                            .align_y(Alignment::Center),
                    )
                    .padding([4, 8])
                    .width(Length::Fill)
                    .style(theme::channel_button(index == selected))
                    .on_press(Message::PickMention(user.id.clone())),
                );
            }
            above_input = above_input.push(
                container(list)
                    .padding(6)
                    .width(Length::Fill)
                    .style(theme::card_style),
            );
        }

        let uploads = conn.uploads.for_channel(ch_id);
        if !uploads.is_empty() {
            let mut chips = Row::new().spacing(6);
            for upload in uploads {
                chips = chips.push(view_pending_upload(upload));
            }
            above_input = above_input.push(chips.wrap().vertical_spacing(6));
        }

        let draft = conn.chat.draft(ch_id);
        // Pressed while files upload, the message goes out once they finish.
        let queued = conn.send_after_uploads.as_deref() == Some(ch_id);
        let has_files = uploads
            .iter()
            .any(|u| !matches!(u.state, UploadState::Failed(_)));
        let can_send = !ch_id.is_empty()
            && !queued
            && conn.reconnect_attempt.is_none()
            && (!draft.trim().is_empty() || has_files);
        let mut send_btn = button(text(if queued { "Sending…" } else { "Send" }).size(13))
            .padding([9, 16])
            .style(theme::toggle_button(false, can_send));
        if can_send {
            send_btn = send_btn.on_press(Message::SendChat);
        }
        let mut attach_btn = button(text("+").size(16))
            .padding([6, 12])
            .style(theme::toggle_button(false, false));
        if !ch_id.is_empty() {
            attach_btn = attach_btn.on_press(Message::PickFiles);
        }

        let has_above = reply.is_some() || suggestions.is_some() || !uploads.is_empty();
        let composer_col = column![
            container(above_input).padding(Padding {
                bottom: if has_above { 8.0 } else { 0.0 },
                ..Padding::ZERO
            }),
            column![
                row![
                    attach_btn,
                    text_input(&format!("Message #{ch_name} (Markdown supported)…"), draft)
                        .id(COMPOSER_INPUT_ID)
                        .on_input(Message::ChatDraftChanged)
                        .on_paste(Message::ChatDraftPasted)
                        .on_submit(Message::SendChat)
                        .padding(10)
                        .width(Length::Fill),
                    send_btn,
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text(if suggestions.is_some() {
                    "↑ ↓ to choose  •  Tab or Enter to mention  •  Esc to close"
                } else {
                    "Enter to send  •  @ to mention  •  **bold**  *italic*  `code`  > quote  •  \
                     Drop or paste files to attach"
                })
                .size(11)
                .color(theme::TEXT_MUTED),
            ]
            .spacing(8),
        ]
        .padding([12, 18])
        .width(Length::Fill);

        // A stack even while no files hover, so the composer keeps its place in the widget
        // tree when the drop hint comes and goes.
        let mut chat_column = stack![
            column![
                timeline_scroll,
                container(composer_col)
                    .width(Length::Fill)
                    .style(theme::voice_bar_style),
            ]
            .width(Length::Fill)
            .height(Length::Fill)
        ]
        .width(Length::Fill)
        .height(Length::Fill);
        // Files dropped anywhere on the window go to this channel; the hint covers the chat.
        if conn.files_hovering {
            let drop_hint = container(
                text(format!("Drop files to attach them to #{ch_name}"))
                    .size(16)
                    .color(theme::TEXT_PRIMARY),
            )
            .center(Length::Fill)
            .style(theme::drop_overlay_style);
            chat_column = chat_column.push(container(drop_hint).padding(16));
        }

        let mut body_row = Row::new()
            .width(Length::Fill)
            .height(Length::Fill)
            .push(chat_column);

        if conn.show_members {
            body_row = body_row.push(self.view_members_drawer(conn));
        }

        column![header]
            .push(banners)
            .push(body_row)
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
                Some(parent) => {
                    format!(
                        "↳ {}: {}",
                        parent.author_name,
                        conn.chat.snippet(parent, 80)
                    )
                }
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
                        snippet: conn.chat.snippet(msg, 80),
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
        } else if !msg.content.trim().is_empty() {
            card = card.push(match &rendered.markdown {
                Some(items) => markdown::view_with(items, md_settings, &ChatMarkdown),
                // Shown for the moment its code blocks are highlighted off the UI thread.
                None => text(conn.chat.display_text(&msg.content).into_owned())
                    .size(14)
                    .into(),
            });
        }

        if !msg.attachments.is_empty() {
            let mut images = Row::new().spacing(8);
            let mut files = Column::new().spacing(6);
            let (mut has_images, mut has_files) = (false, false);
            for attachment in &msg.attachments {
                match inline_image(attachment) {
                    Some((thumb, width, height)) => {
                        has_images = true;
                        images =
                            images.push(view_inline_image(conn, attachment, thumb, width, height));
                    }
                    None => {
                        has_files = true;
                        files = files.push(view_file_card(conn, attachment));
                    }
                }
            }
            if has_images {
                card = card.push(images.wrap().vertical_spacing(8));
            }
            if has_files {
                card = card.push(files);
            }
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

        let face = avatar::member_avatar(conn, &msg.author_id, &msg.author_name, 36.0);
        let card_style: fn(&Theme) -> container::Style = if rendered.mentions(&conn.self_user.id) {
            theme::mentioned_message_card_style
        } else {
            theme::message_card_style
        };
        container(row![face, card].spacing(12))
            .padding([10, 14])
            .width(Length::Fill)
            .style(card_style)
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
            let face = avatar::with_presence_dot(
                avatar::member_avatar(conn, &u.id, &u.display_name, 28.0),
                28.0,
                u.online,
            );
            roster = roster.push(
                button(
                    row![
                        face,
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
                )
                .padding([3, 4])
                .width(Length::Fill)
                .style(theme::channel_button(false))
                .on_press(Message::ShowProfile(Some(u.id.clone()))),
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

/// A file uploading in the composer: its name, progress or size, and a button removing it.
fn view_pending_upload(upload: &PendingUpload) -> Element<'_, Message> {
    let (status, color) = match &upload.state {
        UploadState::Uploading { sent_bytes } => (
            format!("{}%", percent(*sent_bytes, upload.size_bytes)),
            theme::TEXT_MUTED,
        ),
        UploadState::Ready(_) => (format_size(upload.size_bytes), theme::TEXT_MUTED),
        UploadState::Failed(error) => (format!("Failed: {error}"), theme::DANGER_RED),
    };
    container(
        row![
            text(crate::chat::single_line_snippet(&upload.filename, 40))
                .size(12)
                .color(theme::TEXT_PRIMARY),
            text(status).size(11).color(color),
            button(text("✕").size(11))
                .padding([0, 4])
                .style(theme::subtle_action_button)
                .on_press(Message::RemoveUpload(upload.upload_id)),
        ]
        .spacing(8)
        .align_y(Alignment::Center),
    )
    .padding([4, 8])
    .style(theme::attachment_card_style)
    .into()
}

/// An image attachment's thumbnail, opening the viewer when clicked.
fn view_inline_image<'a>(
    conn: &'a ConnectedServerState,
    attachment: &'a AttachmentInfo,
    thumb: BlobHash,
    width: u32,
    height: u32,
) -> Element<'a, Message> {
    let (width, height) = fit_within(width, height, INLINE_IMAGE_MAX.0, INLINE_IMAGE_MAX.1);
    let content: Element<'a, Message> = match conn.images.get(&thumb) {
        Some(ImageSlot::Ready(loaded)) => {
            let thumbnail = image(loaded.frame_at(conn.animation_now).clone())
                .width(width)
                .height(height)
                .content_fit(ContentFit::Fill);
            if attachment.mime_type == "image/gif" && !loaded.is_animated() {
                // A GIF shown still (uploaded before thumbnails were animated, or past the
                // memory for inline animations) plays in the viewer.
                let badge = container(text("GIF").size(10).color(theme::TEXT_PRIMARY))
                    .padding([1, 5])
                    .style(theme::video_overlay_pill_style);
                stack![
                    thumbnail,
                    container(badge)
                        .width(width)
                        .height(height)
                        .align_x(Alignment::Start)
                        .align_y(Alignment::End)
                        .padding(6),
                ]
                .into()
            } else {
                thumbnail.into()
            }
        }
        slot => {
            let label = if matches!(slot, Some(ImageSlot::Failed)) {
                "Image unavailable"
            } else {
                "Loading…"
            };
            container(text(label).size(11).color(theme::TEXT_MUTED))
                .center_x(width.max(80.0))
                .center_y(height.max(40.0))
                .style(theme::image_placeholder_style)
                .into()
        }
    };
    mouse_area(content)
        .on_press(Message::OpenImageViewer(Box::new(attachment.clone())))
        .interaction(mouse::Interaction::Pointer)
        .into()
}

/// A non-image attachment: its name, size and type, and a button saving it.
fn view_file_card<'a>(
    conn: &'a ConnectedServerState,
    attachment: &'a AttachmentInfo,
) -> Element<'a, Message> {
    let save_state = conn.saves.get(&attachment.id);
    let mut details = column![
        text(&attachment.filename)
            .size(13)
            .color(theme::TEXT_PRIMARY),
        text(format!(
            "{} · {}",
            format_size(attachment.size_bytes),
            attachment.mime_type
        ))
        .size(11)
        .color(theme::TEXT_MUTED),
    ]
    .spacing(2)
    .width(Length::Fill);
    if let Some((status, color)) = save_status(save_state, attachment.size_bytes) {
        details = details.push(text(status).size(11).color(color));
    }
    let mut save_btn = button(text("Save").size(12))
        .padding([4, 10])
        .style(theme::toggle_button(false, false));
    if !matches!(save_state, Some(SaveState::Saving { .. })) {
        save_btn = save_btn.on_press(Message::SaveAttachment(Box::new(attachment.clone())));
    }
    container(
        row![details, save_btn]
            .spacing(10)
            .align_y(Alignment::Center),
    )
    .padding([8, 12])
    .width(Length::Fill)
    .max_width(FILE_CARD_MAX_WIDTH)
    .style(theme::attachment_card_style)
    .into()
}

/// What to say about an attachment being saved, and in what color.
pub(super) fn save_status(
    state: Option<&SaveState>,
    size_bytes: u64,
) -> Option<(String, iced::Color)> {
    match state? {
        SaveState::Saving { received_bytes } => Some((
            format!("Saving… {}%", percent(*received_bytes, size_bytes)),
            theme::TEXT_MUTED,
        )),
        SaveState::Saved(path) => Some((
            format!("Saved to {}", path.display()),
            theme::SPEAKING_GREEN,
        )),
        SaveState::Failed(error) => Some((format!("Save failed: {error}"), theme::DANGER_RED)),
    }
}
