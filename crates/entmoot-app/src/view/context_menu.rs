//! An area that opens a menu where it is right-clicked.
//!
//! The area only reports the right-click; the app decides whether the menu is open and hands
//! it in. The menu floats over everything at the spot that was clicked, moved left or up when
//! it would not fit in the window, and asks to close when the window is clicked or scrolled
//! anywhere else.

use iced::advanced::layout::{self, Layout};
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Shell, Widget, overlay, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, mouse};

/// Wraps `content` in an area that sends `on_open` when right-clicked.
pub(super) fn context_area<'a, Message>(
    content: impl Into<Element<'a, Message>>,
    on_open: Message,
) -> ContextArea<'a, Message> {
    ContextArea {
        content: content.into(),
        on_open,
        menu: None,
    }
}

/// An area that opens a menu where it is right-clicked; see the [module docs](self).
pub(super) struct ContextArea<'a, Message> {
    content: Element<'a, Message>,
    on_open: Message,
    /// The open menu, and what to send when it should close.
    menu: Option<(Element<'a, Message>, Message)>,
}

impl<'a, Message> ContextArea<'a, Message> {
    /// Shows `menu` where the area was last right-clicked; `on_close` is sent on a click or
    /// scroll outside it.
    pub(super) fn menu(mut self, menu: impl Into<Element<'a, Message>>, on_close: Message) -> Self {
        self.menu = Some((menu.into(), on_close));
        self
    }
}

#[derive(Debug, Default)]
struct State {
    /// Where the area was last right-clicked, from its top left corner.
    clicked_at: Option<Vector>,
}

impl<Message: Clone> Widget<Message, iced::Theme, iced::Renderer> for ContextArea<'_, Message> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        let mut children = vec![Tree::new(&self.content)];
        if let Some((menu, _)) = &self.menu {
            children.push(Tree::new(menu));
        }
        children
    }

    fn diff(&self, tree: &mut Tree) {
        match &self.menu {
            Some((menu, _)) => tree.diff_children(&[&self.content, menu]),
            None => tree.diff_children(&[&self.content]),
        }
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
        self.content.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        if shell.is_event_captured() {
            return;
        }
        if let Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)) = event
            && let Some(position) = cursor.position_over(layout.bounds())
        {
            tree.state.downcast_mut::<State>().clicked_at = Some(position - layout.position());
            shell.publish(self.on_open.clone());
            shell.capture_event();
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.content.as_widget().mouse_interaction(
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
        self.content.as_widget().draw(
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
        let clicked_at = tree.state.downcast_ref::<State>().clicked_at;
        let (content_tree, menu_tree) = match tree.children.as_mut_slice() {
            [content, menu] => (content, Some(menu)),
            [content] => (content, None),
            _ => return None,
        };
        let content = self.content.as_widget_mut().overlay(
            content_tree,
            layout,
            renderer,
            viewport,
            translation,
        );
        let menu = match (&mut self.menu, menu_tree) {
            (Some((menu, on_close)), Some(menu_tree)) => {
                // Opened another way than by a right-click here: at the area's center.
                let offset = clicked_at.unwrap_or(layout.bounds().center() - layout.position());
                Some(overlay::Element::new(Box::new(MenuOverlay {
                    anchor: layout.position() + offset + translation,
                    menu,
                    tree: menu_tree,
                    on_close: on_close.clone(),
                })))
            }
            _ => None,
        };
        match (content, menu) {
            (None, None) => None,
            (Some(only), None) | (None, Some(only)) => Some(only),
            (Some(content), Some(menu)) => {
                Some(overlay::Group::with_children(vec![content, menu]).overlay())
            }
        }
    }
}

impl<'a, Message: Clone + 'a> From<ContextArea<'a, Message>> for Element<'a, Message> {
    fn from(area: ContextArea<'a, Message>) -> Self {
        Element::new(area)
    }
}

/// The open menu, floating over the window.
struct MenuOverlay<'a, 'b, Message> {
    /// Where the menu's top left corner goes if it fits, in window coordinates.
    anchor: Point,
    menu: &'b mut Element<'a, Message>,
    tree: &'b mut Tree,
    on_close: Message,
}

impl<Message: Clone> overlay::Overlay<Message, iced::Theme, iced::Renderer>
    for MenuOverlay<'_, '_, Message>
{
    fn layout(&mut self, renderer: &iced::Renderer, bounds: Size) -> layout::Node {
        let node = self.menu.as_widget_mut().layout(
            self.tree,
            renderer,
            &layout::Limits::new(Size::ZERO, bounds),
        );
        let size = node.size();
        node.move_to(menu_origin(self.anchor, size, bounds))
    }

    fn draw(
        &self,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
    ) {
        self.menu.as_widget().draw(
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
        self.menu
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
        self.menu.as_widget_mut().update(
            self.tree, event, layout, cursor, renderer, clipboard, shell, &bounds,
        );
        if shell.is_event_captured() {
            return;
        }
        let over_menu = cursor.is_over(bounds);
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(button)) => {
                if over_menu {
                    // Not to the widgets under the menu.
                    shell.capture_event();
                } else {
                    shell.publish(self.on_close.clone());
                    // A right-click elsewhere may open another menu there; other clicks only
                    // close this one.
                    if *button != mouse::Button::Right {
                        shell.capture_event();
                    }
                }
            }
            Event::Mouse(mouse::Event::WheelScrolled { .. }) if !over_menu => {
                // The menu would no longer point at what it is about.
                shell.publish(self.on_close.clone());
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
        // Anything but `None` keeps the widgets under the menu from looking hovered.
        match self
            .menu
            .as_widget()
            .mouse_interaction(self.tree, layout, cursor, &bounds, renderer)
        {
            mouse::Interaction::None => mouse::Interaction::Idle,
            interaction => interaction,
        }
    }
}

/// Where a menu of `size` opened at `anchor` goes in a window of `window` size: at `anchor`, or
/// to its left or above it where it would run off the right or bottom edge, and never past the
/// top left corner.
fn menu_origin(anchor: Point, size: Size, window: Size) -> Point {
    let x = if anchor.x + size.width > window.width {
        anchor.x - size.width
    } else {
        anchor.x
    };
    let y = if anchor.y + size.height > window.height {
        anchor.y - size.height
    } else {
        anchor.y
    };
    Point::new(x.max(0.0), y.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menus_flip_to_stay_in_the_window() {
        let window = Size::new(800.0, 600.0);
        let menu = Size::new(200.0, 150.0);
        // Fits: opens down and right of the click.
        assert_eq!(
            menu_origin(Point::new(100.0, 100.0), menu, window),
            Point::new(100.0, 100.0)
        );
        // Near the bottom right corner: opens up and left of it.
        assert_eq!(
            menu_origin(Point::new(700.0, 550.0), menu, window),
            Point::new(500.0, 400.0)
        );
        // A window too small for it: pinned to the top left.
        assert_eq!(
            menu_origin(Point::new(50.0, 50.0), menu, Size::new(120.0, 100.0)),
            Point::new(0.0, 0.0)
        );
    }
}
