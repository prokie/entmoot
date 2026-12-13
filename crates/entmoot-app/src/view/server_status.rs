//! How saved servers stand: the status dots on their rail icons and in the saved servers, the
//! rail's tooltips, and the status card shown in the main pane for a server we are not
//! connected to.

use std::f32::consts::TAU;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use entmoot_client_core::SavedServer;
use iced::widget::{Space, button, column, container, image, row, stack, text};
use iced::{Alignment, Color, Element, Font, Length};

use super::sidebar::server_monogram;
use crate::state::ServerStatus;
use crate::{EntmootApp, Message, theme};

/// Opacity of the icon of a server we hold no session with.
pub(super) const OFFLINE_OPACITY: f32 = 0.6;

/// Width of the dot in the corner of a server's rail icon, ring included.
const RAIL_DOT_SIZE: f32 = 12.0;

/// Width of the dot before a saved server's name, and in its status card.
const LIST_DOT_SIZE: f32 = 8.0;

/// Width of a server's picture on its status card.
const CARD_BADGE_SIZE: f32 = 48.0;

/// How long one beat of a connecting server's dot takes.
const PULSE_PERIOD: Duration = Duration::from_millis(1400);

/// Where beats are counted from, so all pulsing dots beat together.
static PULSE_EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

/// The opacity of a pulsing dot at `now`, from 0.3 to 1.
fn pulse_opacity(now: Instant) -> f32 {
    let beats =
        now.saturating_duration_since(*PULSE_EPOCH).as_secs_f32() / PULSE_PERIOD.as_secs_f32();
    0.65 + 0.35 * (TAU * beats.fract()).cos()
}

/// The colour of `status`'s dot, pulsing while connecting; none while not connected.
fn dot_color(status: ServerStatus<'_>) -> Option<Color> {
    match status {
        ServerStatus::Connected => Some(theme::SPEAKING_GREEN),
        ServerStatus::Connecting | ServerStatus::Reconnecting => Some(Color {
            a: pulse_opacity(Instant::now()),
            ..theme::WARN_AMBER
        }),
        ServerStatus::Failed(_) => Some(theme::MUTED_RED),
        ServerStatus::NotConnected => None,
    }
}

/// `icon`, a server's rail icon `size` pixels wide, with `status`'s dot in its bottom right
/// corner, cut out of the rail.
pub(super) fn with_rail_dot<'a>(
    icon: impl Into<Element<'a, Message>>,
    size: f32,
    status: ServerStatus<'_>,
) -> Element<'a, Message> {
    // Always a layer, so the icon keeps its place in the widget tree as the status changes.
    let dot: Element<'a, Message> = match dot_color(status) {
        Some(color) => container(Space::new().width(RAIL_DOT_SIZE).height(RAIL_DOT_SIZE))
            .style(theme::ringed_dot_style(color, theme::BG_RAIL))
            .into(),
        None => Space::new().into(),
    };
    stack![
        icon.into(),
        container(dot).align_right(size).align_bottom(size)
    ]
    .into()
}

/// The dot saying how `status` stands before a saved server's name: hollow while not
/// connected.
pub(super) fn list_dot<'a>(status: ServerStatus<'_>) -> Element<'a, Message> {
    let dot = container(Space::new().width(LIST_DOT_SIZE).height(LIST_DOT_SIZE));
    match dot_color(status) {
        Some(color) => dot.style(theme::status_dot_style(color)),
        None => dot.style(theme::hollow_dot_style(theme::TEXT_MUTED)),
    }
    .into()
}

/// The tooltip of server `name`'s rail icon.
pub(super) fn rail_tip(name: &str, status: ServerStatus<'_>) -> String {
    match status {
        ServerStatus::Connected => format!("{name} · Connected"),
        ServerStatus::Connecting => format!("{name} · Connecting…"),
        ServerStatus::Reconnecting => format!("{name} · Reconnecting…"),
        ServerStatus::Failed(reason) => format!("{name} · Unreachable ({reason})"),
        ServerStatus::NotConnected => format!("{name} · Not connected — click to connect"),
    }
}

/// Server `name`'s picture (or initials), `size` pixels wide, at `opacity`.
fn server_badge<'a>(
    picture: Option<&image::Handle>,
    name: &str,
    size: f32,
    opacity: f32,
) -> Element<'a, Message> {
    match picture {
        Some(handle) => image(handle.clone())
            .width(size)
            .height(size)
            .border_radius(size / 4.0)
            .opacity(opacity)
            .into(),
        None => container(text(server_monogram(name)).size(size * 0.4).color(Color {
            a: opacity,
            ..theme::TEXT_PRIMARY
        }))
        .center(size)
        .style(theme::server_badge_style)
        .into(),
    }
}

impl EntmootApp {
    /// The status card of `srv`, saved server `idx`, which we are not connected to: that we
    /// are connecting to it (with Cancel), or why that failed (with Retry), and Remove Server.
    pub(super) fn view_offline_server<'a>(
        &'a self,
        idx: usize,
        srv: &'a SavedServer,
    ) -> Element<'a, Message> {
        let status = self.server_status(&srv.host, srv.port);
        let connecting = matches!(
            status,
            ServerStatus::Connecting | ServerStatus::Reconnecting
        );
        let badge = server_badge(
            self.server_avatars.get(&(srv.host.clone(), srv.port)),
            &srv.name,
            CARD_BADGE_SIZE,
            if connecting { 1.0 } else { OFFLINE_OPACITY },
        );
        let header = row![
            badge,
            column![
                text(&srv.name).size(20).color(theme::TEXT_PRIMARY),
                text(format!("{}:{}", srv.host, srv.port))
                    .size(12)
                    .font(Font::MONOSPACE)
                    .color(theme::TEXT_MUTED),
            ]
            .spacing(2),
        ]
        .spacing(14)
        .align_y(Alignment::Center);

        let (label, reason) = match status {
            ServerStatus::Connecting | ServerStatus::Reconnecting => ("Connecting…", None),
            ServerStatus::Failed(reason) => ("Unreachable", Some(reason)),
            ServerStatus::Connected | ServerStatus::NotConnected => ("Not connected", None),
        };
        let mut status_row = row![
            list_dot(status),
            text(label).size(13).color(theme::TEXT_PRIMARY)
        ]
        .spacing(8)
        .align_y(Alignment::Center);
        if let Some(reason) = reason {
            status_row = status_row.push(
                text(format!("· {reason}"))
                    .size(13)
                    .color(theme::TEXT_MUTED),
            );
        }

        // While connecting, it stops trying instead of waiting for the server to answer.
        let (connect_label, on_press) = match status {
            ServerStatus::Connecting | ServerStatus::Reconnecting => (
                "Cancel",
                Message::CancelConnect {
                    host: srv.host.clone(),
                    port: srv.port,
                },
            ),
            ServerStatus::Failed(_) => ("Retry", Message::ConnectSavedServer(idx)),
            ServerStatus::Connected | ServerStatus::NotConnected => {
                ("Connect", Message::ConnectSavedServer(idx))
            }
        };
        let connect = button(text(connect_label).size(13))
            .padding([7, 16])
            .style(theme::toggle_button(false, !connecting))
            .on_press(on_press);
        let remove = button(text("Remove Server").size(12))
            .padding([5, 10])
            .style(theme::ghost_danger_button)
            .on_press_maybe(
                self.can_remove_saved(srv)
                    .then_some(Message::ShowRemoveSavedServer(idx)),
            );

        let card = column![
            header,
            status_row,
            row![remove, Space::new().width(Length::Fill), connect].align_y(Alignment::Center),
        ]
        .spacing(18);
        container(card)
            .padding(24)
            .width(Length::Fill)
            .max_width(420)
            .style(theme::card_style)
            .into()
    }
}
