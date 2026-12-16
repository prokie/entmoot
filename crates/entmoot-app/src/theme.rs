//! Dark-slate visual palette and widget styling helpers for the Entmoot desktop client.

use iced::widget::{button, container, progress_bar, slider, text_input, toggler};
use iced::{Background, Border, Color, Shadow, Theme, Vector};

pub const BG_RAIL: Color = Color::from_rgb(0.08, 0.09, 0.11);
pub const BG_SIDEBAR: Color = Color::from_rgb(0.11, 0.12, 0.15);
pub const BG_STAGE: Color = Color::from_rgb(0.14, 0.15, 0.19);
pub const BG_CARD: Color = Color::from_rgb(0.18, 0.20, 0.25);
pub const BG_VOICE_BAR: Color = Color::from_rgb(0.09, 0.10, 0.13);

pub const BORDER_SUBTLE: Color = Color::from_rgb(0.24, 0.27, 0.33);
/// Lines between the window's panels (rail, sidebar, stage, headers, docks): faint enough that
/// the panels' backgrounds, not their outlines, set them apart.
pub const DIVIDER: Color = Color::from_rgba(0.24, 0.27, 0.33, 0.4);
pub const ACCENT: Color = Color::from_rgb(0.35, 0.56, 0.96);
pub const SPEAKING_GREEN: Color = Color::from_rgb(0.22, 0.84, 0.49);
pub const DANGER_RED: Color = Color::from_rgb(0.88, 0.30, 0.32);
/// Solid crimson background for high-contrast `LIVE` badges on stream tiles and the sidebar.
pub const LIVE_RED: Color = Color::from_rgb(0.84, 0.16, 0.22);
/// Brightened [`LIVE_RED`] while a clickable `LIVE` badge is hovered or pressed.
const LIVE_RED_HOVER: Color = Color::from_rgb(0.91, 0.22, 0.28);
pub const WARN_AMBER: Color = Color::from_rgb(0.95, 0.72, 0.25);
/// A faded red for a server we could not connect to: a hint, not an alarm.
pub const MUTED_RED: Color = Color::from_rgb(0.74, 0.38, 0.40);

pub const TEXT_PRIMARY: Color = Color::from_rgb(0.93, 0.95, 0.98);
pub const TEXT_MUTED: Color = Color::from_rgb(0.60, 0.64, 0.72);
/// Hints that should not compete with what they explain, such as the composer's shortcuts.
pub const TEXT_HINT: Color = Color::from_rgba(0.60, 0.64, 0.72, 0.55);
/// Idle icons: between [`TEXT_MUTED`] and [`TEXT_PRIMARY`], so thin strokes stay legible.
pub const ICON: Color = Color::from_rgb(0.74, 0.77, 0.84);
/// Nominal numeric values in the voice debug HUD: calmer than [`TEXT_PRIMARY`], crisper than
/// [`TEXT_MUTED`] labels, so healthy metrics stay unobtrusive while anomalies pop.
pub const HUD_VALUE: Color = Color::from_rgb(0.78, 0.81, 0.87);

/// Text of a mention pill (`@Name`) in a message.
pub const MENTION_TEXT: Color = Color::from_rgb(0.78, 0.85, 1.0);
/// Background of a mention pill in a message.
pub const MENTION_PILL: Color = Color::from_rgba(0.35, 0.56, 0.96, 0.28);
/// Clickable links in chat messages, bright enough to stand out cleanly on [`BG_STAGE`].
pub const LINK: Color = Color::from_rgb(0.42, 0.72, 1.0);
/// Highlight behind text selected in a chat message.
pub const SELECTION_BG: Color = Color::from_rgba(0.35, 0.56, 0.96, 0.42);

/// Fill of a control's "on" part: a slider's filled rail, a switch while on.
const CONTROL_FILL: Color = Color::from_rgb(0.54, 0.61, 0.73);
/// [`CONTROL_FILL`] while the control is hovered or dragged.
const CONTROL_FILL_ACTIVE: Color = Color::from_rgb(0.68, 0.75, 0.86);

/// Background of a hovered channel row.
const CHANNEL_HOVER: Color = Color::from_rgb(0.16, 0.18, 0.23);
/// Background of the selected channel row.
const CHANNEL_ACTIVE: Color = Color::from_rgb(0.22, 0.26, 0.34);

pub fn rail_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_RAIL)),
        ..container::Style::default()
    }
}

pub fn sidebar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_SIDEBAR)),
        border: Border {
            color: DIVIDER,
            width: 1.0,
            radius: 0.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn stage_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_STAGE)),
        ..container::Style::default()
    }
}

pub fn voice_bar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_VOICE_BAR)),
        border: Border {
            color: DIVIDER,
            width: 1.0,
            radius: 0.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 10.0.into(),
        },
        ..container::Style::default()
    }
}

/// Slim debug HUD bar tucked beneath the voice channel header when "Show Audio Information" is on.
pub fn audio_hud_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: Color {
                a: 0.7,
                ..BORDER_SUBTLE
            },
            width: 1.0,
            radius: 8.0.into(),
        },
        ..container::Style::default()
    }
}

/// A card raised over a dimmed window, such as a member's profile: a crisp, faint edge and a
/// soft drop shadow.
pub fn elevated_card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: Color::from_rgba(1.0, 1.0, 1.0, 0.08),
            width: 1.0,
            radius: 12.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
            offset: Vector::new(0.0, 12.0),
            blur_radius: 32.0,
        },
        ..container::Style::default()
    }
}

/// A soundboard tile that distinguishes active playback and responds to hover.
/// A tile faded back while it cannot be pressed (outside a voice channel).
pub fn soundboard_tile_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let disabled = status == button::Status::Disabled;
        button::Style {
            background: Some(Background::Color(if active {
                Color::from_rgb(0.20, 0.25, 0.34)
            } else if hovered {
                Color::from_rgb(0.23, 0.26, 0.32)
            } else if disabled {
                Color::TRANSPARENT
            } else {
                BG_CARD
            })),
            text_color: TEXT_PRIMARY,
            border: Border {
                color: if active {
                    Color::from_rgb(0.40, 0.49, 0.65)
                } else if hovered {
                    Color::from_rgb(0.34, 0.39, 0.48)
                } else if disabled {
                    Color {
                        a: 0.5,
                        ..BORDER_SUBTLE
                    }
                } else {
                    BORDER_SUBTLE
                },
                width: 1.0,
                radius: 7.0.into(),
            },
            ..button::Style::default()
        }
    }
}

pub fn participant_card_style(speaking: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: if speaking { SPEAKING_GREEN } else { DIVIDER },
            width: if speaking { 2.5 } else { 1.0 },
            radius: 12.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn error_banner_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.32, 0.12, 0.14))),
        border: Border {
            color: DANGER_RED,
            width: 1.0,
            radius: 8.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn speaking_dot_style(speaking: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(if speaking {
            SPEAKING_GREEN
        } else {
            BORDER_SUBTLE
        })),
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

pub fn server_pill_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let base_bg = if active {
            ACCENT
        } else {
            match status {
                button::Status::Hovered => Color::from_rgb(0.24, 0.27, 0.34),
                _ => BG_CARD,
            }
        };
        button::Style {
            background: Some(Background::Color(base_bg)),
            text_color: TEXT_PRIMARY,
            border: Border {
                color: if active { ACCENT } else { BORDER_SUBTLE },
                width: 1.0,
                radius: 12.0.into(),
            },
            ..button::Style::default()
        }
    }
}

/// A server's picture without an image: its initials on a rounded square, as in the rail.
pub fn server_badge_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_STAGE)),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 16.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn channel_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = if active {
            CHANNEL_ACTIVE
        } else {
            match status {
                button::Status::Hovered | button::Status::Pressed => CHANNEL_HOVER,
                _ => Color::TRANSPARENT,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active { TEXT_PRIMARY } else { TEXT_MUTED },
            border: Border {
                radius: 6.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

pub fn toggle_button(
    active_danger: bool,
    active_good: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = if active_danger {
            DANGER_RED
        } else if active_good {
            Color::from_rgb(0.18, 0.52, 0.34)
        } else {
            match status {
                button::Status::Hovered => Color::from_rgb(0.25, 0.28, 0.35),
                _ => BG_CARD,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: TEXT_PRIMARY,
            border: Border {
                color: BORDER_SUBTLE,
                width: 1.0,
                radius: 6.0.into(),
            },
            ..button::Style::default()
        }
    }
}

/// The bar across the top of the stage (channel name and its actions), level with the
/// sidebar's server name.
pub fn header_bar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_SIDEBAR)),
        ..container::Style::default()
    }
}

/// A one-pixel line between panels, such as under a header bar.
pub fn divider_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(DIVIDER)),
        ..container::Style::default()
    }
}

/// A chat message that mentions us: a faint wash of amber across its row.
pub fn mentioned_row_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color {
            a: 0.08,
            ..WARN_AMBER
        })),
        ..container::Style::default()
    }
}

/// The found chat message we jumped to: a wash of the accent color across its row.
pub fn jumped_row_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color { a: 0.16, ..ACCENT })),
        ..container::Style::default()
    }
}

/// The faint light laid over a chat message's row while the cursor is on it.
pub fn message_hover_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgba(1.0, 1.0, 1.0, 0.03))),
        ..container::Style::default()
    }
}

/// The small floating bar of a hovered chat message's actions (reply, react, edit, delete).
pub fn action_pill_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.17, 0.19, 0.24))),
        border: Border {
            color: Color::from_rgba(1.0, 1.0, 1.0, 0.08),
            width: 1.0,
            radius: 7.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.3),
            offset: Vector::new(0.0, 2.0),
            blur_radius: 6.0,
        },
        ..container::Style::default()
    }
}

/// An icon button in [`action_pill_style`] that deletes something: on a wash of red while
/// hovered.
pub fn pill_danger_button(_theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Background::Color(if hovered {
            Color {
                a: 0.18,
                ..DANGER_RED
            }
        } else {
            Color::TRANSPARENT
        })),
        border: Border {
            radius: 5.0.into(),
            ..Border::default()
        },
        ..button::Style::default()
    }
}

pub fn reply_banner_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.15, 0.19, 0.27))),
        border: Border {
            color: ACCENT,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..container::Style::default()
    }
}

pub fn unread_badge_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(ACCENT)),
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

/// The count of unread messages that mention us, beside a channel.
pub fn mention_badge_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(DANGER_RED)),
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

pub fn reaction_pill_button(reacted: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = if reacted {
            Color::from_rgb(0.18, 0.27, 0.44)
        } else {
            match status {
                button::Status::Hovered => Color::from_rgb(0.24, 0.27, 0.34),
                _ => BG_CARD,
            }
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: TEXT_PRIMARY,
            border: Border {
                color: if reacted { ACCENT } else { BORDER_SUBTLE },
                width: 1.0,
                radius: 999.0.into(),
            },
            ..button::Style::default()
        }
    }
}

pub fn subtle_action_button(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered => Color::from_rgb(0.24, 0.27, 0.34),
        _ => Color::TRANSPARENT,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: match status {
            button::Status::Hovered => TEXT_PRIMARY,
            _ => TEXT_MUTED,
        },
        border: Border {
            radius: 4.0.into(),
            ..Border::default()
        },
        ..button::Style::default()
    }
}

/// Borderless square button around an icon; `active` while what it opens is shown.
pub fn icon_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = match status {
            _ if active => CHANNEL_ACTIVE,
            button::Status::Hovered | button::Status::Pressed => Color::from_rgb(0.20, 0.22, 0.28),
            _ => Color::TRANSPARENT,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                radius: 6.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

/// Slate blue behind the emoji picker's shown category.
const EMOJI_TAB_ACTIVE: Color = Color::from_rgb(0.26, 0.33, 0.49);
/// Behind the emoji highlighted in the emoji picker.
const EMOJI_HIGHLIGHT: Color = Color::from_rgb(0.25, 0.28, 0.36);

/// A category tab of the emoji picker: a pill, slate blue while its category is shown.
pub fn emoji_tab_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = match status {
            _ if active => EMOJI_TAB_ACTIVE,
            button::Status::Hovered | button::Status::Pressed => Color::from_rgb(0.23, 0.26, 0.32),
            _ => Color::TRANSPARENT,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                radius: 999.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

/// An emoji in the emoji picker's grid: filled while `highlighted` (by the mouse or the arrow
/// keys, for Enter to pick), and outlined while `selected` (such as a clip's icon).
pub fn emoji_cell_button(
    selected: bool,
    highlighted: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, _status: button::Status| button::Style {
        background: Some(Background::Color(if highlighted {
            EMOJI_HIGHLIGHT
        } else if selected {
            MENTION_PILL
        } else {
            Color::TRANSPARENT
        })),
        border: Border {
            color: if selected { ACCENT } else { Color::TRANSPARENT },
            width: 1.0,
            radius: 6.0.into(),
        },
        ..button::Style::default()
    }
}

/// An icon button shown over the right end of a hovered channel row: its background matches
/// the row's (selected or hovered) so it covers what the row shows there, such as an unread
/// count.
pub fn channel_row_action_button(
    row_selected: bool,
) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = match status {
            button::Status::Hovered | button::Status::Pressed => Color::from_rgb(0.28, 0.31, 0.39),
            _ if row_selected => CHANNEL_ACTIVE,
            _ => CHANNEL_HOVER,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                radius: 4.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

/// The voice dock's hang-up button: quiet until hovered, then red.
pub fn hangup_button(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => Color {
            a: 0.16,
            ..DANGER_RED
        },
        _ => Color::TRANSPARENT,
    };
    button::Style {
        background: Some(Background::Color(bg)),
        border: Border {
            radius: 6.0.into(),
            ..Border::default()
        },
        ..button::Style::default()
    }
}

/// The bar of call controls floating at the bottom of the voice stage.
pub fn control_bar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color { a: 0.94, ..BG_RAIL })),
        border: Border {
            color: DIVIDER,
            width: 1.0,
            radius: 14.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.4),
            offset: Vector::new(0.0, 4.0),
            blur_radius: 16.0,
        },
        ..container::Style::default()
    }
}

/// A button of the voice stage's control bar; `live` while what it starts (camera, screen
/// share) is running.
pub fn control_button(live: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let bg = match (live, status) {
            (true, button::Status::Hovered | button::Status::Pressed) => {
                Color::from_rgb(0.21, 0.60, 0.39)
            }
            (true, _) => Color::from_rgb(0.18, 0.52, 0.34),
            (false, button::Status::Hovered | button::Status::Pressed) => {
                Color::from_rgb(0.25, 0.28, 0.35)
            }
            (false, button::Status::Disabled) => Color { a: 0.5, ..BG_CARD },
            (false, _) => BG_CARD,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            border: Border {
                radius: 10.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

/// A tooltip's label bubble.
pub fn tooltip_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_RAIL)),
        text_color: Some(TEXT_PRIMARY),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..container::Style::default()
    }
}

/// A dropdown menu floating over the window.
pub fn menu_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_RAIL)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 8.0.into(),
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
            offset: Vector::new(0.0, 6.0),
            blur_radius: 18.0,
        },
        ..container::Style::default()
    }
}

/// An item of a dropdown menu; `danger` ones (such as leaving a server) are red.
pub fn menu_item_button(danger: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let (bg, text_color) = match status {
            button::Status::Disabled => (Color::TRANSPARENT, TEXT_MUTED),
            button::Status::Hovered | button::Status::Pressed if danger => (
                Color {
                    a: 0.16,
                    ..DANGER_RED
                },
                DANGER_RED,
            ),
            button::Status::Hovered | button::Status::Pressed => {
                (Color::from_rgb(0.20, 0.23, 0.30), TEXT_PRIMARY)
            }
            _ if danger => (Color::TRANSPARENT, DANGER_RED),
            _ => (Color::TRANSPARENT, TEXT_PRIMARY),
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color,
            border: Border {
                radius: 5.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

/// The outlined tag after the AFK channel's name in the sidebar.
pub fn afk_tag_style(_theme: &Theme) -> container::Style {
    container::Style {
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 4.0.into(),
        },
        ..container::Style::default()
    }
}

/// A thin line between groups of a dropdown menu's items.
/// A hairline between the parts of a card or dialog, such as the rows of a list: drawn from the
/// card's edge colour, as [`DIVIDER`] would vanish on a card's background.
pub fn hairline_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color {
            a: 0.7,
            ..BORDER_SUBTLE
        })),
        ..container::Style::default()
    }
}

pub fn menu_divider_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BORDER_SUBTLE)),
        ..container::Style::default()
    }
}

/// Dimmed backdrop behind a modal dialog.
pub fn modal_backdrop_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color {
            a: 0.6,
            ..Color::BLACK
        })),
        ..container::Style::default()
    }
}

/// Translucent bar over a fullscreen stream, readable on any video.
pub fn fullscreen_bar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color {
            a: 0.7,
            ..BG_VOICE_BAR
        })),
        border: Border {
            radius: 8.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

/// Compact translucent pill over a video tile (for stats or labels in grid/filmstrip).
pub fn video_overlay_pill_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color {
            a: 0.72,
            ..BG_VOICE_BAR
        })),
        border: Border {
            radius: 6.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

/// Interactive stream quality pill button over a video tile: translucent dark when unpinned,
/// tinted slate-blue with a crisp accent border while its `Stream Stats` popover is pinned open.
pub fn video_overlay_pill_button(pinned: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let (bg, border_color) = if pinned {
            (
                if hovered {
                    Color::from_rgba(0.20, 0.27, 0.40, 0.92)
                } else {
                    Color::from_rgba(0.16, 0.22, 0.34, 0.88)
                },
                Color { a: 0.75, ..ACCENT },
            )
        } else {
            (
                Color {
                    a: if hovered { 0.86 } else { 0.72 },
                    ..BG_VOICE_BAR
                },
                if hovered {
                    Color {
                        a: 0.5,
                        ..BORDER_SUBTLE
                    }
                } else {
                    Color::TRANSPARENT
                },
            )
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: TEXT_PRIMARY,
            border: Border {
                color: border_color,
                width: 1.0,
                radius: 6.0.into(),
            },
            ..button::Style::default()
        }
    }
}

/// Black backdrop behind a fullscreen video tile, visible in the letterbox bars.
pub fn video_tile_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::BLACK)),
        ..container::Style::default()
    }
}

/// Corner radius of a video on the stage; the picture is rounded to match.
pub const VIDEO_CORNER_RADIUS: f32 = 12.0;

/// A video on the stage: black until its first picture, rounded, and lifted off the canvas by
/// a soft shadow so dark pictures do not melt into it.
pub fn video_frame_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::BLACK)),
        border: Border {
            radius: VIDEO_CORNER_RADIUS.into(),
            ..Border::default()
        },
        shadow: Shadow {
            color: Color::from_rgba(0.0, 0.0, 0.0, 0.45),
            offset: Vector::new(0.0, 6.0),
            blur_radius: 24.0,
        },
        ..container::Style::default()
    }
}

/// The outline drawn over a video's edge: a faint hairline, or green while its owner speaks.
pub fn video_frame_outline_style(speaking: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        border: Border {
            color: if speaking {
                SPEAKING_GREEN
            } else {
                Color::from_rgba(1.0, 1.0, 1.0, 0.08)
            },
            width: if speaking { 2.0 } else { 1.0 },
            radius: VIDEO_CORNER_RADIUS.into(),
        },
        ..container::Style::default()
    }
}

/// A small round status light, such as the dot on a stream's format badge.
pub fn status_dot_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

/// A pill-shaped toggle, such as a stream in the voice stage's switcher; `active` while what it
/// stands for is shown.
pub fn chip_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let bg = match (active, hovered) {
            (true, true) => Color::from_rgb(0.28, 0.33, 0.43),
            (true, false) => CHANNEL_ACTIVE,
            (false, true) => Color::from_rgb(0.26, 0.30, 0.38),
            (false, false) => BG_CARD,
        };
        let border_color = if hovered {
            Color::from_rgb(0.42, 0.47, 0.58)
        } else {
            BORDER_SUBTLE
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active || hovered {
                TEXT_PRIMARY
            } else {
                Color::from_rgb(0.84, 0.87, 0.92)
            },
            border: Border {
                color: border_color,
                width: 1.0,
                radius: 999.0.into(),
            },
            ..button::Style::default()
        }
    }
}

/// High-contrast solid crimson `LIVE` pill shown on active stream tiles and sidebar rows.
pub fn live_badge_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(LIVE_RED)),
        text_color: Some(Color::WHITE),
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

/// Interactive `LIVE` badge button shown on a streaming participant's card.
pub fn live_badge_button(_theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Background::Color(if hovered {
            LIVE_RED_HOVER
        } else {
            LIVE_RED
        })),
        text_color: Color::WHITE,
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
        ..button::Style::default()
    }
}

/// Interactive broadcast tile on the voice stage grid for an active screen share: matches the
/// participant card's dark slate surface, with a subtle highlight border at rest and a stronger
/// accent edge plus soft elevation on hover.
pub fn stream_tile_button(_theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Background::Color(if hovered {
            Color::from_rgb(0.20, 0.23, 0.29)
        } else {
            BG_CARD
        })),
        text_color: TEXT_PRIMARY,
        border: Border {
            color: if hovered {
                ACCENT
            } else {
                Color { a: 0.45, ..ACCENT }
            },
            width: if hovered { 2.0 } else { 1.5 },
            radius: 12.0.into(),
        },
        shadow: if hovered {
            Shadow {
                color: Color::from_rgba(0.0, 0.0, 0.0, 0.35),
                offset: Vector::new(0.0, 6.0),
                blur_radius: 16.0,
            }
        } else {
            Shadow::default()
        },
        ..button::Style::default()
    }
}

/// Soft dark inner preview area inside a voice-stage screen-share tile.
pub fn stream_preview_well_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.11, 0.13, 0.17))),
        border: Border {
            color: Color::from_rgba(1.0, 1.0, 1.0, 0.06),
            width: 1.0,
            radius: 8.0.into(),
        },
        ..container::Style::default()
    }
}

/// Subtle dark-slate slider matching the stage surface, with a soft muted fill and compact thumb.
pub fn slider_style(_theme: &Theme, status: slider::Status) -> slider::Style {
    let active = matches!(status, slider::Status::Hovered | slider::Status::Dragged);
    let fill = if active {
        CONTROL_FILL_ACTIVE
    } else {
        CONTROL_FILL
    };
    let handle_color = if active {
        TEXT_PRIMARY
    } else {
        Color::from_rgb(0.84, 0.87, 0.92)
    };
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(fill),
                Background::Color(Color::from_rgb(0.25, 0.28, 0.35)),
            ),
            width: 4.0,
            border: Border {
                radius: 999.0.into(),
                ..Border::default()
            },
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Circle { radius: 5.5 },
            background: Background::Color(handle_color),
            border_width: 0.0,
            border_color: Color::TRANSPARENT,
        },
    }
}

/// Fill of a primary action button (Start Mic Test, Connect, Update): the only solid green fill
/// on a page, so the main action stands out from switches and selections.
const PRIMARY_GREEN: Color = Color::from_rgb(0.18, 0.52, 0.34);

/// A page's main action: solid green, or solid red when `danger` (it stops something running).
pub fn primary_button(danger: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let bg = match (danger, hovered) {
            (true, true) => Color::from_rgb(0.94, 0.38, 0.40),
            (true, false) => DANGER_RED,
            (false, true) => Color::from_rgb(0.21, 0.60, 0.39),
            (false, false) => PRIMARY_GREEN,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: TEXT_PRIMARY,
            border: Border {
                radius: 6.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

/// A button that closes a page (Done): brighter than secondary buttons, without the green of a
/// primary action.
pub fn done_button(_theme: &Theme, status: button::Status) -> button::Style {
    let bg = match status {
        button::Status::Hovered | button::Status::Pressed => Color::from_rgb(0.34, 0.38, 0.47),
        _ => Color::from_rgb(0.28, 0.32, 0.40),
    };
    button::Style {
        background: Some(Background::Color(bg)),
        text_color: TEXT_PRIMARY,
        border: Border {
            color: Color::from_rgb(0.42, 0.47, 0.58),
            width: 1.0,
            radius: 6.0.into(),
        },
        ..button::Style::default()
    }
}

/// A quiet text button for an action that deletes something (Remove): muted until hovered, then
/// red.
pub fn ghost_danger_button(_theme: &Theme, status: button::Status) -> button::Style {
    ghost_tinted(DANGER_RED, status)
}

/// A quiet text button for an action that interrupts someone but removes nothing (Kick from
/// Voice): muted until hovered, then amber.
pub fn ghost_warn_button(_theme: &Theme, status: button::Status) -> button::Style {
    ghost_tinted(WARN_AMBER, status)
}

/// A button for an action that deletes something, beside bordered buttons (Revoke beside Copy):
/// muted red with a faint red edge, on a wash of red while hovered.
pub fn soft_danger_button(_theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Background::Color(if hovered {
            Color {
                a: 0.16,
                ..DANGER_RED
            }
        } else {
            Color::TRANSPARENT
        })),
        text_color: if hovered {
            DANGER_RED
        } else {
            Color::from_rgb(0.84, 0.48, 0.49)
        },
        border: Border {
            color: Color {
                a: if hovered { 0.55 } else { 0.3 },
                ..DANGER_RED
            },
            width: 1.0,
            radius: 6.0.into(),
        },
        ..button::Style::default()
    }
}

/// A borderless text button, muted until hovered, then in `tint` on a faint wash of it.
fn ghost_tinted(tint: Color, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Background::Color(if hovered {
            Color { a: 0.14, ..tint }
        } else {
            Color::TRANSPARENT
        })),
        text_color: if hovered { tint } else { TEXT_MUTED },
        border: Border {
            radius: 6.0.into(),
            ..Border::default()
        },
        ..button::Style::default()
    }
}

/// A way back to a voice call that is going on (Voice Stage): a translucent wash and faint edge
/// of green, so it stays noticeable without outshining the chat.
pub fn soft_green_button(_theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: Some(Background::Color(Color {
            a: if hovered { 0.22 } else { 0.12 },
            ..SPEAKING_GREEN
        })),
        text_color: Color::from_rgb(0.62, 0.92, 0.74),
        border: Border {
            color: Color {
                a: 0.35,
                ..SPEAKING_GREEN
            },
            width: 1.0,
            radius: 6.0.into(),
        },
        ..button::Style::default()
    }
}

/// A borderless switch for a panel (the members drawer): muted until hovered, and lit while
/// `active` (the panel is shown).
pub fn ghost_toggle_button(active: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let bg = match (active, hovered) {
            (true, _) => CHANNEL_ACTIVE,
            (false, true) => Color::from_rgb(0.20, 0.22, 0.28),
            (false, false) => Color::TRANSPARENT,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if active || hovered {
                TEXT_PRIMARY
            } else {
                TEXT_MUTED
            },
            border: Border {
                radius: 6.0.into(),
                ..Border::default()
            },
            ..button::Style::default()
        }
    }
}

/// The rounded box holding the message composer's attach button, input and Send button as one
/// piece.
pub fn composer_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.15, 0.17, 0.21))),
        border: Border {
            color: Color::from_rgba(1.0, 1.0, 1.0, 0.08),
            width: 1.0,
            radius: 10.0.into(),
        },
        ..container::Style::default()
    }
}

/// A text input with no box of its own, for one inside [`composer_style`].
pub fn bare_input_style(_theme: &Theme, _status: text_input::Status) -> text_input::Style {
    text_input::Style {
        background: Background::Color(Color::TRANSPARENT),
        border: Border::default(),
        icon: ICON,
        placeholder: Color {
            a: 0.75,
            ..TEXT_MUTED
        },
        value: TEXT_PRIMARY,
        selection: Color { a: 0.4, ..ACCENT },
    }
}

/// The composer's Send button: solid green once there is something to send, otherwise quiet
/// muted text.
pub fn send_button(ready: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |theme: &Theme, status: button::Status| {
        if ready {
            return primary_button(false)(theme, status);
        }
        button::Style {
            background: None,
            text_color: Color {
                a: 0.6,
                ..TEXT_MUTED
            },
            ..button::Style::default()
        }
    }
}

/// Muted text that brightens while hovered, for a value that is copied when clicked. It has no
/// padding or background, so it lines up with plain text around it.
pub fn copyable_text_button(_theme: &Theme, status: button::Status) -> button::Style {
    let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
    button::Style {
        background: None,
        text_color: if hovered { TEXT_PRIMARY } else { TEXT_MUTED },
        ..button::Style::default()
    }
}

/// The sunken bar holding a segmented control's options.
pub fn segmented_bar_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color::from_rgb(0.13, 0.14, 0.18))),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 8.0.into(),
        },
        ..container::Style::default()
    }
}

/// One option of a segmented control: the `selected` one is raised out of the bar.
pub fn segment_button(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let bg = match (selected, hovered) {
            (true, _) => Color::from_rgb(0.30, 0.34, 0.43),
            (false, true) => Color::from_rgb(0.20, 0.22, 0.28),
            (false, false) => Color::TRANSPARENT,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: if selected || hovered {
                TEXT_PRIMARY
            } else {
                TEXT_MUTED
            },
            border: Border {
                radius: 6.0.into(),
                ..Border::default()
            },
            shadow: if selected {
                Shadow {
                    color: Color::from_rgba(0.0, 0.0, 0.0, 0.3),
                    offset: Vector::new(0.0, 1.0),
                    blur_radius: 2.0,
                }
            } else {
                Shadow::default()
            },
            ..button::Style::default()
        }
    }
}

/// An on/off switch: filled with the same slate-blue as a slider's rail while on.
pub fn toggler_style(_theme: &Theme, status: toggler::Status) -> toggler::Style {
    let (on, hovered) = match status {
        toggler::Status::Active { is_toggled } | toggler::Status::Disabled { is_toggled } => {
            (is_toggled, false)
        }
        toggler::Status::Hovered { is_toggled } => (is_toggled, true),
    };
    let background = match (on, hovered) {
        (true, true) => CONTROL_FILL_ACTIVE,
        (true, false) => CONTROL_FILL,
        (false, true) => Color::from_rgb(0.32, 0.36, 0.44),
        (false, false) => Color::from_rgb(0.27, 0.30, 0.37),
    };
    toggler::Style {
        background: Background::Color(background),
        background_border_width: 0.0,
        background_border_color: Color::TRANSPARENT,
        foreground: Background::Color(if on {
            TEXT_PRIMARY
        } else {
            Color::from_rgb(0.72, 0.76, 0.83)
        }),
        foreground_border_width: 0.0,
        foreground_border_color: Color::TRANSPARENT,
        text_color: None,
        border_radius: None,
        padding_ratio: 0.15,
    }
}

/// A key name shown as a hint beside the button it triggers, such as `Esc` beside Done.
pub fn keycap_style(_theme: &Theme) -> container::Style {
    container::Style {
        text_color: Some(TEXT_MUTED),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 4.0.into(),
        },
        ..container::Style::default()
    }
}

/// The empty track of a live level meter; the bar is `level_color`.
pub fn level_meter_style(level_color: Color) -> impl Fn(&Theme) -> progress_bar::Style {
    move |_theme: &Theme| progress_bar::Style {
        background: Background::Color(Color::from_rgb(0.25, 0.28, 0.35)),
        bar: Background::Color(level_color),
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
    }
}

/// A slider drawn over a level meter: no rail of its own, only a bar-shaped handle that marks
/// the threshold on the meter.
pub fn threshold_slider_style(_theme: &Theme, status: slider::Status) -> slider::Style {
    let active = matches!(status, slider::Status::Hovered | slider::Status::Dragged);
    slider::Style {
        rail: slider::Rail {
            backgrounds: (
                Background::Color(Color::TRANSPARENT),
                Background::Color(Color::TRANSPARENT),
            ),
            width: 0.0,
            border: Border::default(),
        },
        handle: slider::Handle {
            shape: slider::HandleShape::Rectangle {
                width: 4,
                border_radius: 2.0.into(),
            },
            background: Background::Color(if active {
                TEXT_PRIMARY
            } else {
                Color::from_rgb(0.84, 0.87, 0.92)
            }),
            border_width: 1.0,
            border_color: BG_CARD,
        },
    }
}

/// A participant in the compact strip under a watched stream, outlined green while speaking.
pub fn participant_chip_style(speaking: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: if speaking { SPEAKING_GREEN } else { DIVIDER },
            width: if speaking { 2.0 } else { 1.0 },
            radius: 999.0.into(),
        },
        ..container::Style::default()
    }
}

/// Filmstrip thumbnail container with dark card chrome and speaking highlight.
pub fn filmstrip_tile_style(speaking: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: if speaking {
                SPEAKING_GREEN
            } else {
                BORDER_SUBTLE
            },
            width: if speaking { 2.0 } else { 1.0 },
            radius: 8.0.into(),
        },
        ..container::Style::default()
    }
}

/// A file attached to a message, or uploading in the composer.
pub fn attachment_card_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_CARD)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..container::Style::default()
    }
}

/// Backgrounds of avatars that have no picture.
const AVATAR_COLORS: [Color; 8] = [
    Color::from_rgb(0.35, 0.56, 0.96),
    Color::from_rgb(0.20, 0.66, 0.55),
    Color::from_rgb(0.80, 0.45, 0.20),
    Color::from_rgb(0.62, 0.42, 0.90),
    Color::from_rgb(0.85, 0.33, 0.50),
    Color::from_rgb(0.40, 0.62, 0.25),
    Color::from_rgb(0.75, 0.58, 0.15),
    Color::from_rgb(0.30, 0.55, 0.70),
];

/// The background of an avatar without a picture, always the same for the same `seed` (a user
/// ID).
pub fn avatar_color(seed: &str) -> Color {
    let sum = seed.bytes().fold(0u32, |sum, b| {
        sum.wrapping_mul(31).wrapping_add(u32::from(b))
    });
    AVATAR_COLORS[sum as usize % AVATAR_COLORS.len()]
}

/// A round avatar without a picture, showing an initial on `color`.
pub fn avatar_placeholder_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(color)),
        border: Border {
            radius: 999.0.into(),
            ..Border::default()
        },
        ..container::Style::default()
    }
}

/// The ring around a voice participant's avatar: green while they speak.
pub fn avatar_ring_style(speaking: bool) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        border: Border {
            color: if speaking {
                SPEAKING_GREEN
            } else {
                Color::TRANSPARENT
            },
            width: 2.0,
            radius: 999.0.into(),
        },
        ..container::Style::default()
    }
}

/// The dot in the corner of a member's avatar: green while they are online, ringed in `ring`,
/// the colour behind the avatar, so it looks cut out of it.
pub fn presence_dot_style(online: bool, ring: Color) -> impl Fn(&Theme) -> container::Style {
    ringed_dot_style(
        if online {
            SPEAKING_GREEN
        } else {
            BORDER_SUBTLE
        },
        ring,
    )
}

/// A dot of `fill` ringed in `ring`, the colour behind it, so it looks cut out of what it sits
/// on, such as the status dot on a server's rail icon.
pub fn ringed_dot_style(fill: Color, ring: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        background: Some(Background::Color(fill)),
        border: Border {
            color: ring,
            width: 2.0,
            radius: 999.0.into(),
        },
        ..container::Style::default()
    }
}

/// An empty dot outlined in `color`, such as in the saved servers for one we are not connected
/// to.
pub fn hollow_dot_style(color: Color) -> impl Fn(&Theme) -> container::Style {
    move |_theme: &Theme| container::Style {
        border: Border {
            color,
            width: 1.5,
            radius: 999.0.into(),
        },
        ..container::Style::default()
    }
}

/// Stands in for an image while it loads, or if it can't be shown.
pub fn image_placeholder_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_RAIL)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 6.0.into(),
        },
        ..container::Style::default()
    }
}

/// Covers the chat while files are dragged over the window.
pub fn drop_overlay_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(Color {
            a: 0.85,
            ..BG_STAGE
        })),
        border: Border {
            color: ACCENT,
            width: 2.0,
            radius: 8.0.into(),
        },
        ..container::Style::default()
    }
}

/// The image viewer's panel over the dimmed window.
pub fn image_viewer_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(BG_RAIL)),
        border: Border {
            color: BORDER_SUBTLE,
            width: 1.0,
            radius: 8.0.into(),
        },
        ..container::Style::default()
    }
}

/// Selectable screen/window preview card in the Share Screen picker modal: the `selected` one
/// is edged in the slate-blue of switches and segmented controls.
pub fn share_preview_card(selected: bool) -> impl Fn(&Theme, button::Status) -> button::Style {
    move |_theme: &Theme, status: button::Status| {
        let hovered = matches!(status, button::Status::Hovered | button::Status::Pressed);
        let bg = match (selected, hovered) {
            (true, _) => Color::from_rgb(0.21, 0.24, 0.31),
            (false, true) => Color::from_rgb(0.18, 0.20, 0.26),
            (false, false) => BG_SIDEBAR,
        };
        button::Style {
            background: Some(Background::Color(bg)),
            text_color: TEXT_PRIMARY,
            border: Border {
                color: if selected {
                    CONTROL_FILL
                } else {
                    BORDER_SUBTLE
                },
                width: if selected { 2.0 } else { 1.0 },
                radius: 8.0.into(),
            },
            ..button::Style::default()
        }
    }
}

/// The round check mark on the selected Share Screen preview: slate-blue, ringed in dark so it
/// stands out on bright pictures.
pub fn selected_badge_style(_theme: &Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(CONTROL_FILL)),
        border: Border {
            color: BG_RAIL,
            width: 1.5,
            radius: 999.0.into(),
        },
        ..container::Style::default()
    }
}
