//! Shared UI chrome helpers: modal and dropdown overlays, menu items, tooltips, dividers, and
//! dock icon buttons.

use iced::widget::{
    Space, button, center, column, container, hover, mouse_area, opaque, row, stack, text, tooltip,
};
use iced::{Alignment, Color, Element, Font, Length, Padding, font};

use super::HEADER_BAR_HEIGHT;
use super::icons::{self, Icon};
use crate::{Message, theme};

/// Shows `dialog` centered over `base`, which is dimmed and sends `on_close` when clicked.
pub(super) fn modal<'a>(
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
pub(super) fn dropdown<'a>(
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
pub(super) fn menu_item<'a>(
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
pub(super) fn menu_divider<'a>() -> Element<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(1)
        .style(theme::menu_divider_style)
        .into()
}

/// `content` with `tip` shown next to it, at `position`, while hovered.
pub(super) fn with_tooltip<'a>(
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
pub(super) fn modal_close_button<'a>(on_press: Message) -> Element<'a, Message> {
    button(icons::icon(Icon::X, 16.0, theme::ICON))
        .padding(4)
        .style(theme::subtle_action_button)
        .on_press(on_press)
        .into()
}

/// A bar across the top of the stage holding `content` (a channel's name and actions), level
/// with the sidebar's header bar and underlined like it.
pub(super) fn header_bar<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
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

/// A one-pixel line across a card or dialog, between its parts or the rows of a list.
pub(super) fn hairline<'a>() -> Element<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(1)
        .style(theme::hairline_style)
        .into()
}

/// A faint one-pixel line across the available width, between the window's panels.
pub(super) fn divider<'a>() -> Element<'a, Message> {
    container(Space::new())
        .width(Length::Fill)
        .height(1)
        .style(theme::divider_style)
        .into()
}

/// A borderless icon button with `tip` shown above it on hover. `danger` draws the icon red
/// (muted, deafened); `active` highlights the button while what it opens is shown.
pub(super) fn dock_button<'a>(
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
pub(super) fn danger_icon_button<'a>(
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

/// Bold default font, for high-contrast badges such as `LIVE`.
pub(super) const BOLD: Font = Font {
    weight: font::Weight::Bold,
    ..Font::DEFAULT
};

/// High-contrast solid crimson `LIVE` pill with crisp white uppercase text.
pub(super) fn live_pill<'a>(font_size: f32, padding: [u16; 2]) -> Element<'a, Message> {
    container(text("LIVE").size(font_size).font(BOLD).color(Color::WHITE))
        .padding(padding)
        .style(theme::live_badge_style)
        .into()
}

/// The voice dock's button leaving the call: a quiet hang-up icon that turns red on hover.
pub(super) fn hangup_button<'a>() -> Element<'a, Message> {
    danger_icon_button(
        Icon::PhoneOff,
        "Leave Voice",
        Message::LeaveVoicePressed,
        tooltip::Position::Top,
    )
}
