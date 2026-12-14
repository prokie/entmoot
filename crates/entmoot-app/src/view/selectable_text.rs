//! Selectable rich-text widget for chat messages.
//!
//! Supports click-and-drag highlighting across wrapped and multi-line text, double-click word
//! selection, triple-click whole-block selection, `Ctrl+C`/`Cmd+C` copy, and clickable links
//! (a click without dragging opens the link; dragging selects across it).

use std::borrow::Cow;
use std::sync::Arc;

use iced::advanced::layout::{self, Layout};
use iced::advanced::mouse;
use iced::advanced::renderer::{self, Quad, Renderer as _};
use iced::advanced::text::{
    self, Alignment, LineHeight, Paragraph as _, Renderer as _, Shaping, Span, Wrapping,
};
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget};
use iced::{
    Element, Event, Font, Length, Padding, Pixels, Point, Rectangle, Size, Vector, alignment,
    keyboard,
};

use crate::theme;

/// Minimum cursor movement (logical pixels) before a left-button press becomes a drag selection
/// rather than a link click.
const DRAG_THRESHOLD_PX: f32 = 3.0;
/// Width of the selection indicator drawn on an empty line inside a multi-line selection.
const EMPTY_LINE_SELECTION_WIDTH: f32 = 6.0;

/// Creates a selectable rich-text widget from a single list of spans, splitting embedded `'\n'`
/// characters into separate lines so drag-selection works seamlessly across hard breaks.
pub(super) fn selectable_spans<'a, Link, Message>(
    spans: Arc<[Span<'static, Link, Font>]>,
    is_selection_owner: bool,
    on_link_click: impl Fn(Link) -> Message + 'a,
    on_select: impl Fn(Option<String>) -> Message + 'a,
    on_copy: impl Fn(String) -> Message + 'a,
) -> SelectableRich<'a, Link, Message>
where
    Link: Clone + PartialEq + 'static,
{
    let lines = split_spans_on_newlines(&spans);
    selectable_lines(lines, is_selection_owner, on_link_click, on_select, on_copy)
}

/// Creates a selectable rich-text widget from pre-split lines of spans (such as a Markdown code
/// block), allowing drag-selection across multiple lines.
pub(super) fn selectable_lines<'a, Link, Message>(
    lines: Vec<Vec<Span<'static, Link, Font>>>,
    is_selection_owner: bool,
    on_link_click: impl Fn(Link) -> Message + 'a,
    on_select: impl Fn(Option<String>) -> Message + 'a,
    on_copy: impl Fn(String) -> Message + 'a,
) -> SelectableRich<'a, Link, Message>
where
    Link: Clone + PartialEq + 'static,
{
    SelectableRich {
        lines: if lines.is_empty() {
            vec![Vec::new()]
        } else {
            lines
        },
        size: Pixels(14.0),
        font: Font::DEFAULT,
        line_height: LineHeight::default(),
        wrapping: Wrapping::default(),
        width: Length::Shrink,
        is_selection_owner,
        on_link_click: Box::new(on_link_click),
        on_select: Box::new(on_select),
        on_copy: Box::new(on_copy),
    }
}

/// Rich text widget that supports mouse text selection and clickable links.
pub(super) struct SelectableRich<'a, Link, Message>
where
    Link: Clone + PartialEq + 'static,
{
    lines: Vec<Vec<Span<'static, Link, Font>>>,
    size: Pixels,
    font: Font,
    line_height: LineHeight,
    wrapping: Wrapping,
    width: Length,
    is_selection_owner: bool,
    on_link_click: Box<dyn Fn(Link) -> Message + 'a>,
    on_select: Box<dyn Fn(Option<String>) -> Message + 'a>,
    on_copy: Box<dyn Fn(String) -> Message + 'a>,
}

impl<'a, Link, Message> SelectableRich<'a, Link, Message>
where
    Link: Clone + PartialEq + 'static,
{
    /// Sets the default text size.
    pub(super) fn size(mut self, size: impl Into<Pixels>) -> Self {
        self.size = size.into();
        self
    }

    /// Sets the default font.
    pub(super) fn font(mut self, font: Font) -> Self {
        self.font = font;
        self
    }

    /// Sets the width of the widget.
    #[allow(dead_code)]
    pub(super) fn width(mut self, width: impl Into<Length>) -> Self {
        self.width = width.into();
        self
    }

    /// Sets the line wrapping strategy.
    #[allow(dead_code)]
    pub(super) fn wrapping(mut self, wrapping: Wrapping) -> Self {
        self.wrapping = wrapping;
        self
    }
}

/// Position inside a multi-line [`SelectableRich`] block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
struct TextPos {
    line: usize,
    /// Byte offset inside the line's concatenated plain text (always a UTF-8 char boundary).
    byte: usize,
}

/// Active selection range (anchor may be before or after focus).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Selection {
    anchor: TextPos,
    focus: TextPos,
}

impl Selection {
    fn ordered(self) -> (TextPos, TextPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TextConfig {
    bounds: Size,
    size: Pixels,
    line_height: LineHeight,
    font: Font,
    wrapping: Wrapping,
}

type RendererParagraph = <iced::Renderer as text::Renderer>::Paragraph;

struct LineState<Link> {
    base_spans: Vec<Span<'static, Link, Font>>,
    plain_text: String,
    render_spans: Vec<Span<'static, Link, Font>>,
    selected_span_indices: Vec<usize>,
    applied_selection: Option<(usize, usize)>,
    paragraph: RendererParagraph,
    y_offset: f32,
    height: f32,
}

impl<Link: Clone + PartialEq + 'static> LineState<Link> {
    fn new(base_spans: Vec<Span<'static, Link, Font>>) -> Self {
        let plain_text = base_spans
            .iter()
            .map(|span| span.text.as_ref())
            .collect::<String>();
        let render_spans = base_spans.clone();
        Self {
            base_spans,
            plain_text,
            render_spans,
            selected_span_indices: Vec::new(),
            applied_selection: None,
            paragraph: RendererParagraph::default(),
            y_offset: 0.0,
            height: 0.0,
        }
    }

    fn sync_paragraph(
        &mut self,
        desired_selection: Option<(usize, usize)>,
        cfg: TextConfig,
        force_reshape: bool,
    ) {
        let selection_changed = self.applied_selection != desired_selection;
        if selection_changed {
            match desired_selection {
                Some((start, end)) if start < end => {
                    let (spans, selected) = split_spans_for_selection(&self.base_spans, start, end);
                    self.render_spans = spans;
                    self.selected_span_indices = selected;
                }
                _ => {
                    self.render_spans = self.base_spans.clone();
                    self.selected_span_indices.clear();
                }
            }
            self.applied_selection = desired_selection;
        }

        let build = |spans: &[Span<'static, Link, Font>]| {
            RendererParagraph::with_spans(text::Text {
                content: spans,
                bounds: cfg.bounds,
                size: cfg.size,
                line_height: cfg.line_height,
                font: cfg.font,
                align_x: Alignment::Default,
                align_y: alignment::Vertical::Top,
                shaping: Shaping::Advanced,
                wrapping: cfg.wrapping,
            })
        };

        if force_reshape || selection_changed {
            self.paragraph = build(&self.render_spans);
        } else {
            match self.paragraph.compare(text::Text {
                content: (),
                bounds: cfg.bounds,
                size: cfg.size,
                line_height: cfg.line_height,
                font: cfg.font,
                align_x: Alignment::Default,
                align_y: alignment::Vertical::Top,
                shaping: Shaping::Advanced,
                wrapping: cfg.wrapping,
            }) {
                text::Difference::None => {}
                text::Difference::Bounds => self.paragraph.resize(cfg.bounds),
                text::Difference::Shape => self.paragraph = build(&self.render_spans),
            }
        }
    }
}

struct State<Link> {
    lines: Vec<LineState<Link>>,
    last_max_bounds: Size,
    selection: Option<Selection>,
    drag_anchor: TextPos,
    is_dragging: bool,
    dragged: bool,
    drag_origin: Point,
    pressed_link: Option<Link>,
    hovered_link: Option<(usize, Link)>,
    last_click: Option<mouse::Click>,
    was_selection_owner: bool,
}

impl<Link> Default for State<Link> {
    fn default() -> Self {
        Self {
            lines: Vec::new(),
            last_max_bounds: Size::INFINITE,
            selection: None,
            drag_anchor: TextPos::default(),
            is_dragging: false,
            dragged: false,
            drag_origin: Point::ORIGIN,
            pressed_link: None,
            hovered_link: None,
            last_click: None,
            was_selection_owner: false,
        }
    }
}

impl<Link: Clone + PartialEq + 'static> State<Link> {
    fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let texts: Vec<&str> = self.lines.iter().map(|l| l.plain_text.as_str()).collect();
        extract_selected_text(&texts, sel)
    }

    fn sync_all_selections(&mut self, cfg: TextConfig, force_reshape: bool) {
        let ordered = self.selection.map(Selection::ordered);
        for (i, line) in self.lines.iter_mut().enumerate() {
            let desired = line_selection_range(ordered, i, line.plain_text.len());
            line.sync_paragraph(desired, cfg, force_reshape);
        }
    }

    fn clear_if_revoked(&mut self, is_selection_owner: bool, cfg: TextConfig) -> bool {
        let revoked = self.was_selection_owner && !is_selection_owner && !self.is_dragging;
        self.was_selection_owner = is_selection_owner;
        if revoked && self.selection.take().is_some() {
            self.sync_all_selections(cfg, false);
            return true;
        }
        false
    }
}

impl<Link, Message> Widget<Message, iced::Theme, iced::Renderer>
    for SelectableRich<'_, Link, Message>
where
    Link: Clone + PartialEq + 'static,
{
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State<Link>>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::<Link>::default())
    }

    fn size(&self) -> Size<Length> {
        Size {
            width: self.width,
            height: Length::Shrink,
        }
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State<Link>>();
        let limits = limits.width(self.width).height(Length::Shrink);
        let max_bounds = limits.max();
        let cfg = TextConfig {
            bounds: max_bounds,
            size: self.size,
            line_height: self.line_height,
            font: self.font,
            wrapping: self.wrapping,
        };
        state.clear_if_revoked(self.is_selection_owner, cfg);

        let lines_changed = state.lines.len() != self.lines.len()
            || state
                .lines
                .iter()
                .zip(&self.lines)
                .any(|(cached, next)| cached.base_spans != *next);
        if lines_changed {
            state.selection = None;
            state.is_dragging = false;
            state.dragged = false;
            state.pressed_link = None;
            state.hovered_link = None;
            state.lines = self.lines.iter().cloned().map(LineState::new).collect();
        }

        state.last_max_bounds = max_bounds;
        state.sync_all_selections(cfg, lines_changed);

        let min_line_height = self.line_height.to_absolute(self.size).0;
        let mut y = 0.0f32;
        let mut max_width = 0.0f32;
        for line in &mut state.lines {
            let min = line.paragraph.min_bounds();
            line.y_offset = y;
            line.height = min.height.max(min_line_height);
            y += line.height;
            max_width = max_width.max(min.width);
        }

        layout::Node::new(limits.resolve(self.width, Length::Shrink, Size::new(max_width, y)))
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &iced::Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State<Link>>();
        let cfg = TextConfig {
            bounds: state.last_max_bounds,
            size: self.size,
            line_height: self.line_height,
            font: self.font,
            wrapping: self.wrapping,
        };
        if state.clear_if_revoked(self.is_selection_owner, cfg) {
            shell.request_redraw();
        }

        let bounds = layout.bounds();
        let prev_hover = state.hovered_link.clone();
        state.hovered_link = cursor
            .position_in(bounds)
            .and_then(|local| hit_link_at(&state.lines, local));
        if prev_hover != state.hovered_link {
            shell.request_redraw();
        }

        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if let Some(win_pos) = cursor.position_over(bounds) {
                    let click = mouse::Click::new(win_pos, mouse::Button::Left, state.last_click);
                    state.last_click = Some(click);
                    let local_pos = Point::ORIGIN + (win_pos - layout.position());
                    let hit = hit_position_clamped(&state.lines, local_pos);

                    match click.kind() {
                        mouse::click::Kind::Single => {
                            let had_selection = state.selection.take().is_some();
                            state.drag_anchor = hit;
                            state.is_dragging = true;
                            state.dragged = false;
                            state.drag_origin = win_pos;
                            state.pressed_link =
                                state.hovered_link.as_ref().map(|(_, link)| link.clone());
                            state.sync_all_selections(cfg, false);
                            if had_selection {
                                shell.publish((self.on_select)(None));
                            }
                            shell.request_redraw();
                            shell.capture_event();
                        }
                        mouse::click::Kind::Double => {
                            let (ws, we) = word_bounds(&state.lines[hit.line].plain_text, hit.byte);
                            state.selection = (ws < we).then_some(Selection {
                                anchor: TextPos {
                                    line: hit.line,
                                    byte: ws,
                                },
                                focus: TextPos {
                                    line: hit.line,
                                    byte: we,
                                },
                            });
                            state.is_dragging = false;
                            state.dragged = false;
                            state.pressed_link = None;
                            state.sync_all_selections(cfg, false);
                            shell.publish((self.on_select)(state.selected_text()));
                            shell.request_redraw();
                            shell.capture_event();
                        }
                        mouse::click::Kind::Triple => {
                            let last_line = state.lines.len().saturating_sub(1);
                            let last_byte =
                                state.lines.last().map_or(0, |line| line.plain_text.len());
                            let end = TextPos {
                                line: last_line,
                                byte: last_byte,
                            };
                            let start = TextPos::default();
                            state.selection = (start < end).then_some(Selection {
                                anchor: start,
                                focus: end,
                            });
                            state.is_dragging = false;
                            state.dragged = false;
                            state.pressed_link = None;
                            state.sync_all_selections(cfg, false);
                            shell.publish((self.on_select)(state.selected_text()));
                            shell.request_redraw();
                            shell.capture_event();
                        }
                    }
                } else if state.selection.take().is_some() || state.is_dragging {
                    state.is_dragging = false;
                    state.dragged = false;
                    state.pressed_link = None;
                    state.sync_all_selections(cfg, false);
                    shell.publish((self.on_select)(None));
                    shell.request_redraw();
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if state.is_dragging
                    && let Some(win_pos) = cursor.position()
                {
                    let local_pos = Point::ORIGIN + (win_pos - layout.position());
                    let focus = hit_position_clamped(&state.lines, local_pos);
                    if !state.dragged
                        && (win_pos.distance(state.drag_origin) > DRAG_THRESHOLD_PX
                            || focus != state.drag_anchor)
                    {
                        state.dragged = true;
                        state.pressed_link = None;
                    }
                    if state.dragged {
                        let next = (state.drag_anchor != focus).then_some(Selection {
                            anchor: state.drag_anchor,
                            focus,
                        });
                        if state.selection != next {
                            state.selection = next;
                            state.sync_all_selections(cfg, false);
                            shell.request_redraw();
                        }
                    }
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                if state.is_dragging {
                    state.is_dragging = false;
                    let pressed = state.pressed_link.take();
                    if !state.dragged {
                        if let Some(link) = pressed
                            && state
                                .hovered_link
                                .as_ref()
                                .is_some_and(|(_, hovered)| hovered == &link)
                        {
                            shell.publish((self.on_link_click)(link));
                        }
                    } else if let Some(text) = state.selected_text() {
                        shell.publish((self.on_select)(Some(text)));
                    }
                    state.dragged = false;
                }
            }
            Event::Keyboard(keyboard::Event::KeyPressed {
                key: keyboard::Key::Character(ch),
                modifiers,
                ..
            }) if modifiers.command() && ch.eq_ignore_ascii_case("c") => {
                if (self.is_selection_owner || state.is_dragging)
                    && let Some(text) = state.selected_text()
                {
                    shell.publish((self.on_copy)(text));
                    shell.capture_event();
                }
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State<Link>>();
        if state.is_dragging {
            return mouse::Interaction::Text;
        }
        if !cursor.is_over(layout.bounds()) {
            return mouse::Interaction::None;
        }
        if state.hovered_link.is_some() {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::Text
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        _theme: &iced::Theme,
        defaults: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let bounds = layout.bounds();
        if !bounds.intersects(viewport) {
            return;
        }

        let state = tree.state.downcast_ref::<State<Link>>();
        let origin = layout.position();

        for (line_idx, line) in state.lines.iter().enumerate() {
            let line_origin = Point::new(origin.x, origin.y + line.y_offset);
            let line_bounds = Rectangle::new(line_origin, Size::new(bounds.width, line.height));
            if !line_bounds.intersects(viewport) {
                continue;
            }

            let translation = line_origin - Point::ORIGIN;

            // 1. Span highlights (inline code, mention pills).
            for (span_idx, span) in line.render_spans.iter().enumerate() {
                if let Some(highlight) = span.highlight {
                    for region in line.paragraph.span_bounds(span_idx) {
                        let padded = Rectangle::new(
                            region.position() - Vector::new(span.padding.left, span.padding.top),
                            region.size() + Size::new(span.padding.x(), span.padding.y()),
                        );
                        renderer.fill_quad(
                            Quad {
                                bounds: padded + translation,
                                border: highlight.border,
                                ..Quad::default()
                            },
                            highlight.background,
                        );
                    }
                }
            }

            // 2. Selection highlight quads.
            if !line.selected_span_indices.is_empty() {
                for &sel_idx in &line.selected_span_indices {
                    for region in line.paragraph.span_bounds(sel_idx) {
                        renderer.fill_quad(
                            Quad {
                                bounds: region + translation,
                                ..Quad::default()
                            },
                            theme::SELECTION_BG,
                        );
                    }
                }
            } else if line.applied_selection == Some((0, 0)) {
                renderer.fill_quad(
                    Quad {
                        bounds: Rectangle::new(
                            line_origin,
                            Size::new(EMPTY_LINE_SELECTION_WIDTH, line.height),
                        ),
                        ..Quad::default()
                    },
                    theme::SELECTION_BG,
                );
            }

            // 3. Underlines (including hovered link) and strikethroughs.
            for (span_idx, span) in line.render_spans.iter().enumerate() {
                let is_hovered_link = !state.is_dragging
                    && span.link.as_ref().is_some_and(|link| {
                        state
                            .hovered_link
                            .as_ref()
                            .is_some_and(|(h_line, h_link)| *h_line == line_idx && h_link == link)
                    });
                if !(span.underline || span.strikethrough || is_hovered_link) {
                    continue;
                }

                let size = span.size.unwrap_or(self.size);
                let line_height = span
                    .line_height
                    .unwrap_or(self.line_height)
                    .to_absolute(size);
                let color = span.color.unwrap_or(defaults.text_color);
                let baseline =
                    translation + Vector::new(0.0, size.0 + (line_height.0 - size.0) / 2.0);
                let regions = line.paragraph.span_bounds(span_idx);

                if span.underline || is_hovered_link {
                    for region in &regions {
                        renderer.fill_quad(
                            Quad {
                                bounds: Rectangle::new(
                                    region.position() + baseline - Vector::new(0.0, size.0 * 0.08),
                                    Size::new(region.width, 1.0),
                                ),
                                ..Quad::default()
                            },
                            color,
                        );
                    }
                }
                if span.strikethrough {
                    for region in &regions {
                        renderer.fill_quad(
                            Quad {
                                bounds: Rectangle::new(
                                    region.position() + baseline - Vector::new(0.0, size.0 / 2.0),
                                    Size::new(region.width, 1.0),
                                ),
                                ..Quad::default()
                            },
                            color,
                        );
                    }
                }
            }

            // 4. Text glyphs.
            renderer.fill_paragraph(&line.paragraph, line_origin, defaults.text_color, *viewport);
        }
    }
}

impl<'a, Link, Message> From<SelectableRich<'a, Link, Message>> for Element<'a, Message>
where
    Link: Clone + PartialEq + 'static,
    Message: 'a,
{
    fn from(widget: SelectableRich<'a, Link, Message>) -> Self {
        Element::new(widget)
    }
}

/// Returns the `(line_idx, link)` under `local` (relative to the widget's top-left), if any.
fn hit_link_at<Link: Clone>(lines: &[LineState<Link>], local: Point) -> Option<(usize, Link)> {
    let (line_idx, line) = lines
        .iter()
        .enumerate()
        .find(|(_, line)| local.y >= line.y_offset && local.y < line.y_offset + line.height)?;
    let span_idx = line
        .paragraph
        .hit_span(Point::new(local.x, local.y - line.y_offset))?;
    let link = line.render_spans.get(span_idx)?.link.clone()?;
    Some((line_idx, link))
}

/// Maps `local` (relative to the widget's top-left, possibly outside its bounds during a drag)
/// to the nearest [`TextPos`].
fn hit_position_clamped<Link>(lines: &[LineState<Link>], local: Point) -> TextPos {
    if lines.is_empty() {
        return TextPos::default();
    }
    if local.y < 0.0 {
        return TextPos { line: 0, byte: 0 };
    }
    let last_idx = lines.len() - 1;
    let total_height = lines[last_idx].y_offset + lines[last_idx].height;
    if local.y >= total_height {
        return TextPos {
            line: last_idx,
            byte: lines[last_idx].plain_text.len(),
        };
    }

    let line_idx = lines
        .iter()
        .position(|line| local.y < line.y_offset + line.height)
        .unwrap_or(last_idx);
    let line = &lines[line_idx];
    let local_y = (local.y - line.y_offset).clamp(0.0, (line.height - 0.5).max(0.0));
    let byte = line
        .paragraph
        .hit_test(Point::new(local.x, local_y))
        .map_or_else(
            || {
                if local.x <= 0.0 {
                    0
                } else {
                    line.plain_text.len()
                }
            },
            |hit| snap_char_boundary(&line.plain_text, hit.cursor()),
        );
    TextPos {
        line: line_idx,
        byte,
    }
}

/// Selection byte range for `line_idx` given an ordered `(start, end)` selection.
fn line_selection_range(
    ordered: Option<(TextPos, TextPos)>,
    line_idx: usize,
    line_len: usize,
) -> Option<(usize, usize)> {
    let (start, end) = ordered?;
    if start == end || line_idx < start.line || line_idx > end.line {
        return None;
    }
    let s = if line_idx == start.line {
        start.byte.min(line_len)
    } else {
        0
    };
    let e = if line_idx == end.line {
        end.byte.min(line_len)
    } else {
        line_len
    };
    if s < e || (start.line < end.line && line_idx < end.line && line_len == 0) {
        Some((s, e))
    } else {
        None
    }
}

/// Splits `spans` on embedded `'\n'` characters into separate hard lines.
fn split_spans_on_newlines<Link: Clone>(
    spans: &[Span<'static, Link, Font>],
) -> Vec<Vec<Span<'static, Link, Font>>> {
    if !spans.iter().any(|s| s.text.contains('\n')) {
        return vec![spans.to_vec()];
    }
    let mut lines: Vec<Vec<Span<'static, Link, Font>>> = vec![Vec::new()];
    for span in spans {
        if !span.text.contains('\n') {
            lines
                .last_mut()
                .expect("at least one line")
                .push(span.clone());
            continue;
        }
        let mut parts = span.text.split('\n');
        if let Some(first) = parts.next()
            && !first.is_empty()
        {
            let mut piece = span.clone();
            piece.text = Cow::Owned(first.to_string());
            lines.last_mut().expect("at least one line").push(piece);
        }
        for part in parts {
            let mut next_line = Vec::new();
            if !part.is_empty() {
                let mut piece = span.clone();
                piece.text = Cow::Owned(part.to_string());
                next_line.push(piece);
            }
            lines.push(next_line);
        }
    }
    lines
}

/// Splits `base_spans` at byte offsets `start..end`, returning the split spans and the indices of
/// the spans inside the selection.
fn split_spans_for_selection<Link: Clone>(
    base_spans: &[Span<'static, Link, Font>],
    start: usize,
    end: usize,
) -> (Vec<Span<'static, Link, Font>>, Vec<usize>) {
    let mut out = Vec::with_capacity(base_spans.len() + 2);
    let mut selected = Vec::new();
    let mut offset = 0usize;

    for span in base_spans {
        let text = span.text.as_ref();
        let len = text.len();
        let span_start = offset;
        let span_end = offset + len;
        offset = span_end;

        if len == 0 || span_end <= start || span_start >= end {
            out.push(span.clone());
            continue;
        }

        let sel_start = snap_char_boundary(text, start.saturating_sub(span_start));
        let sel_end = snap_char_boundary(text, (end - span_start).min(len));

        if sel_start > 0 {
            out.push(slice_span(span, 0, sel_start));
        }
        if sel_start < sel_end {
            selected.push(out.len());
            out.push(slice_span(span, sel_start, sel_end));
        }
        if sel_end < len {
            out.push(slice_span(span, sel_end, len));
        }
    }

    (out, selected)
}

/// Clones `span` for byte range `from..to`, keeping left/right padding only on the outer edges
/// of the original span so partially selected pills/code spans don't double-pad.
fn slice_span<Link: Clone>(
    span: &Span<'static, Link, Font>,
    from: usize,
    to: usize,
) -> Span<'static, Link, Font> {
    let orig_len = span.text.len();
    let mut piece = span.clone();
    piece.text = Cow::Owned(span.text[from..to].to_string());
    piece.padding = Padding {
        top: span.padding.top,
        bottom: span.padding.bottom,
        left: if from == 0 { span.padding.left } else { 0.0 },
        right: if to == orig_len {
            span.padding.right
        } else {
            0.0
        },
    };
    piece
}

/// Clamps `index` to the largest valid UTF-8 char boundary in `s` at or below `index`.
fn snap_char_boundary(s: &str, index: usize) -> usize {
    let mut i = index.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Character class for double-click word selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Other,
}

fn char_class(c: char) -> CharClass {
    if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else if c.is_whitespace() {
        CharClass::Space
    } else {
        CharClass::Other
    }
}

/// Returns the `(start_byte, end_byte)` of the word/token surrounding `byte` in `text`.
fn word_bounds(text: &str, byte: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let idx = snap_char_boundary(text, byte);
    // Pick the character at `idx`, or the character just before `idx` if at the end of the line.
    let (pivot_start, pivot_char) = if let Some(ch) = text[idx..].chars().next() {
        (idx, ch)
    } else if let Some((start, ch)) = text[..idx].char_indices().next_back() {
        (start, ch)
    } else {
        return (0, 0);
    };

    let class = char_class(pivot_char);
    let mut start = pivot_start;
    for (i, ch) in text[..pivot_start].char_indices().rev() {
        if char_class(ch) == class {
            start = i;
        } else {
            break;
        }
    }
    let mut end = pivot_start + pivot_char.len_utf8();
    for (rel, ch) in text[end..].char_indices() {
        if char_class(ch) == class {
            end = pivot_start + pivot_char.len_utf8() + rel + ch.len_utf8();
        } else {
            break;
        }
    }
    (start, end)
}

/// Extracts the plain text covered by `sel` across `lines`, joining multiple lines with `'\n'`.
fn extract_selected_text(lines: &[&str], sel: Selection) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let (start, end) = sel.ordered();
    if start == end || start.line >= lines.len() {
        return None;
    }
    let end_line = end.line.min(lines.len() - 1);
    let mut out = String::new();
    for (line_idx, line) in lines.iter().enumerate().take(end_line + 1).skip(start.line) {
        if line_idx > start.line {
            out.push('\n');
        }
        let s = if line_idx == start.line {
            snap_char_boundary(line, start.byte)
        } else {
            0
        };
        let e = if line_idx == end_line {
            snap_char_boundary(line, end.byte)
        } else {
            line.len()
        };
        if s <= e {
            out.push_str(&line[s..e]);
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use iced::widget::span;

    use super::*;

    fn mk_span(text: &str) -> Span<'static, String, Font> {
        span(text.to_string())
    }

    #[test]
    fn splits_spans_on_newlines() {
        let plain = vec![mk_span("hello "), mk_span("world")];
        let lines = split_spans_on_newlines(&plain);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), 2);

        let with_breaks = vec![mk_span("one\ntwo"), mk_span("\n"), mk_span("three")];
        let lines = split_spans_on_newlines(&with_breaks);
        let joined: Vec<String> = lines
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_ref()).collect())
            .collect();
        assert_eq!(joined, vec!["one", "two", "three"]);
    }

    #[test]
    fn splits_spans_for_selection_with_utf8_and_padding() {
        let pill = mk_span("@Åsa").padding(Padding::from([0, 3]));
        let spans = vec![mk_span("hi "), pill, mk_span(" 👋!")];
        // "hi @Åsa 👋!" -> bytes: "hi " (0..3), "@Åsa" (3..8, Å is 2 bytes), " 👋!" (8..14)
        let (split, selected) = split_spans_for_selection(&spans, 4, 13);
        let texts: Vec<&str> = split.iter().map(|s| s.text.as_ref()).collect();
        assert_eq!(texts, vec!["hi ", "@", "Åsa", " 👋", "!"]);
        assert_eq!(selected, vec![2, 3]);
        // Left padding stays on "@", right padding stays on "Åsa".
        assert_eq!(split[1].padding.left, 3.0);
        assert_eq!(split[1].padding.right, 0.0);
        assert_eq!(split[2].padding.left, 0.0);
        assert_eq!(split[2].padding.right, 3.0);
    }

    #[test]
    fn word_bounds_selects_words_punctuation_and_utf8() {
        let s = "hello_world, åäö!  test";
        assert_eq!(word_bounds(s, 2), (0, 11));
        assert_eq!(&s[0..11], "hello_world");
        let (a, b) = word_bounds(s, 11);
        assert_eq!(&s[a..b], ",");
        let (a, b) = word_bounds(s, 14);
        assert_eq!(&s[a..b], "åäö");
        let (a, b) = word_bounds(s, s.len());
        assert_eq!(&s[a..b], "test");
    }

    #[test]
    fn extracts_single_reversed_and_multiline_selections() {
        let lines = ["first line", "", "third line"];
        // Reversed drag on single line
        let sel = Selection {
            anchor: TextPos { line: 0, byte: 5 },
            focus: TextPos { line: 0, byte: 0 },
        };
        assert_eq!(extract_selected_text(&lines, sel).as_deref(), Some("first"));

        // Multi-line across an empty line
        let multi = Selection {
            anchor: TextPos { line: 0, byte: 6 },
            focus: TextPos { line: 2, byte: 5 },
        };
        assert_eq!(
            extract_selected_text(&lines, multi).as_deref(),
            Some("line\n\nthird")
        );
    }
}
