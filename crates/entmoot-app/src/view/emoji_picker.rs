//! The emoji picker: a search field, a tab per category, and the shown tab's emoji (or what the
//! search finds), for a soundboard clip's icon, a chat message's reactions or the composer.

use iced::widget::{Row, button, column, container, row, scrollable, text, text_input, tooltip};
use iced::{Alignment, Element, Length};

use super::settings::{BODY_SIZE, NOTE_SIZE};
use super::with_tooltip;
use crate::emoji::{self, EMOJI_FONT, EmojiTab};
use crate::{EMOJI_SEARCH_ID, EmojiPicker, Message, theme};

/// Side of each emoji button.
pub(super) const EMOJI_BUTTON_SIZE: f32 = 32.0;
/// Text size of the emoji on the buttons.
pub(super) const EMOJI_SIZE: f32 = 18.0;
/// Side of a tab button.
const TAB_SIZE: f32 = 28.0;
/// Height of the emoji grid, whatever it shows, so the picker keeps its height while a search
/// narrows it down; more emoji than fit scroll.
const GRID_HEIGHT: f32 = 216.0;

/// The emoji picker `picker`, its search field showing `placeholder` with `trailing` (such as a
/// button removing a clip's icon) beside it, and the emoji `selected` accepts highlighted.
pub(super) fn emoji_picker<'a>(
    picker: &'a EmojiPicker,
    placeholder: &'a str,
    selected: impl Fn(&str) -> bool,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let searching = !picker.search.trim().is_empty();
    let mut top = row![
        text_input(placeholder, &picker.search)
            .id(EMOJI_SEARCH_ID)
            .on_input(Message::EmojiSearchChanged)
            .on_submit(Message::SubmitEmojiSearch)
            .size(BODY_SIZE)
            .padding([6, 10])
            .width(Length::Fill),
    ]
    .spacing(8)
    .align_y(Alignment::Center);
    if let Some(trailing) = trailing {
        top = top.push(trailing);
    }

    let tabs = EmojiTab::all().fold(Row::new().spacing(2), |tabs, tab| {
        tabs.push(with_tooltip(
            button(
                container(text(tab.icon()).font(EMOJI_FONT).size(15))
                    .center(Length::Fixed(TAB_SIZE)),
            )
            .padding(0)
            .style(theme::icon_button(!searching && tab == picker.tab))
            .on_press(Message::EmojiTabPicked(tab)),
            tab.label(),
            tooltip::Position::Top,
        ))
    });

    let shown = if searching {
        emoji::search(&picker.search)
    } else {
        picker.tab.emojis()
    };
    let grid: Element<'a, Message> = if shown.is_empty() {
        text(format!("No emoji match “{}”.", picker.search.trim()))
            .size(NOTE_SIZE)
            .color(theme::TEXT_MUTED)
            .width(Length::Fill)
            .height(Length::Fixed(GRID_HEIGHT))
            .into()
    } else {
        let buttons = shown
            .into_iter()
            .fold(Row::new().spacing(4), |grid, emoji| {
                grid.push(
                    button(
                        container(text(emoji).font(EMOJI_FONT).size(EMOJI_SIZE))
                            .center(Length::Fixed(EMOJI_BUTTON_SIZE)),
                    )
                    .padding(0)
                    .style(theme::icon_button(selected(emoji)))
                    .on_press(Message::PickEmoji(emoji.to_owned())),
                )
            });
        scrollable(buttons.wrap().vertical_spacing(4))
            .height(Length::Fixed(GRID_HEIGHT))
            .width(Length::Fill)
            .into()
    };

    container(column![top, tabs, grid].spacing(10))
        .padding(10)
        .width(Length::Fill)
        .style(theme::composer_style)
        .into()
}
