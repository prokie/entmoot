//! Text chat stage: message timeline, composer and members drawer.

use std::cell::Cell;
use std::sync::Arc;

use entmoot_client_core::MessagePage;
use entmoot_proto::blob::BlobHash;
use entmoot_proto::wire::{AttachmentInfo, ChatMessage, Role, UserInfo};
use iced::advanced::text::Highlight;
use iced::widget::text::Span;
use iced::widget::{
    Column, Row, Space, button, column, container, hover, image, markdown, mouse_area, row,
    scrollable, stack, text, text_input, tooltip,
};
use iced::{
    Alignment, Border, Color, ContentFit, Element, Font, Length, Padding, Theme, font, mouse,
};

use super::context_menu::context_area;
use super::emoji_picker::{emoji_picker, emoji_popover};
use super::icons::{self, Icon};
use super::selectable_text::{selectable_lines, selectable_spans};
use super::{avatar, menu_divider, menu_item, with_tooltip};
use crate::attachments::{
    ImageSlot, PendingUpload, SaveState, UploadState, fit_within, format_size, inline_image,
    percent,
};
use crate::chat::{
    QUICK_REACTIONS, SelectionBlock, continues_group, format_full_timestamp_ms,
    format_time_of_day_ms, format_timestamp_ms,
};
use crate::emoji::{self, EMOJI_FONT};
use crate::{
    CHAT_TIMELINE_ID, COMPOSER_INPUT_ID, ConnectedServerState, EmojiTarget, EntmootApp,
    JUMP_TARGET_ID, Message, mentions, theme,
};

/// Inline images are scaled down to fit this box.
const INLINE_IMAGE_MAX: (f32, f32) = (400.0, 300.0);
/// Widest a file card gets.
const FILE_CARD_MAX_WIDTH: f32 = 420.0;
/// Size of the avatars in the mention suggestions.
const SUGGESTION_AVATAR: f32 = 22.0;
/// Text size of a message of only a few emoji, shown large.
const JUMBO_EMOJI_SIZE: f32 = 30.0;
/// A channel's name over the start of its history.
const BOLD: Font = Font {
    weight: font::Weight::Bold,
    ..Font::DEFAULT
};
/// Authors' names, a little heavier than their messages so they stand out when scanning.
pub(super) const SEMIBOLD: Font = Font {
    weight: font::Weight::Semibold,
    ..Font::DEFAULT
};
/// How opaque an offline member's row in the members drawer (and Server Settings → Members) is.
pub(super) const OFFLINE_OPACITY: f32 = 0.5;
/// Space either side of a chat message's row.
const ROW_PADDING_X: f32 = 18.0;
/// Width of a chat message's avatar, and of the empty gutter of one grouped under it.
const MESSAGE_AVATAR: f32 = 36.0;
/// Space between a chat message's avatar (or gutter) and its content.
const MESSAGE_GUTTER_SPACING: f32 = 12.0;
/// Width of the icons in a hovered message's actions.
const ACTION_ICON_SIZE: f32 = 14.0;
/// Height of a hovered message's actions: an icon, its button's padding and the pill's.
const ACTION_PILL_HEIGHT: f32 = ACTION_ICON_SIZE + 2.0 * 3.0 + 2.0 * 2.0;
/// Space above a chat message's row that starts a group, and above one grouped under it.
const GROUP_TOP_PADDING: f32 = 10.0;
const GROUPED_TOP_PADDING: f32 = 1.0;
/// Space below every chat message's row.
const ROW_BOTTOM_PADDING: f32 = 2.0;
/// Shortest a grouped message's content is, so its row fits the actions.
const GROUPED_ROW_MIN_HEIGHT: f32 = ACTION_PILL_HEIGHT - GROUPED_TOP_PADDING - ROW_BOTTOM_PADDING;

/// Width of a chat message's right-click context menu.
const MESSAGE_MENU_WIDTH: f32 = 180.0;

/// Draws message Markdown with mentions as pills and selectable text in paragraphs, headings,
/// and code blocks.
struct ChatMarkdown<'a> {
    message_id: &'a str,
    active_selection: Option<&'a SelectionBlock>,
    next_block: Cell<usize>,
}

impl<'a> ChatMarkdown<'a> {
    fn new(message_id: &'a str, active_selection: Option<&'a SelectionBlock>) -> Self {
        Self {
            message_id,
            active_selection,
            next_block: Cell::new(0),
        }
    }

    fn next_block(&self) -> (SelectionBlock, bool) {
        let block_index = self.next_block.get();
        self.next_block.set(block_index + 1);
        let is_owner = self
            .active_selection
            .is_some_and(|s| s.message_id == self.message_id && s.block_index == block_index);
        (
            SelectionBlock {
                message_id: self.message_id.to_string(),
                block_index,
            },
            is_owner,
        )
    }
}

impl<'a> markdown::Viewer<'a, Message> for ChatMarkdown<'a> {
    fn on_link_click(url: markdown::Uri) -> Message {
        Message::MarkdownLinkClicked(url)
    }

    fn heading(
        &self,
        settings: markdown::Settings,
        level: &'a markdown::HeadingLevel,
        text: &'a markdown::Text,
        index: usize,
    ) -> Element<'a, Message> {
        let size = match level {
            markdown::HeadingLevel::H1 => settings.h1_size,
            markdown::HeadingLevel::H2 => settings.h2_size,
            markdown::HeadingLevel::H3 => settings.h3_size,
            markdown::HeadingLevel::H4 => settings.h4_size,
            markdown::HeadingLevel::H5 => settings.h5_size,
            markdown::HeadingLevel::H6 => settings.h6_size,
        };
        let (block, is_owner) = self.next_block();
        container(
            selectable_spans(
                mention_pills(text.spans(settings.style)),
                is_owner,
                Self::on_link_click,
                move |text| Message::ChatSelectionChanged {
                    block: block.clone(),
                    text,
                },
                Message::CopySelection,
            )
            .size(size),
        )
        .padding(Padding {
            top: if index > 0 {
                settings.text_size.0 / 2.0
            } else {
                0.0
            },
            ..Padding::ZERO
        })
        .into()
    }

    fn paragraph(
        &self,
        settings: markdown::Settings,
        text: &markdown::Text,
    ) -> Element<'a, Message> {
        let (block, is_owner) = self.next_block();
        selectable_spans(
            mention_pills(text.spans(settings.style)),
            is_owner,
            Self::on_link_click,
            move |text| Message::ChatSelectionChanged {
                block: block.clone(),
                text,
            },
            Message::CopySelection,
        )
        .size(settings.text_size)
        .into()
    }

    fn code_block(
        &self,
        settings: markdown::Settings,
        _language: Option<&'a str>,
        _code: &'a str,
        lines: &'a [markdown::Text],
    ) -> Element<'a, Message> {
        let (block, is_owner) = self.next_block();
        let line_spans: Vec<Vec<Span<'static, markdown::Uri>>> = lines
            .iter()
            .map(|line| line.spans(settings.style).to_vec())
            .collect();
        container(
            scrollable(
                container(
                    selectable_lines(
                        line_spans,
                        is_owner,
                        Self::on_link_click,
                        move |text| Message::ChatSelectionChanged {
                            block: block.clone(),
                            text,
                        },
                        Message::CopySelection,
                    )
                    .font(settings.style.code_block_font)
                    .size(settings.code_size),
                )
                .padding(settings.code_size),
            )
            .direction(scrollable::Direction::Horizontal(
                scrollable::Scrollbar::default()
                    .width(settings.code_size / 2)
                    .scroller_width(settings.code_size / 2),
            )),
        )
        .width(Length::Fill)
        .padding(settings.code_size / 4)
        .style(container::dark)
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
    /// and members drawer, or the message search in the drawer's place.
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
                button(
                    row![
                        icons::icon(Icon::AudioLines, 14.0, theme::SPEAKING_GREEN),
                        text("Voice Stage").size(12),
                    ]
                    .spacing(6)
                    .align_y(Alignment::Center),
                )
                .padding([5, 10])
                .style(theme::soft_green_button)
                .on_press(Message::ShowVoiceStage),
            );
        }

        let searching = conn.search.is_some();
        let search = button(icons::icon(
            Icon::Search,
            16.0,
            if searching {
                theme::TEXT_PRIMARY
            } else {
                theme::ICON
            },
        ))
        .padding([5, 8])
        .style(theme::ghost_toggle_button(searching))
        .on_press(if searching {
            Message::CloseSearch
        } else {
            Message::OpenSearch
        });
        header_row = header_row.push(with_tooltip(
            search,
            if searching {
                "Close search"
            } else {
                "Search messages (Ctrl+F)"
            },
            tooltip::Position::Bottom,
        ));

        let show_members = conn.show_members && !searching;
        let members = button(
            row![
                icons::icon(
                    Icon::Users,
                    16.0,
                    if show_members {
                        theme::TEXT_PRIMARY
                    } else {
                        theme::ICON
                    },
                ),
                text(format!("{online_count}/{}", conn.users.len())).size(12),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([5, 8])
        .style(theme::ghost_toggle_button(show_members))
        .on_press(Message::ToggleMembersDrawer);
        let members_tip = if show_members {
            "Hide members"
        } else {
            "Show members (online/all)"
        };
        header_row = header_row.push(with_tooltip(
            members,
            members_tip,
            tooltip::Position::Bottom,
        ));

        let header = super::header_bar(header_row);

        // Message history timeline: rows across the whole width, at the bottom (just above the
        // composer, where we look) until they fill the stage. Once the channel's first message
        // is loaded, the channel's intro goes above it.
        let ch_state = conn.chat.channel(ch_id);
        let mut timeline = Column::new().padding([12, 0]).width(Length::Fill);

        if let Some(state) = ch_state {
            if state.messages.is_empty() && state.loading.is_some() {
                timeline = timeline.push(
                    container(text("Loading messages…").size(13).color(theme::TEXT_MUTED))
                        .padding([0.0, ROW_PADDING_X]),
                );
            } else if !state.has_more {
                timeline = timeline.push(channel_intro(ch_name, state.messages.is_empty()));
            } else {
                timeline = timeline.push(
                    container(load_messages_button(
                        "Load older messages",
                        "Loading older messages…",
                        matches!(state.loading, Some(MessagePage::Before(_))),
                        state
                            .loading
                            .is_none()
                            .then_some(Message::LoadOlderMessages),
                    ))
                    .padding(Padding {
                        bottom: 8.0,
                        ..Padding::ZERO
                    })
                    .center_x(Length::Fill),
                );
            }

            let mut md_style = markdown::Style::from(Theme::Dark);
            md_style.link_color = theme::LINK;
            let md_settings = markdown::Settings::with_text_size(14, md_style);
            let mut previous: Option<&ChatMessage> = None;
            for rendered in &state.messages {
                let grouped = previous.is_some_and(|p| continues_group(p, &rendered.msg));
                timeline = timeline.push(self.view_chat_message(
                    conn,
                    ch_id,
                    rendered,
                    grouped,
                    can_moderate,
                    md_settings,
                ));
                previous = Some(&rendered.msg);
            }
            if state.has_newer && !state.messages.is_empty() {
                timeline = timeline.push(
                    container(load_messages_button(
                        "Load newer messages",
                        "Loading newer messages…",
                        matches!(state.loading, Some(MessagePage::After(_))),
                        state
                            .loading
                            .is_none()
                            .then_some(Message::LoadNewerMessages),
                    ))
                    .padding(Padding {
                        top: 12.0,
                        ..Padding::ZERO
                    })
                    .center_x(Length::Fill),
                );
            }
        } else {
            timeline = timeline.push(
                container(
                    container(
                        text("Select a text channel in the sidebar to view chat history.")
                            .size(13)
                            .color(theme::TEXT_MUTED),
                    )
                    .padding(16)
                    .width(Length::Fill)
                    .style(theme::card_style),
                )
                .padding([0.0, ROW_PADDING_X]),
            );
        }

        // As tall as its rows until they fill the stage, then scrolling; held at the bottom.
        let timeline_scroll = container(
            scrollable(timeline)
                .id(CHAT_TIMELINE_ID)
                .width(Length::Fill)
                .height(Length::Shrink),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .align_bottom(Length::Fill);

        // Pinned message composer at the bottom. The way back from older messages, the reply
        // banner, mention suggestions and files go above the input in a column of their own that
        // is always there: the input must keep its place in the widget tree, or it loses its
        // focus (and Enter) as they come and go.
        let mut above_input = Column::new().spacing(8).width(Length::Fill);

        let shows_older_part = conn.chat.shows_older_part(ch_id);
        if shows_older_part {
            above_input = above_input.push(
                container(
                    row![
                        text("You're viewing older messages")
                            .size(12)
                            .color(theme::TEXT_PRIMARY)
                            .width(Length::Fill),
                        button(text("Jump to present").size(11))
                            .padding([2, 8])
                            .style(theme::subtle_action_button)
                            .on_press(Message::JumpToPresent),
                    ]
                    .spacing(8)
                    .align_y(Alignment::Center),
                )
                .padding([6, 10])
                .width(Length::Fill)
                .style(theme::reply_banner_style),
            );
        }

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
            .padding([6, 14])
            .style(theme::send_button(can_send));
        if can_send {
            send_btn = send_btn.on_press(Message::SendChat);
        }
        let mut attach_btn = button(icons::icon(Icon::Plus, 18.0, theme::ICON))
            .padding(6)
            .style(theme::icon_button(false));
        // The emoji picker for the message being written floats above the composer bar, at its
        // right edge, covering as little of the messages as it can.
        let composer_target = EmojiTarget::Composer(ch_id.to_string());
        let picker = conn
            .emoji_picker
            .as_ref()
            .filter(|picker| picker.target == composer_target);
        let mut emoji_btn = button(icons::icon(Icon::SmilePlus, 18.0, theme::ICON))
            .padding(6)
            .style(theme::icon_button(picker.is_some()));
        if !ch_id.is_empty() {
            attach_btn = attach_btn.on_press(Message::PickFiles);
            emoji_btn = emoji_btn.on_press(Message::ToggleEmojiPicker(composer_target));
        }
        // No tooltip while open: it would show under the picker.
        let emoji_btn = match picker {
            Some(_) => Element::from(emoji_btn),
            None => with_tooltip(emoji_btn, "Emoji", tooltip::Position::Top),
        };
        // The cheat sheet hides once we start typing, but keeps its line so the composer does
        // not change height; the mention picker's keys show while it is open.
        let (hint, hint_color) = if suggestions.is_some() {
            (
                "↑ ↓ to choose  •  Tab or Enter to mention  •  Esc to close",
                theme::TEXT_HINT,
            )
        } else {
            (
                "Enter to send",
                if draft.is_empty() {
                    theme::TEXT_HINT
                } else {
                    Color::TRANSPARENT
                },
            )
        };

        let has_above =
            shows_older_part || reply.is_some() || suggestions.is_some() || !uploads.is_empty();
        let composer_col = column![
            container(above_input).padding(Padding {
                bottom: if has_above { 8.0 } else { 0.0 },
                ..Padding::ZERO
            }),
            column![
                emoji_popover(
                    container(
                        row![
                            with_tooltip(attach_btn, "Attach files", tooltip::Position::Top),
                            text_input(&format!("Message #{ch_name}…"), draft)
                                .id(COMPOSER_INPUT_ID)
                                .on_input(Message::ChatDraftChanged)
                                .on_paste(Message::ChatDraftPasted)
                                .on_submit(Message::SendChat)
                                .padding([8, 4])
                                .style(theme::bare_input_style)
                                .width(Length::Fill),
                            emoji_btn,
                            send_btn,
                        ]
                        .spacing(6)
                        .align_y(Alignment::Center),
                    )
                    .padding([4, 6])
                    .width(Length::Fill)
                    .style(theme::composer_style),
                    picker.map(|picker| emoji_picker(picker, "Search emoji", |_| false, None)),
                )
                .align_end(),
                container(text(hint).size(11).color(hint_color)).padding([0, 6]),
            ]
            .spacing(6),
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

        if let Some(search) = &conn.search {
            body_row = body_row.push(Self::view_message_search(conn, search));
        } else if conn.show_members {
            body_row = body_row.push(self.view_members_drawer(conn));
        }

        column![header]
            .push(banners)
            .push(body_row)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    /// A chat message's row: its avatar, author and time, unless `grouped` under the message
    /// before it; then its body, attachments and reactions. Hovering it lights the row and shows
    /// its actions (and, when grouped, its time).
    fn view_chat_message<'a>(
        &'a self,
        conn: &'a ConnectedServerState,
        channel_id: &'a str,
        rendered: &'a crate::chat::RenderedMessage,
        grouped: bool,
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

        let mut content = Column::new().spacing(4).width(Length::Fill);
        if !grouped {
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
                content = content.push(text(reply_label).size(11).color(theme::TEXT_MUTED));
            }
            let author_name = text(&msg.author_name)
                .size(14)
                .font(SEMIBOLD)
                .color(if is_author {
                    theme::ACCENT
                } else {
                    theme::TEXT_PRIMARY
                });
            let mut meta_row = row![
                opens_profile(author_name, &msg.author_id),
                with_tooltip(
                    text(format_timestamp_ms(msg.created_at_ms))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                    format_full_timestamp_ms(msg.created_at_ms),
                    tooltip::Position::Top,
                ),
            ]
            .spacing(8)
            .align_y(Alignment::Center);
            if msg.edited_at_ms.is_some() {
                meta_row = meta_row.push(text("(edited)").size(11).color(theme::TEXT_MUTED));
            }
            content = content.push(meta_row);
        }

        // Message body: inline edit box OR cached Iced Markdown widget
        if is_editing && let Some(edit) = &conn.chat.editing {
            content = content.push(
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
        } else if emoji::is_jumbo(&msg.content) {
            content = content.push(
                text(msg.content.trim())
                    .font(EMOJI_FONT)
                    .size(JUMBO_EMOJI_SIZE),
            );
        } else if !msg.content.trim().is_empty() {
            let md_viewer =
                ChatMarkdown::new(&msg.id, conn.chat.selection.as_ref().map(|s| &s.block));
            content = content.push(match &rendered.markdown {
                Some(items) => markdown::view_with(items, md_settings, &md_viewer),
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
                content = content.push(images.wrap().vertical_spacing(8));
            }
            if has_files {
                content = content.push(files);
            }
        }

        // Reaction pills
        if !msg.reactions.is_empty() {
            let mut pills = Row::new().spacing(6).align_y(Alignment::Center);
            for reaction in &msg.reactions {
                let reacted = reaction.user_ids.iter().any(|u| u == &conn.self_user.id);
                let label = row![
                    text(&reaction.emoji).font(EMOJI_FONT).size(12),
                    text(reaction.user_ids.len()).size(12),
                ]
                .spacing(4)
                .align_y(Alignment::Center);
                pills = pills.push(
                    button(label)
                        .padding([3, 8])
                        .style(theme::reaction_pill_button(reacted))
                        .on_press(Message::ToggleReaction {
                            message_id: msg.id.clone(),
                            emoji: reaction.emoji.clone(),
                        }),
                );
            }
            content = content.push(pills);
        }

        // Expandable quick-reaction emoji palette
        if picker_open {
            let mut picker = Row::new().spacing(4).align_y(Alignment::Center);
            for &emoji in QUICK_REACTIONS {
                picker = picker.push(
                    button(text(emoji).font(EMOJI_FONT).size(13))
                        .padding([3, 7])
                        .style(theme::reaction_pill_button(false))
                        .on_press(Message::ToggleReaction {
                            message_id: msg.id.clone(),
                            emoji: emoji.to_string(),
                        }),
                );
            }
            // Every emoji, in a picker floating above this button; the reactions we have made
            // are outlined in it.
            let all = conn
                .emoji_picker
                .as_ref()
                .filter(|p| matches!(&p.target, EmojiTarget::Reaction(id) if *id == msg.id));
            let more = button(icons::icon(Icon::SmilePlus, 14.0, theme::ICON))
                .padding([3, 7])
                .style(theme::reaction_pill_button(all.is_some()))
                .on_press(Message::ToggleEmojiPicker(EmojiTarget::Reaction(
                    msg.id.clone(),
                )));
            let ours: Vec<&str> = msg
                .reactions
                .iter()
                .filter(|r| r.user_ids.contains(&conn.self_user.id))
                .map(|r| r.emoji.as_str())
                .collect();
            picker = picker.push(emoji_popover(
                match all {
                    Some(_) => Element::from(more),
                    None => with_tooltip(more, "More emoji", tooltip::Position::Top),
                },
                all.map(|all| {
                    emoji_picker(
                        all,
                        "Search emoji to react with",
                        move |emoji| ours.contains(&emoji),
                        None,
                    )
                }),
            ));
            content = content.push(picker);
        }

        if grouped && msg.edited_at_ms.is_some() {
            content = content.push(text("(edited)").size(10).color(theme::TEXT_MUTED));
        }

        // A grouped message has an empty gutter where its avatar would be, at least as tall as
        // the actions so they fit its row.
        let gutter: Element<'a, Message> = if grouped {
            Space::new()
                .width(MESSAGE_AVATAR)
                .height(GROUPED_ROW_MIN_HEIGHT)
                .into()
        } else {
            opens_profile(
                avatar::member_avatar(conn, &msg.author_id, &msg.author_name, MESSAGE_AVATAR),
                &msg.author_id,
            )
        };
        let mut row_box = container(row![gutter, content].spacing(MESSAGE_GUTTER_SPACING))
            .padding(Padding {
                top: if grouped {
                    GROUPED_TOP_PADDING
                } else {
                    GROUP_TOP_PADDING
                },
                bottom: ROW_BOTTOM_PADDING,
                left: ROW_PADDING_X,
                right: ROW_PADDING_X,
            })
            .width(Length::Fill);
        if conn.chat.jumped_to.as_deref() == Some(msg.id.as_str()) {
            row_box = row_box.id(JUMP_TARGET_ID).style(theme::jumped_row_style);
        } else if rendered.mentions(&conn.self_user.id) {
            row_box = row_box.style(theme::mentioned_row_style);
        }

        let mut on_hover = stack![
            container(Space::new())
                .width(Length::Fill)
                .height(Length::Fill)
                .style(theme::message_hover_style)
        ];
        if grouped {
            on_hover = on_hover.push(
                container(
                    container(with_tooltip(
                        text(format_time_of_day_ms(msg.created_at_ms))
                            .size(10)
                            .color(theme::TEXT_MUTED),
                        format_full_timestamp_ms(msg.created_at_ms),
                        tooltip::Position::Top,
                    ))
                    .center_x(MESSAGE_AVATAR),
                )
                .padding(Padding {
                    top: 5.0,
                    left: ROW_PADDING_X,
                    ..Padding::ZERO
                }),
            );
        }
        let can_copy = !is_editing && !msg.content.trim().is_empty();
        let can_edit = is_author && !is_editing;
        let can_delete = is_author || can_moderate;
        on_hover = on_hover.push(
            container(message_actions(
                conn, channel_id, msg, can_copy, can_edit, can_delete,
            ))
            .padding(Padding {
                top: if grouped { 0.0 } else { 4.0 },
                right: 12.0,
                ..Padding::ZERO
            })
            .align_right(Length::Fill),
        );
        let row = hover(row_box, on_hover);
        let area = context_area(row, Message::OpenMessageMenu(msg.id.clone()));
        if conn.chat.message_menu.as_deref() == Some(msg.id.as_str()) {
            area.menu(
                view_message_menu(conn, channel_id, msg, can_copy, can_edit, can_delete),
                Message::CloseMessageMenu,
            )
            .into()
        } else {
            area.into()
        }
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
            // Offline members fade, so who is around stands out at a glance.
            let opacity = if u.online { 1.0 } else { OFFLINE_OPACITY };
            let face = avatar::with_presence_dot(
                avatar::faded_member_avatar(conn, &u.id, &u.display_name, 28.0, opacity),
                28.0,
                u.online,
            );
            roster = roster.push(
                button(
                    row![
                        face,
                        text(&u.display_name).size(13).color(Color {
                            a: opacity,
                            ..theme::TEXT_PRIMARY
                        }),
                        Space::new().width(Length::Fill),
                        text(role_tag).size(11).color(Color {
                            a: opacity,
                            ..theme::TEXT_MUTED
                        }),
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

        container(scrollable(roster).height(Length::Fill))
            .width(220)
            .height(Length::Fill)
            .style(theme::sidebar_style)
            .into()
    }
}

/// `content` (a chat message's author name or avatar), opening the profile of member `user_id`
/// when clicked.
fn opens_profile<'a>(
    content: impl Into<Element<'a, Message>>,
    user_id: &str,
) -> Element<'a, Message> {
    mouse_area(content)
        .on_press(Message::ShowProfile(Some(user_id.to_string())))
        .interaction(mouse::Interaction::Pointer)
        .into()
}

/// A button loading more of the channel's messages, reading `busy_label` while it does so
/// (`busy`). Without `on_press`, it waits for messages already loading.
fn load_messages_button<'a>(
    label: &'a str,
    busy_label: &'a str,
    busy: bool,
    on_press: Option<Message>,
) -> Element<'a, Message> {
    button(text(if busy { busy_label } else { label }).size(12))
        .padding([6, 12])
        .style(theme::toggle_button(false, false))
        .on_press_maybe(on_press)
        .into()
}

/// The start of channel `name`'s history, above its first message: its name, large, and a
/// welcome, which invites the first message while the channel is `empty`.
fn channel_intro<'a>(name: &str, empty: bool) -> Element<'a, Message> {
    let welcome = if empty {
        format!("Welcome to #{name}! This is the start of the channel: say hello below.")
    } else {
        format!("Welcome to #{name}! This is the start of the channel.")
    };
    container(
        column![
            text(format!("# {name}"))
                .size(24)
                .font(BOLD)
                .color(theme::TEXT_PRIMARY),
            text(welcome).size(13).color(theme::TEXT_MUTED),
        ]
        .spacing(6),
    )
    .padding(Padding {
        top: 8.0,
        bottom: 8.0,
        left: ROW_PADDING_X,
        right: ROW_PADDING_X,
    })
    .into()
}

/// The pill of a hovered message's actions: reply, react, copy, and edit or delete where we may.
fn message_actions<'a>(
    conn: &ConnectedServerState,
    channel_id: &str,
    msg: &ChatMessage,
    can_copy: bool,
    can_edit: bool,
    can_delete: bool,
) -> Element<'a, Message> {
    let mut actions = row![
        message_action(
            Icon::Reply,
            "Reply",
            Message::StartReply {
                channel_id: channel_id.to_string(),
                message_id: msg.id.clone(),
                author_name: msg.author_name.clone(),
                snippet: conn.chat.snippet(msg, 80),
            },
            false,
        ),
        message_action(
            Icon::SmilePlus,
            "Add Reaction",
            Message::ToggleReactionPicker(msg.id.clone()),
            false,
        ),
    ]
    .spacing(2);
    if can_copy {
        actions = actions.push(message_action(
            Icon::Copy,
            "Copy",
            Message::CopyMessageText(conn.chat.display_text(&msg.content).into_owned()),
            false,
        ));
    }
    if can_edit {
        actions = actions.push(message_action(
            Icon::Pencil,
            "Edit",
            Message::StartEdit {
                message_id: msg.id.clone(),
                content: msg.content.clone(),
            },
            false,
        ));
    }
    if can_delete {
        actions = actions.push(message_action(
            Icon::Trash2,
            "Delete",
            Message::DeleteChat(msg.id.clone()),
            true,
        ));
    }
    container(actions)
        .padding(2)
        .style(theme::action_pill_style)
        .into()
}

/// The right-click context menu of a chat message.
fn view_message_menu<'a>(
    conn: &ConnectedServerState,
    channel_id: &str,
    msg: &ChatMessage,
    can_copy: bool,
    can_edit: bool,
    can_delete: bool,
) -> Element<'a, Message> {
    let mut items = Column::new().spacing(4);
    if let Some(sel) = conn
        .chat
        .selection
        .as_ref()
        .filter(|s| s.block.message_id == msg.id && !s.text.is_empty())
    {
        items = items.push(menu_item(
            Icon::Copy,
            "Copy Selection",
            false,
            Some(Message::CopySelection(sel.text.clone())),
        ));
    }
    if can_copy {
        items = items.push(menu_item(
            Icon::Copy,
            "Copy Message",
            false,
            Some(Message::CopyMessageText(
                conn.chat.display_text(&msg.content).into_owned(),
            )),
        ));
    }
    items = items
        .push(menu_item(
            Icon::Reply,
            "Reply",
            false,
            Some(Message::StartReply {
                channel_id: channel_id.to_string(),
                message_id: msg.id.clone(),
                author_name: msg.author_name.clone(),
                snippet: conn.chat.snippet(msg, 80),
            }),
        ))
        .push(menu_item(
            Icon::SmilePlus,
            "Add Reaction",
            false,
            Some(Message::ToggleReactionPicker(msg.id.clone())),
        ));
    if can_edit || can_delete {
        items = items.push(menu_divider());
    }
    if can_edit {
        items = items.push(menu_item(
            Icon::Pencil,
            "Edit",
            false,
            Some(Message::StartEdit {
                message_id: msg.id.clone(),
                content: msg.content.clone(),
            }),
        ));
    }
    if can_delete {
        items = items.push(menu_item(
            Icon::Trash2,
            "Delete",
            true,
            Some(Message::DeleteChat(msg.id.clone())),
        ));
    }
    container(items)
        .padding(6)
        .width(MESSAGE_MENU_WIDTH)
        .style(theme::menu_style)
        .into()
}

/// One of a message's actions: `icon` with `tip`, sending `on_press`; red while hovered when it
/// is `destructive`.
fn message_action<'a>(
    icon: Icon,
    tip: &'a str,
    on_press: Message,
    destructive: bool,
) -> Element<'a, Message> {
    let action = if destructive {
        button(icons::icon_with_hover(
            icon,
            ACTION_ICON_SIZE,
            theme::ICON,
            theme::DANGER_RED,
        ))
        .style(theme::pill_danger_button)
    } else {
        button(icons::icon(icon, ACTION_ICON_SIZE, theme::ICON)).style(theme::icon_button(false))
    };
    with_tooltip(
        action.padding(3).on_press(on_press),
        tip,
        tooltip::Position::Top,
    )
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
