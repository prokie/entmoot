//! The emoji picker: a card floating beside the button that opens it, with a search field, a
//! tab per category, the shown tab's emoji (or what the search finds) and a footer naming the
//! highlighted one; for a soundboard clip's icon, a chat message's reactions or the composer.

use emojis::Group;
use iced::widget::scrollable::{Direction, Scrollbar};
use iced::widget::text::Wrapping;
use iced::widget::{
    Column, Row, Space, button, column, container, mouse_area, row, scrollable, text, text_input,
    tooltip,
};
use iced::{Alignment, Element, Length};

use super::icons::{self, Icon};
use super::popover::{Popover, popover};
use super::settings::{BODY_SIZE, NOTE_SIZE};
use super::widgets::hairline;
use super::with_tooltip;
use crate::emoji::{self, EMOJI_FONT, EmojiTab, GRID_CELL, GRID_COLUMNS, GRID_GAP, GRID_HEIGHT};
use crate::{EMOJI_GRID_ID, EMOJI_SEARCH_ID, EmojiPicker, Message, theme};

/// Side of an emoji button, in the picker or out of it.
pub(super) const EMOJI_BUTTON_SIZE: f32 = GRID_CELL;
/// Text size of the emoji on the buttons.
pub(super) const EMOJI_SIZE: f32 = 18.0;
/// Height of the tab bar, and of the label replacing it while searching.
const TAB_HEIGHT: f32 = 28.0;
/// Side of a tab's icon.
const TAB_ICON_SIZE: f32 = 16.0;
/// Height of the footer naming the highlighted emoji.
const FOOTER_HEIGHT: f32 = 32.0;
/// Text size of the highlighted emoji in the footer.
const FOOTER_EMOJI_SIZE: f32 = 22.0;
/// Width of the grid's scrollbar.
const SCROLLBAR_WIDTH: f32 = 6.0;
/// Space between the grid and its scrollbar.
const SCROLLBAR_SPACING: f32 = 8.0;
/// Space inside the picker's edge.
const PADDING: f32 = 10.0;
/// Width of the picker: its grid and scrollbar, and the space around them.
const PICKER_WIDTH: f32 = GRID_COLUMNS as f32 * (GRID_CELL + GRID_GAP) - GRID_GAP
    + SCROLLBAR_SPACING
    + SCROLLBAR_WIDTH
    + 2.0 * PADDING;

/// `anchor`, the button opening an emoji picker or what holds it, with `picker` floating beside
/// it while open.
pub(super) fn emoji_popover<'a>(
    anchor: impl Into<Element<'a, Message>>,
    picker: Option<Element<'a, Message>>,
) -> Popover<'a, Message> {
    let anchor = popover(anchor);
    match picker {
        Some(picker) => anchor.open(picker, Message::CloseEmojiPicker),
        None => anchor,
    }
}

/// The emoji picker `picker`, its search field showing `placeholder` with `trailing` (such as a
/// button removing a clip's icon) beside it, and the emoji `selected` accepts outlined.
pub(super) fn emoji_picker<'a>(
    picker: &'a EmojiPicker,
    placeholder: &'a str,
    selected: impl Fn(&str) -> bool,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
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

    // A search looks through every category, so the tabs make way for a label saying so.
    let tabs: Element<'a, Message> = if picker.searching() {
        container(
            text("Search results")
                .size(NOTE_SIZE)
                .color(theme::TEXT_MUTED),
        )
        .padding([0, 4])
        .width(Length::Fill)
        .height(TAB_HEIGHT)
        .align_y(Alignment::Center)
        .into()
    } else {
        EmojiTab::all()
            .fold(Row::new().spacing(2), |tabs, tab| {
                let active = tab == picker.tab;
                let icon = if active {
                    icons::icon(tab_icon(tab), TAB_ICON_SIZE, theme::TEXT_PRIMARY)
                } else {
                    icons::icon_with_hover(
                        tab_icon(tab),
                        TAB_ICON_SIZE,
                        theme::TEXT_MUTED,
                        theme::TEXT_PRIMARY,
                    )
                };
                tabs.push(with_tooltip(
                    button(container(icon).center_x(Length::Fill).center_y(TAB_HEIGHT))
                        .padding(0)
                        .width(Length::Fill)
                        .style(theme::emoji_tab_button(active))
                        .on_press(Message::EmojiTabPicked(tab)),
                    tab.label(),
                    tooltip::Position::Top,
                ))
            })
            .into()
    };

    let shown = picker.shown();
    let highlighted = picker.highlighted.min(shown.len().saturating_sub(1));
    let grid: Element<'a, Message> = if shown.is_empty() {
        container(
            text(format!("No emoji match “{}”.", picker.search.trim()))
                .size(NOTE_SIZE)
                .color(theme::TEXT_MUTED),
        )
        .width(Length::Fill)
        .height(GRID_HEIGHT)
        .align_x(Alignment::Center)
        .align_y(Alignment::Center)
        .into()
    } else {
        let rows = shown.chunks(GRID_COLUMNS).enumerate().fold(
            Column::new().spacing(GRID_GAP),
            |rows, (row_index, emojis)| {
                rows.push(emojis.iter().enumerate().fold(
                    Row::new().spacing(GRID_GAP),
                    |cells, (column, &emoji)| {
                        let index = row_index * GRID_COLUMNS + column;
                        cells.push(
                            mouse_area(
                                button(
                                    container(text(emoji).font(EMOJI_FONT).size(EMOJI_SIZE))
                                        .center(GRID_CELL),
                                )
                                .padding(0)
                                .style(theme::emoji_cell_button(
                                    selected(emoji),
                                    index == highlighted,
                                ))
                                .on_press(Message::PickEmoji(emoji.to_owned())),
                            )
                            .on_enter(Message::EmojiHighlighted(index)),
                        )
                    },
                ))
            },
        );
        scrollable(rows)
            .id(EMOJI_GRID_ID)
            .direction(Direction::Vertical(
                Scrollbar::new()
                    .width(SCROLLBAR_WIDTH)
                    .scroller_width(SCROLLBAR_WIDTH)
                    .spacing(SCROLLBAR_SPACING),
            ))
            .on_scroll(|viewport| Message::EmojiGridScrolled(viewport.absolute_offset().y))
            .width(Length::Fill)
            .height(GRID_HEIGHT)
            .into()
    };

    container(
        column![
            top,
            tabs,
            hairline(),
            grid,
            hairline(),
            footer(shown.get(highlighted).copied()),
        ]
        .spacing(8),
    )
    .padding(PADDING)
    .width(PICKER_WIDTH)
    .style(theme::elevated_card_style)
    .into()
}

/// The footer naming `emoji` (the highlighted one) and giving its shortcode, to type it with;
/// as tall with no emoji.
fn footer<'a>(emoji: Option<&'static str>) -> Element<'a, Message> {
    let described = emoji.and_then(|emoji| Some((emoji, emoji::describe(emoji)?)));
    let content: Element<'a, Message> = match described {
        Some((emoji, (name, shortcode))) => row![
            text(emoji).font(EMOJI_FONT).size(FOOTER_EMOJI_SIZE),
            container(
                text(name)
                    .size(BODY_SIZE)
                    .color(theme::TEXT_PRIMARY)
                    .wrapping(Wrapping::None),
            )
            .width(Length::Fill)
            .clip(true),
            text(
                shortcode
                    .map(|code| format!(":{code}:"))
                    .unwrap_or_default()
            )
            .size(NOTE_SIZE)
            .color(theme::TEXT_MUTED)
            .wrapping(Wrapping::None),
        ]
        .spacing(8)
        .align_y(Alignment::Center)
        .into(),
        None => Space::new().into(),
    };
    container(content)
        .padding([0, 4])
        .width(Length::Fill)
        .height(FOOTER_HEIGHT)
        .align_y(Alignment::Center)
        .into()
}

/// The outline icon on `tab`'s button.
fn tab_icon(tab: EmojiTab) -> Icon {
    match tab {
        EmojiTab::Suggested => Icon::Star,
        EmojiTab::Group(group) => match group {
            Group::SmileysAndEmotion => Icon::Smile,
            Group::PeopleAndBody => Icon::Hand,
            Group::AnimalsAndNature => Icon::PawPrint,
            Group::FoodAndDrink => Icon::Apple,
            Group::TravelAndPlaces => Icon::Car,
            Group::Activities => Icon::Trophy,
            Group::Objects => Icon::Lightbulb,
            Group::Symbols => Icon::Heart,
            Group::Flags => Icon::Flag,
        },
    }
}
