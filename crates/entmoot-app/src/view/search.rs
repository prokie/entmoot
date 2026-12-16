//! The message search: its field and the messages found, in a panel next to the chat.

use entmoot_proto::wire::ChatMessage;
use iced::widget::text::Span;
use iced::widget::{
    Column, Space, button, column, container, rich_text, row, scrollable, span, text, text_input,
};
use iced::{Alignment, Element, Length};

use super::avatar;
use super::chat::SEMIBOLD;
use super::modal_close_button;
use crate::chat::format_timestamp_ms;
use crate::search::{MessageSearch, SearchStatus, excerpt};
use crate::{ConnectedServerState, EntmootApp, Message, SEARCH_INPUT_ID, SEARCH_RESULTS_ID, theme};

/// Width of the search panel.
const PANEL_WIDTH: f32 = 320.0;
/// Size of the avatars next to the messages found.
const RESULT_AVATAR: f32 = 28.0;
/// Characters of a found message shown.
const EXCERPT_CHARS: usize = 220;

impl EntmootApp {
    pub(super) fn view_message_search<'a>(
        conn: &'a ConnectedServerState,
        search: &'a MessageSearch,
    ) -> Element<'a, Message> {
        let field = row![
            text_input("Search all channels", &search.input)
                .id(SEARCH_INPUT_ID)
                .on_input(Message::SearchInputChanged)
                .on_submit(Message::SubmitSearch)
                .size(13)
                .padding([6, 10])
                .width(Length::Fill),
            modal_close_button(Message::CloseSearch),
        ]
        .spacing(8)
        .align_y(Alignment::Center);

        let mut found = Column::new().spacing(4).width(Length::Fill);
        for result in &search.results {
            found = found.push(view_result(conn, result, &search.query));
        }
        let (note, color) = match &search.status {
            SearchStatus::Searching(_) => ("Searching…".to_string(), theme::TEXT_MUTED),
            SearchStatus::Failed(error) => (format!("Search failed: {error}"), theme::DANGER_RED),
            SearchStatus::Idle if search.query.is_empty() => (
                "Press Enter to find messages with all the words you type.".to_string(),
                theme::TEXT_MUTED,
            ),
            SearchStatus::Idle if search.results.is_empty() && !search.has_more => (
                format!("No messages match “{}”.", search.query),
                theme::TEXT_MUTED,
            ),
            SearchStatus::Idle => (String::new(), theme::TEXT_MUTED),
        };
        if !note.is_empty() {
            found = found.push(container(text(note).size(12).color(color)).padding([6, 8]));
        }
        if search.has_more && !matches!(search.status, SearchStatus::Searching(_)) {
            found = found.push(
                container(
                    button(text("Load more results").size(12))
                        .padding([6, 12])
                        .style(theme::toggle_button(false, false))
                        .on_press(Message::LoadMoreSearchResults),
                )
                .padding([6, 0])
                .center_x(Length::Fill),
            );
        }

        container(column![
            container(field).padding([12, 14]),
            scrollable(container(found).padding([0, 10]))
                .id(SEARCH_RESULTS_ID)
                .height(Length::Fill),
        ])
        .width(PANEL_WIDTH)
        .height(Length::Fill)
        .style(theme::sidebar_style)
        .into()
    }
}

/// A found message: who wrote it, where and when, and the part of it with the words found.
/// Clicking it shows it in its channel.
fn view_result<'a>(
    conn: &'a ConnectedServerState,
    msg: &'a ChatMessage,
    query: &str,
) -> Element<'a, Message> {
    let channel = conn
        .channels
        .iter()
        .find(|c| c.id == msg.channel_id)
        .map_or("", |c| c.name.as_str());
    let spans: Vec<Span<'a, ()>> =
        excerpt(&conn.chat.display_text(&msg.content), query, EXCERPT_CHARS)
            .into_iter()
            .map(|(piece, found)| {
                if found {
                    span(piece)
                        .color(theme::TEXT_PRIMARY)
                        .background(theme::SELECTION_BG)
                } else {
                    span(piece).color(theme::TEXT_PRIMARY)
                }
            })
            .collect();
    button(
        row![
            avatar::member_avatar(conn, &msg.author_id, &msg.author_name, RESULT_AVATAR),
            column![
                row![
                    text(&msg.author_name)
                        .size(13)
                        .font(SEMIBOLD)
                        .color(theme::TEXT_PRIMARY)
                        .wrapping(text::Wrapping::WordOrGlyph),
                    Space::new().width(Length::Fill),
                    text(format!("#{channel}"))
                        .size(11)
                        .color(theme::TEXT_MUTED),
                ]
                .spacing(8)
                .align_y(Alignment::Center),
                text(format_timestamp_ms(msg.created_at_ms))
                    .size(11)
                    .color(theme::TEXT_MUTED),
                rich_text(spans)
                    .size(13)
                    .width(Length::Fill)
                    .wrapping(text::Wrapping::WordOrGlyph),
            ]
            .spacing(3)
            .width(Length::Fill),
        ]
        .spacing(10),
    )
    .padding(8)
    .width(Length::Fill)
    .style(theme::channel_button(false))
    .on_press(Message::OpenSearchResult {
        channel_id: msg.channel_id.clone(),
        message_id: msg.id.clone(),
    })
    .into()
}
