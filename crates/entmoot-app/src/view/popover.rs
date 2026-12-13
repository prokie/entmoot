//! A widget, such as a button, that can open a popup floating beside it.
//!
//! The app decides whether the popup is open and hands it in. It floats over everything above
//! the widget, or below it where there is no room above, lined up with the widget's left edge,
//! or its right edge in the right half of the window (or if asked to), and kept in the window. It asks to close
//! when the window is clicked or scrolled anywhere else; that click goes no further.

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree};
use iced::advanced::{Clipboard, Shell, Widget, overlay, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, mouse};

/// Space between the widget and its popup.
const GAP: f32 = 8.0;

/// Wraps `anchor`, the widget a popup can open beside.
pub(super) fn popover<'a, Message>(
    anchor: impl Into<Element<'a, Message>>,
) -> Popover<'a, Message> {
    Popover {
        anchor: anchor.into(),
        popup: None,
        align_end: false,
    }
}

/// A widget that can open a popup floating beside it; see the [module docs](self).
pub(super) struct Popover<'a, Message> {
    anchor: Element<'a, Message>,
    /// The open popup, and what to send when it should close.
    popup: Option<(Element<'a, Message>, Message)>,
    /// Whether the popup lines up with the widget's right edge wherever the widget is.
    align_end: bool,
}

impl<'a, Message> Popover<'a, Message> {
    /// Opens `popup`; `on_close` is sent on a click or scroll outside it.
    pub(super) fn open(
        mut self,
        popup: impl Into<Element<'a, Message>>,
        on_close: Message,
    ) -> Self {
        self.popup = Some((popup.into(), on_close));
        self
    }

    /// Lines the popup up with the widget's right edge, wherever the widget is.
    pub(super) fn align_end(mut self) -> Self {
        self.align_end = true;
        self
    }
}

impl<Message: Clone> Widget<Message, iced::Theme, iced::Renderer> for Popover<'_, Message> {
    fn children(&self) -> Vec<Tree> {
        let mut children = vec![Tree::new(&self.anchor)];
        if let Some((popup, _)) = &self.popup {
            children.push(Tree::new(popup));
        }
        children
    }

    fn diff(&self, tree: &mut Tree) {
        match &self.popup {
            Some((popup, _)) => tree.diff_children(&[&self.anchor, popup]),
            None => tree.diff_children(&[&self.anchor]),
        }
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
        let (anchor_tree, popup_tree) = match tree.children.as_mut_slice() {
            [anchor, popup] => (anchor, Some(popup)),
            [anchor] => (anchor, None),
            _ => return None,
        };
        let anchor = self.anchor.as_widget_mut().overlay(
            anchor_tree,
            layout,
            renderer,
            viewport,
            translation,
        );
        let popup = match (&mut self.popup, popup_tree) {
            (Some((popup, on_close)), Some(popup_tree)) => {
                Some(overlay::Element::new(Box::new(PopupOverlay {
                    anchor: layout.bounds() + translation,
                    align_end: self.align_end,
                    popup,
                    tree: popup_tree,
                    on_close: on_close.clone(),
                })))
            }
            _ => None,
        };
        match (anchor, popup) {
            (None, None) => None,
            (Some(only), None) | (None, Some(only)) => Some(only),
            (Some(anchor), Some(popup)) => {
                Some(overlay::Group::with_children(vec![anchor, popup]).overlay())
            }
        }
    }
}

impl<'a, Message: Clone + 'a> From<Popover<'a, Message>> for Element<'a, Message> {
    fn from(popover: Popover<'a, Message>) -> Self {
        Element::new(popover)
    }
}

/// The open popup, floating over the window.
struct PopupOverlay<'a, 'b, Message> {
    /// The widget the popup opened beside, in window coordinates.
    anchor: Rectangle,
    /// Whether the popup lines up with its right edge wherever it is.
    align_end: bool,
    popup: &'b mut Element<'a, Message>,
    tree: &'b mut Tree,
    on_close: Message,
}

impl<Message: Clone> overlay::Overlay<Message, iced::Theme, iced::Renderer>
    for PopupOverlay<'_, '_, Message>
{
    fn layout(&mut self, renderer: &iced::Renderer, bounds: Size) -> layout::Node {
        let node = self.popup.as_widget_mut().layout(
            self.tree,
            renderer,
            &layout::Limits::new(Size::ZERO, bounds),
        );
        let size = node.size();
        node.move_to(popup_origin(self.anchor, self.align_end, size, bounds))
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
        let bounds = layout.bounds();
        self.popup.as_widget_mut().update(
            self.tree, event, layout, cursor, renderer, clipboard, shell, &bounds,
        );
        if shell.is_event_captured() {
            return;
        }
        let over_popup = cursor.is_over(bounds);
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(_)) => {
                if !over_popup {
                    shell.publish(self.on_close.clone());
                }
                // Not to the widgets under the popup, nor (closing it) elsewhere: the widget it
                // opened beside would open it again.
                shell.capture_event();
            }
            Event::Mouse(mouse::Event::WheelScrolled { .. }) => {
                if over_popup {
                    // Not to a list under it.
                    shell.capture_event();
                } else {
                    // What it opened beside may scroll away.
                    shell.publish(self.on_close.clone());
                }
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        let bounds = layout.bounds();
        if !cursor.is_over(bounds) {
            return mouse::Interaction::None;
        }
        // Anything but `None` keeps the widgets under the popup from looking hovered.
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
        // Such as the tooltips of the popup's buttons.
        self.popup.as_widget_mut().overlay(
            self.tree,
            layout,
            renderer,
            &layout.bounds(),
            Vector::ZERO,
        )
    }
}

/// Where a popup of `size` opened beside `anchor` goes in a window of `window` size: [`GAP`]
/// above it, or below it if there is no room above; lined up with its left edge, or its right
/// edge if `align_end` or it is in the right half of the window; and moved back into the window
/// if it would run off an edge, pinned to the top left if the window is too small for it.
fn popup_origin(anchor: Rectangle, align_end: bool, size: Size, window: Size) -> Point {
    let x = if align_end || anchor.center_x() > window.width / 2.0 {
        anchor.x + anchor.width - size.width
    } else {
        anchor.x
    };
    let above = anchor.y - GAP - size.height;
    let y = if above >= 0.0 {
        above
    } else {
        anchor.y + anchor.height + GAP
    };
    Point::new(
        x.min(window.width - size.width).max(0.0),
        y.min(window.height - size.height).max(0.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popups_open_above_and_stay_in_the_window() {
        let window = Size::new(1000.0, 800.0);
        let popup = Size::new(350.0, 400.0);
        let button = |x, y| Rectangle::new(Point::new(x, y), Size::new(30.0, 30.0));
        // Left half: above, lined up with the left edge.
        assert_eq!(
            popup_origin(button(100.0, 700.0), false, popup, window),
            Point::new(100.0, 700.0 - GAP - 400.0)
        );
        // Right half: lined up with the right edge.
        assert_eq!(
            popup_origin(button(900.0, 700.0), false, popup, window),
            Point::new(930.0 - 350.0, 700.0 - GAP - 400.0)
        );
        // No room above: below.
        assert_eq!(
            popup_origin(button(100.0, 100.0), false, popup, window),
            Point::new(100.0, 130.0 + GAP)
        );
        // No room either way: kept in the window.
        assert_eq!(
            popup_origin(button(10.0, 300.0), false, popup, Size::new(1000.0, 600.0)),
            Point::new(10.0, 200.0)
        );
        // Asked to: lined up with the right edge in the left half too.
        assert_eq!(
            popup_origin(button(400.0, 700.0), true, popup, window),
            Point::new(430.0 - 350.0, 700.0 - GAP - 400.0)
        );
        // A window too small for it: pinned to the top left.
        assert_eq!(
            popup_origin(button(10.0, 10.0), false, popup, Size::new(300.0, 300.0)),
            Point::new(0.0, 0.0)
        );
    }
}
