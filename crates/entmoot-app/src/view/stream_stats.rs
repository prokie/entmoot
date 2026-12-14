//! Video `Stream Stats` pill, left-aligned hover-to-peek / click-to-pin popover overlay,
//! structured section grouping, and anomaly highlighting matching the monospace audio debug HUD.

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget, overlay, renderer};
use iced::widget::text::Wrapping;
use iced::widget::{Column, Row, Space, button, container, row, text, tooltip};
use iced::{Alignment, Color, Element, Event, Font, Length, Point, Rectangle, Size, Vector, mouse};

use super::icons::{self, Icon};
use crate::{Message, theme};

/// Vertical space between the stream quality pill and the `Stream Stats` popover card.
const GAP: f32 = 6.0;
/// Minimum margin kept between the popover card and the window/stage edges.
const EDGE_MARGIN: f32 = 8.0;
/// Fixed width of the compact `Stream Stats` popover card so header spacers and hairlines stay
/// contained inside the card instead of expanding to full viewport width.
const POPOVER_WIDTH: f32 = 400.0;
/// Fixed width of the muted left-hand label column in the `Stream Stats` card.
const LABEL_WIDTH: f32 = 76.0;

/// Visual alert level shared with the voice debug HUD palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MetricSeverity {
    Normal,
    Warn,
    Danger,
}

impl MetricSeverity {
    pub(super) fn color(self) -> Color {
        match self {
            Self::Normal => theme::HUD_VALUE,
            Self::Warn => theme::WARN_AMBER,
            Self::Danger => theme::DANGER_RED,
        }
    }
}

/// Returns `true` when `backend_label` names a CPU software fallback rather than GPU acceleration.
pub(super) fn is_software_backend(backend_label: &str) -> bool {
    backend_label.to_ascii_lowercase().contains("software")
}

/// Video interarrival jitter severity: amber at `>= 15 ms`, red at `>= 30 ms`.
pub(super) fn jitter_severity(jitter_ms: f32) -> MetricSeverity {
    if jitter_ms >= 30.0 {
        MetricSeverity::Danger
    } else if jitter_ms >= 15.0 {
        MetricSeverity::Warn
    } else {
        MetricSeverity::Normal
    }
}

/// Worst displayed frame gap severity: amber when exceeding `2×` the target frame interval or
/// `>= 50 ms`, red on severe stalls (`>= 100 ms`).
///
/// When the sender itself paused (static/VFR screen capture where `sender_ms` already exceeds the
/// steady cadence), only the extra stall added by the network or viewer (`shown - sender`) is
/// flagged, so a static image does not trigger false warnings.
pub(super) fn frame_gap_severity(
    shown_ms: Option<f32>,
    sender_ms: Option<f32>,
    target_fps: Option<u32>,
) -> MetricSeverity {
    let Some(shown_ms) = shown_ms else {
        return MetricSeverity::Normal;
    };
    let steady_warn_ms = target_fps
        .filter(|&fps| fps > 0)
        .map_or(50.0, |fps| (2_000.0 / fps as f32).min(50.0));
    if let Some(sender_ms) = sender_ms
        && sender_ms > steady_warn_ms
    {
        let added_ms = (shown_ms - sender_ms).max(0.0);
        return if added_ms >= 100.0 {
            MetricSeverity::Danger
        } else if added_ms >= 50.0 {
            MetricSeverity::Warn
        } else {
            MetricSeverity::Normal
        };
    }
    if shown_ms >= 100.0 {
        MetricSeverity::Danger
    } else if shown_ms >= 50.0 || shown_ms > steady_warn_ms {
        MetricSeverity::Warn
    } else {
        MetricSeverity::Normal
    }
}

/// Dropped-frames severity: amber when `> 0`, red when actively dropping (`>= 1.0` frames/s).
pub(super) fn dropped_severity(frames_dropped: u64, drop_rate_fps: Option<f64>) -> MetricSeverity {
    if frames_dropped == 0 {
        MetricSeverity::Normal
    } else if drop_rate_fps.is_some_and(|rate| rate >= 1.0) {
        MetricSeverity::Danger
    } else {
        MetricSeverity::Warn
    }
}

/// One styled text segment inside a `Stream Stats` row value.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StatsSpan {
    pub text: String,
    pub color: Color,
    pub mono: bool,
}

impl StatsSpan {
    /// Nominal monospace value span (`theme::HUD_VALUE`).
    pub(super) fn value(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: theme::HUD_VALUE,
            mono: true,
        }
    }

    /// Monospace value span colored by `severity`.
    pub(super) fn with_severity(text: impl Into<String>, severity: MetricSeverity) -> Self {
        Self {
            text: text.into(),
            color: severity.color(),
            mono: true,
        }
    }

    /// Secondary muted monospace span (e.g. parenthetical context next to a highlighted metric).
    pub(super) fn muted(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            color: theme::TEXT_MUTED,
            mono: true,
        }
    }
}

/// One two-column row in the `Stream Stats` popover card.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StatsRow {
    pub label: &'static str,
    pub spans: Vec<StatsSpan>,
}

impl StatsRow {
    /// Row with a single nominal monospace value.
    pub(super) fn simple(label: &'static str, value: impl Into<String>) -> Self {
        Self {
            label,
            spans: vec![StatsSpan::value(value)],
        }
    }

    /// Row with a single monospace value colored by `severity`.
    pub(super) fn colored(
        label: &'static str,
        value: impl Into<String>,
        severity: MetricSeverity,
    ) -> Self {
        Self {
            label,
            spans: vec![StatsSpan::with_severity(value, severity)],
        }
    }

    /// Concatenated plain text of all value spans (useful in unit tests).
    #[cfg(test)]
    pub(super) fn plain_value(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }
}

/// One hairline-separated section of rows (`Format`, `Timing & Health`, or `Audio`).
#[derive(Debug, Clone, PartialEq)]
pub(super) struct StatsSection {
    pub rows: Vec<StatsRow>,
}

/// A tile's corner badge: its format (`1440p60 • AV1`) or a status, and the grouped stats shown
/// when hovered or pinned.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct TileBadge {
    pub label: String,
    /// Whether frames are flowing (a green light) rather than awaited (amber).
    pub live: bool,
    /// Hairline-separated sections of the `Stream Stats` popover; empty for a bare status.
    pub sections: Vec<StatsSection>,
}

impl TileBadge {
    pub(super) fn has_stats(&self) -> bool {
        self.sections.iter().any(|s| !s.rows.is_empty())
    }
}

/// Renders `badge` as a top-left corner pill: bare translucent pill when it carries no stats
/// (e.g. `"Waiting for a keyframe…"`), or a clickable pill with hover-to-peek and click-to-pin
/// `Stream Stats` popover anchored left-aligned beneath it inside the video frame.
pub(super) fn view_stream_stats_badge<'a>(
    track_id: u32,
    badge: &TileBadge,
    pinned: bool,
    min_x: f32,
) -> Element<'a, Message> {
    let light = if badge.live {
        theme::SPEAKING_GREEN
    } else {
        theme::WARN_AMBER
    };

    if !badge.has_stats() {
        return container(
            row![
                container(Space::new().width(7).height(7)).style(theme::status_dot_style(light)),
                text(badge.label.clone())
                    .size(11)
                    .color(theme::TEXT_PRIMARY)
                    .wrapping(Wrapping::None),
            ]
            .spacing(6)
            .align_y(Alignment::Center),
        )
        .padding([3, 8])
        .style(theme::video_overlay_pill_style)
        .into();
    }

    let mut pill_content = row![
        container(Space::new().width(7).height(7)).style(theme::status_dot_style(light)),
        text(badge.label.clone())
            .size(11)
            .color(theme::TEXT_PRIMARY)
            .wrapping(Wrapping::None),
    ]
    .spacing(6)
    .align_y(Alignment::Center);
    if pinned {
        pill_content = pill_content.push(icons::icon(Icon::Pin, 10.0, theme::MENTION_TEXT));
    }
    let pill = button(pill_content)
        .padding([3, 8])
        .style(theme::video_overlay_pill_button(pinned))
        .on_press(Message::TogglePinStreamStats(track_id));

    let card = view_stats_card(&badge.sections, pinned);
    StreamStatsAnchor {
        anchor: pill.into(),
        popup: card,
        pinned,
        min_x,
    }
    .into()
}

/// Builds the `Stream Stats` popover card with header, hairline-separated sections, and monospace
/// right-hand values.
fn view_stats_card<'a>(sections: &[StatsSection], pinned: bool) -> Element<'a, Message> {
    let mut header = row![
        text("Stream Stats")
            .size(12)
            .font(super::BOLD)
            .color(theme::TEXT_PRIMARY)
            .wrapping(Wrapping::None),
        Space::new().width(Length::Fill),
    ]
    .spacing(12)
    .align_y(Alignment::Center);

    if pinned {
        let unpin_btn = super::with_tooltip(
            button(icons::icon(Icon::X, 13.0, theme::ICON))
                .padding(3)
                .style(theme::subtle_action_button)
                .on_press(Message::UnpinStreamStats),
            "Unpin",
            tooltip::Position::Top,
        );
        header = header.push(unpin_btn);
    } else {
        header = header.push(
            text("Click to pin")
                .size(10)
                .color(theme::TEXT_HINT)
                .wrapping(Wrapping::None),
        );
    }

    let mut body = Column::new().spacing(7).push(header);
    for (idx, section) in sections.iter().filter(|s| !s.rows.is_empty()).enumerate() {
        if idx > 0 {
            body = body.push(super::hairline());
        }
        let mut group = Column::new().spacing(4);
        for row_data in &section.rows {
            let wrap_mode = if row_data.spans.len() == 1 {
                Wrapping::Word
            } else {
                Wrapping::None
            };
            let mut values = Row::new().align_y(Alignment::Center);
            for span in &row_data.spans {
                let mut t = text(span.text.clone())
                    .size(11)
                    .color(span.color)
                    .wrapping(wrap_mode);
                if span.mono {
                    t = t.font(Font::MONOSPACE);
                }
                values = values.push(t);
            }
            group = group.push(
                row![
                    text(row_data.label)
                        .size(11)
                        .color(theme::TEXT_MUTED)
                        .width(LABEL_WIDTH)
                        .wrapping(Wrapping::None),
                    values.wrap().vertical_spacing(2),
                ]
                .spacing(10)
                .align_y(Alignment::Start),
            );
        }
        body = body.push(group);
    }

    container(body)
        .width(POPOVER_WIDTH)
        .padding(12)
        .style(theme::menu_style)
        .into()
}

/// Internal hover/unpin transition state for [`StreamStatsAnchor`].
#[derive(Default)]
struct AnchorState {
    hovered: bool,
    was_pinned: bool,
    /// Set when the user clicks a pinned pill to unpin it while the cursor is still over the pill,
    /// so the popover hides immediately until the cursor leaves and re-enters.
    suppress_hover_until_leave: bool,
}

/// Custom anchor widget that shows a left-aligned `Stream Stats` overlay either on hover-to-peek
/// or persistently when `pinned` is true.
struct StreamStatsAnchor<'a, Message> {
    anchor: Element<'a, Message>,
    popup: Element<'a, Message>,
    pinned: bool,
    min_x: f32,
}

impl<Message: Clone> Widget<Message, iced::Theme, iced::Renderer>
    for StreamStatsAnchor<'_, Message>
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<AnchorState>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(AnchorState::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.anchor), Tree::new(&self.popup)]
    }

    fn diff(&self, tree: &mut Tree) {
        let state = tree.state.downcast_mut::<AnchorState>();
        if state.was_pinned && !self.pinned && state.hovered {
            state.suppress_hover_until_leave = true;
        }
        state.was_pinned = self.pinned;
        tree.diff_children(&[&self.anchor, &self.popup]);
    }

    fn size(&self) -> Size<Length> {
        self.anchor.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.anchor
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.anchor
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<AnchorState>();
        let now_hovered = cursor.is_over(layout.bounds());
        if now_hovered != state.hovered {
            state.hovered = now_hovered;
            if !now_hovered {
                state.suppress_hover_until_leave = false;
            }
            shell.request_redraw();
        }
        self.anchor.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.anchor.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.anchor.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        let state = tree.state.downcast_ref::<AnchorState>();
        let show_popup = self.pinned || (state.hovered && !state.suppress_hover_until_leave);
        let [anchor_tree, popup_tree] = tree.children.as_mut_slice() else {
            return None;
        };
        let anchor_overlay = self.anchor.as_widget_mut().overlay(
            anchor_tree,
            layout,
            renderer,
            viewport,
            translation,
        );
        let popup_overlay = show_popup.then(|| {
            overlay::Element::new(Box::new(StreamStatsOverlay {
                anchor: layout.bounds() + translation,
                min_x: self.min_x,
                pinned: self.pinned,
                popup: &mut self.popup,
                tree: popup_tree,
            }))
        });
        match (anchor_overlay, popup_overlay) {
            (None, None) => None,
            (Some(only), None) | (None, Some(only)) => Some(only),
            (Some(a), Some(p)) => Some(overlay::Group::with_children(vec![a, p]).overlay()),
        }
    }
}

impl<'a, Message: Clone + 'a> From<StreamStatsAnchor<'a, Message>> for Element<'a, Message> {
    fn from(widget: StreamStatsAnchor<'a, Message>) -> Self {
        Element::new(widget)
    }
}

/// Floating `Stream Stats` popover anchored left-aligned beneath the stream quality pill.
struct StreamStatsOverlay<'a, 'b, Message> {
    anchor: Rectangle,
    min_x: f32,
    pinned: bool,
    popup: &'b mut Element<'a, Message>,
    tree: &'b mut Tree,
}

impl<Message: Clone> overlay::Overlay<Message, iced::Theme, iced::Renderer>
    for StreamStatsOverlay<'_, '_, Message>
{
    fn layout(&mut self, renderer: &iced::Renderer, bounds: Size) -> layout::Node {
        let max_width = POPOVER_WIDTH.min((bounds.width - EDGE_MARGIN * 2.0).max(200.0));
        let node = self.popup.as_widget_mut().layout(
            self.tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(max_width, bounds.height)),
        );
        let size = node.size();
        node.move_to(stats_popover_origin(self.anchor, size, bounds, self.min_x))
    }

    fn draw(
        &self,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.popup.as_widget().draw(
            self.tree,
            renderer,
            theme,
            style,
            layout,
            cursor,
            &layout.bounds(),
        );
    }

    fn operate(
        &mut self,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.popup
            .as_widget_mut()
            .operate(self.tree, layout, renderer, operation);
    }

    fn update(
        &mut self,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
    ) {
        if !self.pinned {
            return;
        }
        let bounds = layout.bounds();
        self.popup.as_widget_mut().update(
            self.tree, event, layout, cursor, renderer, clipboard, shell, &bounds,
        );
        if shell.is_event_captured() {
            return;
        }
        // Absorb clicks inside the pinned card so they do not trigger video double-click behind
        // it, while letting clicks outside pass through normally for hands-free live debugging.
        if cursor.is_over(bounds)
            && matches!(
                event,
                Event::Mouse(mouse::Event::ButtonPressed(_) | mouse::Event::ButtonReleased(_))
            )
        {
            shell.capture_event();
        }
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        if !self.pinned {
            return mouse::Interaction::None;
        }
        let bounds = layout.bounds();
        if !cursor.is_over(bounds) {
            return mouse::Interaction::None;
        }
        match self
            .popup
            .as_widget()
            .mouse_interaction(self.tree, layout, cursor, &bounds, renderer)
        {
            mouse::Interaction::None => mouse::Interaction::Idle,
            interaction => interaction,
        }
    }

    fn overlay<'c>(
        &'c mut self,
        layout: Layout<'c>,
        renderer: &iced::Renderer,
    ) -> Option<overlay::Element<'c, Message, iced::Theme, iced::Renderer>> {
        if !self.pinned {
            return None;
        }
        self.popup.as_widget_mut().overlay(
            self.tree,
            layout,
            renderer,
            &layout.bounds(),
            Vector::ZERO,
        )
    }
}

/// Computes the top-left origin of the `Stream Stats` popover of `size` anchored beneath `anchor`
/// within `window`, left-aligned to `anchor.x` and clamped inside `[min_x, window.width]` so it
/// stays inside the video stage without overflowing over the sidebar or clipping off-screen.
fn stats_popover_origin(anchor: Rectangle, size: Size, window: Size, min_x: f32) -> Point {
    let max_x = window.width - EDGE_MARGIN - size.width;
    let x = if max_x >= min_x {
        anchor.x.clamp(min_x, max_x)
    } else {
        max_x.max(0.0)
    };

    let below = anchor.y + anchor.height + GAP;
    let above = anchor.y - GAP - size.height;
    let max_y = (window.height - EDGE_MARGIN - size.height).max(EDGE_MARGIN);
    let y = if below + size.height <= window.height - EDGE_MARGIN {
        below
    } else if above >= EDGE_MARGIN {
        above
    } else {
        below.clamp(EDGE_MARGIN, max_y)
    };

    Point::new(x, y)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anomaly_thresholds_match_specification() {
        assert!(!is_software_backend("av1 (D3D11VA)"));
        assert!(!is_software_backend("hevc_nvenc (NVENC)"));
        assert!(is_software_backend("libdav1d (Software)"));
        assert!(is_software_backend("h264 (Software)"));

        assert_eq!(jitter_severity(0.0), MetricSeverity::Normal);
        assert_eq!(jitter_severity(14.9), MetricSeverity::Normal);
        assert_eq!(jitter_severity(15.0), MetricSeverity::Warn);
        assert_eq!(jitter_severity(29.9), MetricSeverity::Warn);
        assert_eq!(jitter_severity(30.0), MetricSeverity::Danger);

        // 60 fps steady sender (17 ms): frame interval = 16.67 ms, 2x = 33.33 ms
        assert_eq!(
            frame_gap_severity(None, Some(17.0), Some(60)),
            MetricSeverity::Normal
        );
        assert_eq!(
            frame_gap_severity(Some(33.0), Some(17.0), Some(60)),
            MetricSeverity::Normal
        );
        assert_eq!(
            frame_gap_severity(Some(34.0), Some(17.0), Some(60)),
            MetricSeverity::Warn
        );
        assert_eq!(
            frame_gap_severity(Some(100.0), Some(17.0), Some(60)),
            MetricSeverity::Danger
        );
        // 30 fps / unknown fps steady sender: >= 50 ms warns, >= 100 ms danger
        assert_eq!(
            frame_gap_severity(Some(49.0), Some(33.0), Some(30)),
            MetricSeverity::Normal
        );
        assert_eq!(
            frame_gap_severity(Some(50.0), Some(33.0), Some(30)),
            MetricSeverity::Warn
        );
        assert_eq!(
            frame_gap_severity(Some(50.0), None, None),
            MetricSeverity::Warn
        );
        // Static / VFR sender pause: only viewer/network-added delay warns
        assert_eq!(
            frame_gap_severity(Some(2005.0), Some(2000.0), Some(60)),
            MetricSeverity::Normal
        );
        assert_eq!(
            frame_gap_severity(Some(2060.0), Some(2000.0), Some(60)),
            MetricSeverity::Warn
        );
        assert_eq!(
            frame_gap_severity(Some(2120.0), Some(2000.0), Some(60)),
            MetricSeverity::Danger
        );

        assert_eq!(dropped_severity(0, None), MetricSeverity::Normal);
        assert_eq!(dropped_severity(0, Some(0.0)), MetricSeverity::Normal);
        assert_eq!(dropped_severity(5, None), MetricSeverity::Warn);
        assert_eq!(dropped_severity(5, Some(0.0)), MetricSeverity::Warn);
        assert_eq!(dropped_severity(5, Some(1.0)), MetricSeverity::Danger);
    }

    #[test]
    fn popover_anchors_left_aligned_beneath_pill_and_clamps_to_stage() {
        let stage_left = 324.0;
        let window = Size::new(1280.0, 800.0);
        let popup = Size::new(320.0, 280.0);
        let pill = |x, y| Rectangle::new(Point::new(x, y), Size::new(110.0, 22.0));

        // Normal: left-aligned directly beneath pill inside video frame.
        assert_eq!(
            stats_popover_origin(pill(358.0, 120.0), popup, window, stage_left),
            Point::new(358.0, 120.0 + 22.0 + GAP)
        );

        // Narrower window where pill + popup would overflow right edge: shifts left but stays
        // >= stage_left (never overflows onto the sidebar).
        assert_eq!(
            stats_popover_origin(
                pill(400.0, 120.0),
                popup,
                Size::new(660.0, 800.0),
                stage_left,
            ),
            Point::new(660.0 - EDGE_MARGIN - 320.0, 120.0 + 22.0 + GAP)
        );

        // Ultra-narrow window where stage is narrower than the card: clamps to right edge without
        // clipping off-screen.
        assert_eq!(
            stats_popover_origin(
                pill(358.0, 120.0),
                popup,
                Size::new(500.0, 800.0),
                stage_left,
            ),
            Point::new(500.0 - EDGE_MARGIN - 320.0, 120.0 + 22.0 + GAP)
        );

        // Near bottom edge: flips above the pill when there is room.
        assert_eq!(
            stats_popover_origin(pill(358.0, 600.0), popup, window, stage_left),
            Point::new(358.0, 600.0 - GAP - 280.0)
        );
    }

    #[test]
    fn popover_width_is_compact_and_stays_inside_video_stage() {
        assert!((380.0..=420.0).contains(&POPOVER_WIDTH));
        let stage_left = 324.0;
        let popup = Size::new(POPOVER_WIDTH, 280.0);
        let pill = Rectangle::new(Point::new(358.0, 120.0), Size::new(112.0, 22.0));

        // Standard window: left-aligned directly beneath pill inside the video frame.
        let standard = stats_popover_origin(pill, popup, Size::new(1280.0, 800.0), stage_left);
        assert_eq!(standard, Point::new(358.0, 148.0));
        assert!(standard.x >= stage_left);

        // Narrower window (740px wide, 416px stage): clamps right edge while staying >= stage_left.
        let narrow = stats_popover_origin(pill, popup, Size::new(740.0, 600.0), stage_left);
        assert_eq!(
            narrow,
            Point::new(740.0 - EDGE_MARGIN - POPOVER_WIDTH, 148.0)
        );
        assert!(narrow.x >= stage_left);
    }
}
