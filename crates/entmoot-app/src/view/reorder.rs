//! A list row that can be dragged to a new place in its list.
//!
//! The row only reports what happens: that a drag started, which half of it the cursor is
//! over during a drag, and that the dragged row was let go. The app keeps the drag's state
//! and tells each row whether to look lifted or to show the drop line.

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget, overlay, renderer};
use iced::{Border, Color, Element, Event, Length, Point, Rectangle, Size, Vector, mouse};

use crate::channel_drag::DropEdge;
use crate::theme;

/// How far the cursor must move with the button held before a press becomes a drag; a
/// shorter press-and-release is a click on the row's content.
const DRAG_THRESHOLD: f32 = 4.0;
/// Thickness of the drop line.
const LINE_THICKNESS: f32 = 2.0;

/// Wraps `content` in a row that can be dragged.
pub(super) fn reorderable<'a, Message>(
    content: impl Into<Element<'a, Message>>,
    gap: f32,
) -> Reorderable<'a, Message> {
    Reorderable {
        content: content.into(),
        gap,
        on_drag: None,
        on_hover: None,
        on_leave: None,
        on_drop: None,
        lifted: false,
        drop_edge: None,
        drop_highlight: false,
    }
}

/// A list row that can be dragged; see the [module docs](self).
pub(super) struct Reorderable<'a, Message> {
    content: Element<'a, Message>,
    /// Space between this row and its neighbours, where the drop line is drawn.
    gap: f32,
    on_drag: Option<Message>,
    on_hover: Option<Box<dyn Fn(DropEdge) -> Message + 'a>>,
    on_leave: Option<Message>,
    on_drop: Option<Message>,
    lifted: bool,
    drop_edge: Option<DropEdge>,
    drop_highlight: bool,
}

impl<'a, Message> Reorderable<'a, Message> {
    /// Lets the row be dragged: `message` is sent once the cursor has moved far enough with
    /// the left button held down on it.
    pub(super) fn on_drag(mut self, message: Message) -> Self {
        self.on_drag = Some(message);
        self
    }

    /// Reports which half of the row the cursor is over, each time that changes. Set it while
    /// a drag that could land here is on.
    pub(super) fn on_hover(mut self, on_hover: impl Fn(DropEdge) -> Message + 'a) -> Self {
        self.on_hover = Some(Box::new(on_hover));
        self
    }

    /// Sent when the cursor leaves the row while [`Self::on_hover`] is set.
    pub(super) fn on_leave(mut self, message: Message) -> Self {
        self.on_leave = Some(message);
        self
    }

    /// Sent when the left button is released anywhere. Set it on the dragged row.
    pub(super) fn on_drop(mut self, message: Message) -> Self {
        self.on_drop = Some(message);
        self
    }

    /// Dims the row, as the one being dragged.
    pub(super) fn lifted(mut self, lifted: bool) -> Self {
        self.lifted = lifted;
        self
    }

    /// Draws the drop line in the gap on this side of the row.
    pub(super) fn drop_edge(mut self, edge: Option<DropEdge>) -> Self {
        self.drop_edge = edge;
        self
    }

    /// Highlights the whole row as an active drop target (e.g. a voice channel while dragging a
    /// participant onto it).
    pub(super) fn drop_highlight(mut self, highlight: bool) -> Self {
        self.drop_highlight = highlight;
        self
    }
}

#[derive(Debug, Default)]
struct State {
    /// Where the left button went down on the row, until it is released or a drag starts.
    pressed_at: Option<Point>,
    /// Whether a drag started on this row and the button is still down.
    dragging: bool,
    /// The half of the row last reported to `on_hover`, while the cursor is over the row.
    hovered: Option<DropEdge>,
}

impl<Message: Clone> Widget<Message, iced::Theme, iced::Renderer> for Reorderable<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.content)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.content));
    }

    fn size(&self) -> Size<Length> {
        self.content.as_widget().size()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.content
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
        self.content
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
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        let mut content_cursor = cursor;
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                if self.on_drag.is_some() && !shell.is_event_captured() {
                    state.pressed_at = cursor.position_over(bounds);
                }
            }
            Event::Mouse(mouse::Event::CursorMoved { .. }) => {
                if let (Some(start), Some(position)) = (state.pressed_at, cursor.position())
                    && start.distance(position) > DRAG_THRESHOLD
                {
                    state.pressed_at = None;
                    state.dragging = true;
                    if let Some(on_drag) = &self.on_drag {
                        shell.publish(on_drag.clone());
                    }
                }
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                state.pressed_at = None;
                if let Some(on_drop) = &self.on_drop {
                    shell.publish(on_drop.clone());
                }
                if std::mem::take(&mut state.dragging) {
                    // The content (a button) lets go of the press without taking it as a click.
                    content_cursor = mouse::Cursor::Unavailable;
                }
            }
            _ => {}
        }

        if let Some(on_hover) = &self.on_hover {
            if matches!(event, Event::Mouse(_)) {
                let edge = cursor.position_over(bounds).map(|position| {
                    if position.y > bounds.center_y() {
                        DropEdge::Below
                    } else {
                        DropEdge::Above
                    }
                });
                if edge != state.hovered {
                    state.hovered = edge;
                    match edge {
                        Some(edge) => shell.publish(on_hover(edge)),
                        None => {
                            if let Some(on_leave) = &self.on_leave {
                                shell.publish(on_leave.clone());
                            }
                        }
                    }
                }
            }
        } else {
            state.hovered = None;
        }

        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            content_cursor,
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
        if self.lifted {
            return mouse::Interaction::Grabbing;
        }
        let inner = self.content.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        );
        if inner == mouse::Interaction::None
            && self.on_drag.is_some()
            && cursor.is_over(layout.bounds())
        {
            return mouse::Interaction::Grab;
        }
        inner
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
        use iced::advanced::Renderer as _;

        self.content.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );

        let bounds = layout.bounds();
        // A layer of its own draws these over the content's text.
        if self.lifted {
            renderer.with_layer(bounds, |renderer| {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds,
                        border: Border::default().rounded(6),
                        ..renderer::Quad::default()
                    },
                    Color {
                        a: 0.6,
                        ..theme::BG_SIDEBAR
                    },
                );
            });
        }
        if self.drop_highlight {
            renderer.with_layer(bounds, |renderer| {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds,
                        border: Border {
                            color: theme::ACCENT,
                            width: 1.5,
                            radius: 6.0.into(),
                        },
                        ..renderer::Quad::default()
                    },
                    Color {
                        a: 0.14,
                        ..theme::ACCENT
                    },
                );
            });
        }
        if let Some(edge) = self.drop_edge {
            let center = match edge {
                DropEdge::Above => bounds.y - self.gap / 2.0,
                DropEdge::Below => bounds.y + bounds.height + self.gap / 2.0,
            };
            let line = Rectangle {
                x: bounds.x,
                y: center - LINE_THICKNESS / 2.0,
                width: bounds.width,
                height: LINE_THICKNESS,
            };
            renderer.with_layer(line, |renderer| {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: line,
                        border: Border::default().rounded(LINE_THICKNESS / 2.0),
                        ..renderer::Quad::default()
                    },
                    theme::ACCENT,
                );
            });
        }
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.content.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

impl<'a, Message: Clone + 'a> From<Reorderable<'a, Message>> for Element<'a, Message> {
    fn from(row: Reorderable<'a, Message>) -> Self {
        Element::new(row)
    }
}
