//! Iced subscriptions, window/keyboard event filtering, background actor stream, and off-thread
//! Markdown parsing.

use std::time::{Duration, Instant};

use entmoot_client_core::{ClientCommand, ClientUpdate, SavedInputMode, run_client_actor};
use iced::futures::{SinkExt, Stream};
use iced::keyboard::{self, Key};
use iced::{Subscription, Task, event, window};
use tokio::sync::mpsc;

use crate::chat::MarkdownJob;
use crate::message::{Arrow, MentionKey, Message};
use crate::profile_store;
use crate::state::{EntmootApp, ServerStatus};

/// How often the window redraws while a connecting server's status dot pulses.
const PULSE_TICK: Duration = Duration::from_millis(50);

impl EntmootApp {
    /// Active Iced subscriptions: the core actor channel, the tray icon (Windows), window
    /// close requests and close/focus/drop events,
    /// keyboard listeners when needed, toast fade ticks, and animation ticks (animated images, the
    /// soundboard's progress, connecting servers' pulsing dots).
    pub(crate) fn subscription(&self) -> Subscription<Message> {
        if self.shutting_down {
            return Subscription::run(client_actor_stream);
        }
        let mut subs = vec![
            Subscription::run(client_actor_stream),
            window::close_requests().map(Message::WindowCloseRequested),
            window::close_events().map(Message::WindowClosed),
        ];
        #[cfg(target_os = "windows")]
        subs.push(Subscription::run(crate::tray::events).map(Message::Tray));
        // Push-to-Talk and Esc (to leave a fullscreen stream, close a dialog, the image viewer,
        // the message search, the settings or the server's settings, or cancel a channel drag)
        // need key events.
        let dialog_open = self.connected.as_ref().is_some_and(|c| {
            c.channel_dialog.is_some()
                || c.channel_drag.is_some()
                || c.voice_user_drag.is_some()
                || c.share_dialog.is_some()
                || c.confirm_leave
                || c.confirm_removal.is_some()
                || c.confirm_owner.is_some()
                || c.server_menu_open
                || c.soundboard_open
                || c.participant_menu.is_some()
                || c.chat.message_menu.is_some()
                || c.chat.selection.is_some()
                || c.profile.is_some()
                || c.server_settings.is_some()
                || c.image_viewer.is_some()
                || c.search.is_some()
        });
        if self.input_mode == SavedInputMode::PushToTalk
            || self.fullscreen.is_some()
            || dialog_open
            || self.settings_page.is_some()
        {
            subs.push(keyboard::listen().map(Message::KeyboardEvent));
        }
        if self.connected.is_some() {
            subs.push(event::listen_with(connected_window_event));
        }
        // Ticks hide the status toast after a while: slowly until it fades, then every frame.
        if let Some(toast) = &self.status_toast {
            let tick = if toast.opacity(Instant::now()) < 1.0 {
                Duration::from_millis(16)
            } else {
                Duration::from_millis(250)
            };
            subs.push(iced::time::every(tick).map(Message::ToastTick));
        }
        // Animations pause while no window of ours has focus.
        if !self.focused_windows.is_empty() {
            let image_tick = self
                .connected
                .as_ref()
                .and_then(|conn| conn.images.tick_interval());
            let soundboard_tick = self.connected.as_ref().and_then(|conn| {
                let (sound_id, _, played_at) = conn.last_soundboard_played.as_ref()?;
                let sound = conn
                    .soundboard_sounds
                    .iter()
                    .find(|sound| &sound.id == sound_id)?;
                (conn.soundboard_open
                    && played_at.elapsed() < Duration::from_millis(u64::from(sound.duration_ms)))
                .then_some(Duration::from_millis(50))
            });
            // The dot of a saved server we are connecting to pulses.
            let pulse_tick = self
                .saved_servers
                .iter()
                .any(|s| {
                    matches!(
                        self.server_status(&s.host, s.port),
                        ServerStatus::Connecting | ServerStatus::Reconnecting
                    )
                })
                .then_some(PULSE_TICK);
            if let Some(tick) = [image_tick, soundboard_tick, pulse_tick]
                .into_iter()
                .flatten()
                .min()
            {
                subs.push(iced::time::every(tick).map(Message::AnimationTick));
            }
        }
        Subscription::batch(subs)
    }
}

/// Window and keyboard events while connected: dragging files over a window and dropping
/// them, Ctrl+V (Cmd+V on macOS) outside text fields, Ctrl+F (Cmd+F), Esc (for the mention
/// suggestions, and for what a text field's Esc closes too), Up, Down and Tab (for the mention
/// suggestions), and windows gaining and losing focus (animations pause without it).
pub(crate) fn connected_window_event(
    event: iced::Event,
    status: event::Status,
    window_id: window::Id,
) -> Option<Message> {
    match event {
        iced::Event::Window(window::Event::FileHovered(_)) => {
            Some(Message::FilesHovered(window_id))
        }
        iced::Event::Window(window::Event::FilesHoveredLeft) => Some(Message::FilesHoveredLeft),
        iced::Event::Window(window::Event::Focused) => {
            Some(Message::WindowFocusChanged(window_id, true))
        }
        iced::Event::Window(window::Event::Unfocused) => {
            Some(Message::WindowFocusChanged(window_id, false))
        }
        iced::Event::Window(window::Event::FileDropped(path)) => {
            Some(Message::FileDropped(window_id, path))
        }
        // A text field that has focus pastes by itself; the composer then sends
        // `ChatDraftPasted`.
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Character(c),
            modifiers,
            ..
        }) if modifiers.command()
            && c.eq_ignore_ascii_case("v")
            && status == event::Status::Ignored =>
        {
            Some(Message::PasteShortcut)
        }
        // The message search opens from any text field.
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Character(c),
            modifiers,
            ..
        }) if modifiers.command() && !modifiers.shift() && c.eq_ignore_ascii_case("f") => {
            Some(Message::SearchShortcut(window_id))
        }
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(keyboard::key::Named::Escape),
            ..
        }) => Some(Message::EscapePressed {
            captured: status == event::Status::Captured,
        }),
        // Text fields take these to move their cursor, as the emoji picker's search does while
        // they move its highlight too.
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key:
                Key::Named(named @ (keyboard::key::Named::ArrowLeft | keyboard::key::Named::ArrowRight)),
            modifiers,
            ..
        }) if modifiers.is_empty() => Some(Message::ArrowKey(
            if named == keyboard::key::Named::ArrowLeft {
                Arrow::Left
            } else {
                Arrow::Right
            },
        )),
        // Text fields ignore these keys, so they come through while typing in the composer.
        iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(named),
            modifiers,
            ..
        }) if status == event::Status::Ignored && modifiers.is_empty() => match named {
            keyboard::key::Named::ArrowUp => Some(Message::ArrowKey(Arrow::Up)),
            keyboard::key::Named::ArrowDown => Some(Message::ArrowKey(Arrow::Down)),
            keyboard::key::Named::Tab => Some(Message::MentionKey(MentionKey::Accept)),
            _ => None,
        },
        _ => None,
    }
}

/// Spawns `entmoot-client-core`'s actor and streams its [`ClientUpdate`]s into Iced messages.
fn client_actor_stream() -> impl Stream<Item = Message> {
    iced::stream::channel(128, async |mut output| {
        let store = profile_store();

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<ClientCommand>();
        let (update_tx, mut update_rx) = mpsc::channel::<ClientUpdate>(128);

        let actor = tokio::spawn(run_client_actor(store, cmd_rx, update_tx));

        let _ = output.send(Message::ActorReady(cmd_tx)).await;

        while let Some(update) = update_rx.recv().await {
            if output
                .send(Message::CoreUpdate(Box::new(update)))
                .await
                .is_err()
            {
                break;
            }
        }
        let _ = actor.await;
        let _ = output.send(Message::ActorStopped).await;
    })
}

/// Parses `job`'s Markdown off the UI thread and hands back the result.
pub(crate) fn parse_markdown(job: MarkdownJob) -> Task<Message> {
    Task::future(job.run()).and_then(|parsed| Task::done(Message::MarkdownParsed(Box::new(parsed))))
}
