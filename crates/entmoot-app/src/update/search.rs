//! Searching messages, and showing the ones found in their channels.

use entmoot_client_core::ClientCommand;
use iced::advanced::widget::{self, Id, Operation, operation::Outcome, operation::Scrollable};
use iced::widget::operation;
use iced::widget::scrollable::{AbsoluteOffset, RelativeOffset};
use iced::{Rectangle, Task, Vector, window};

use crate::message::Message;
use crate::search::SEARCH_PAGE_LIMIT;
use crate::state::EntmootApp;
use crate::{CHAT_TIMELINE_ID, JUMP_TARGET_ID, SEARCH_INPUT_ID, SEARCH_RESULTS_ID};

impl EntmootApp {
    /// Ctrl+F: opens the search, unless the keys go to another window than the main one, or a
    /// dialog covers the chat.
    pub(super) fn handle_search_shortcut(&mut self, window_id: window::Id) -> Task<Message> {
        let covered = self.confirm_remove_saved.is_some()
            || self
                .connected
                .as_ref()
                .is_some_and(|conn| conn.dialog_open());
        if window_id != self.main_window || covered {
            return Task::none();
        }
        self.open_search()
    }

    /// Opens the search panel next to the visible text channel, if it isn't open, and puts the
    /// cursor in its field.
    pub(super) fn open_search(&mut self) -> Task<Message> {
        if self.visible_text_channel_id().is_none() {
            return Task::none();
        }
        if let Some(conn) = self.connected.as_mut() {
            conn.search.get_or_insert_default();
        }
        operation::focus(SEARCH_INPUT_ID).chain(operation::select_all(SEARCH_INPUT_ID))
    }

    pub(super) fn handle_submit_search(&mut self) -> Task<Message> {
        let Some(query) = self
            .connected
            .as_mut()
            .and_then(|conn| conn.search.as_mut()?.submit())
        else {
            return Task::none();
        };
        self.send_cmd(ClientCommand::SearchMessages {
            query,
            before_message_id: None,
            limit: SEARCH_PAGE_LIMIT,
        });
        operation::snap_to(SEARCH_RESULTS_ID, RelativeOffset::START)
    }

    pub(super) fn handle_load_more_results(&mut self) {
        if let Some((query, before_message_id)) = self
            .connected
            .as_mut()
            .and_then(|conn| conn.search.as_mut()?.begin_load_more())
        {
            self.send_cmd(ClientCommand::SearchMessages {
                query,
                before_message_id,
                limit: SEARCH_PAGE_LIMIT,
            });
        }
    }

    /// Back from an older part of the selected text channel to its newest messages.
    pub(super) fn jump_to_present(&mut self) -> Task<Message> {
        match self
            .connected
            .as_ref()
            .and_then(|conn| conn.selected_text_channel.clone())
        {
            Some(channel_id) => self.select_text_channel(channel_id),
            None => Task::none(),
        }
    }
}

/// Scrolls the chat timeline to the message we jumped to, if it is there.
pub(super) fn scroll_to_jump_target() -> Task<Message> {
    widget::operate(FindJumpTarget::default()).then(|y| {
        operation::scroll_to(
            CHAT_TIMELINE_ID,
            AbsoluteOffset {
                x: None,
                y: Some(y),
            },
        )
    })
}

/// Finds how far to scroll the chat timeline to show the message we jumped to a third of the way
/// down it.
#[derive(Default)]
struct FindJumpTarget {
    /// Top of the timeline's content, and height of the part of it that shows.
    timeline: Option<(f32, f32)>,
    target_top: Option<f32>,
}

impl Operation<f32> for FindJumpTarget {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<f32>)) {
        operate(self);
    }

    fn scrollable(
        &mut self,
        id: Option<&Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        _translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        if id == Some(&CHAT_TIMELINE_ID) {
            self.timeline = Some((content_bounds.y, bounds.height));
        }
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if id == Some(&JUMP_TARGET_ID) {
            self.target_top = Some(bounds.y);
        }
    }

    fn finish(&self) -> Outcome<f32> {
        match (self.timeline, self.target_top) {
            (Some((content_top, height)), Some(target_top)) => {
                Outcome::Some((target_top - content_top - height / 3.0).max(0.0))
            }
            _ => Outcome::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use entmoot_client_core::MessagePage;
    use iced::advanced::renderer::Headless;
    use iced::advanced::widget::Tree;
    use iced::advanced::{Layout, layout};
    use iced::{Font, Pixels, Size};

    use super::*;
    use crate::MAIN_WINDOW_SIZE;
    use crate::tests::search::{app_with_history, loaded};

    /// Finds how far the timeline is scrolled.
    #[derive(Default)]
    struct FindScroll(Vector);

    impl Operation for FindScroll {
        fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
            operate(self);
        }

        fn scrollable(
            &mut self,
            id: Option<&Id>,
            _bounds: Rectangle,
            _content_bounds: Rectangle,
            translation: Vector,
            _state: &mut dyn Scrollable,
        ) {
            if id == Some(&CHAT_TIMELINE_ID) {
                self.0 = translation;
            }
        }
    }

    /// Scrolls the timeline of `app` to the message we jumped to. Returns how far down the
    /// timeline that then is, with the timeline's height, or `None` without such a message.
    fn scroll_to_target(app: &EntmootApp) -> Option<(f32, f32)> {
        let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
            Font::DEFAULT,
            Pixels(16.0),
            Some("tiny-skia"),
        ))
        .unwrap();
        let mut view = app.view(app.main_window);
        let mut tree = Tree::new(&view);
        let limits = layout::Limits::new(Size::ZERO, MAIN_WINDOW_SIZE);
        let node = view.as_widget_mut().layout(&mut tree, &renderer, &limits);
        let mut operate = |operation: &mut dyn Operation| {
            view.as_widget_mut()
                .operate(&mut tree, Layout::new(&node), &renderer, operation);
        };

        let mut find = FindJumpTarget::default();
        operate(&mut widget::operation::black_box(&mut find));
        let Outcome::Some(y) = find.finish() else {
            return None;
        };
        let offset = AbsoluteOffset {
            x: None,
            y: Some(y),
        };
        operate(&mut widget::operation::scrollable::scroll_to::<()>(
            CHAT_TIMELINE_ID,
            offset,
        ));
        let mut scroll = FindScroll::default();
        operate(&mut scroll);
        let (content_top, height) = find.timeline?;
        Some((find.target_top? - content_top - scroll.0.y, height))
    }

    #[test]
    fn the_timeline_scrolls_to_the_message_we_jumped_to() {
        let (mut app, _rx) = app_with_history();
        assert_eq!(scroll_to_target(&app), None);
        let mut jump = |number: usize| {
            let message_id = format!("m{number}");
            let _ = app.show_text_channel("general".into(), Some(&message_id));
            let _ = app.update(loaded(MessagePage::Around(message_id), 10..40, true));
            scroll_to_target(&app).unwrap()
        };
        // It shows a third of the way down, or where it can at the ends of what is loaded.
        for number in [20, 25] {
            let (top, height) = jump(number);
            assert!(
                (top - height / 3.0).abs() < 1.0,
                "m{number}: {top} of {height}"
            );
        }
        let (top, height) = jump(10);
        assert!(top < height / 3.0, "{top} of {height}");
        let (top, height) = jump(39);
        assert!(top > height / 3.0 && top < height, "{top} of {height}");
    }
}
