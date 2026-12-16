//! Message search tests: the panel, jumping to the messages found, and Esc.

use entmoot_client_core::{ClientCommand, ClientUpdate, MessagePage};
use entmoot_proto::wire::{
    ChatEvent, ChatMessage, ListMessagesResponse, MessageDeleted, SearchMessagesResponse,
    chat_event,
};
use iced::keyboard::{self, Key, Location};
use iced::{event, window};
use tokio::sync::mpsc;

use super::servers::escape_pressed;
use super::{connected_to, core_update, sent_commands, text_input_paths};
use crate::search::SearchStatus;
use crate::subscription::connected_window_event;
use crate::{EntmootApp, Message, ServerSettingsPage};

/// An app showing `#general`, whose newest messages are `m50` to `m59`, and the commands it
/// sends from there.
pub(crate) fn app_with_history() -> (EntmootApp, mpsc::UnboundedReceiver<ClientCommand>) {
    let (mut app, _) = EntmootApp::boot();
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.cmd_tx = Some(tx);
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(loaded(MessagePage::Newest, 50..60, false));
    sent_commands(&mut rx);
    (app, rx)
}

/// The messages `m<number>` of `#general`, loaded as `page`.
pub(crate) fn loaded(
    page: MessagePage,
    numbers: std::ops::Range<usize>,
    has_newer: bool,
) -> Message {
    core_update(ClientUpdate::MessagesLoaded {
        channel_id: "general".into(),
        page,
        result: Ok(ListMessagesResponse {
            messages: numbers.map(message).collect(),
            has_more: true,
            has_newer,
        }),
    })
}

fn message(number: usize) -> ChatMessage {
    ChatMessage {
        id: format!("m{number}"),
        channel_id: "general".into(),
        author_id: format!("author {number}"),
        author_name: "Bob".into(),
        content: format!("Message **number** {number}"),
        ..ChatMessage::default()
    }
}

fn found(query: &str, numbers: &[usize]) -> Message {
    core_update(ClientUpdate::MessageSearchFinished {
        query: query.into(),
        before_message_id: None,
        result: Ok(SearchMessagesResponse {
            messages: numbers.iter().map(|n| message(*n)).collect(),
            has_more: true,
        }),
    })
}

fn open(number: usize) -> Message {
    Message::OpenSearchResult {
        channel_id: "general".into(),
        message_id: format!("m{number}"),
    }
}

/// The pages of `#general` asked for.
fn pages(sent: Vec<ClientCommand>) -> Vec<MessagePage> {
    sent.into_iter()
        .filter_map(|cmd| match cmd {
            ClientCommand::LoadMessages {
                channel_id, page, ..
            } if channel_id == "general" => Some(page),
            _ => None,
        })
        .collect()
}

/// Ctrl+F (Cmd+F on macOS) in this window, while a text field has the focus.
fn ctrl_f(window_id: window::Id) -> Message {
    let key = Key::Character("f".into());
    let pressed = keyboard::Event::KeyPressed {
        key: key.clone(),
        modified_key: key,
        physical_key: keyboard::key::Physical::Code(keyboard::key::Code::KeyF),
        location: Location::Standard,
        modifiers: keyboard::Modifiers::COMMAND,
        text: None,
        repeat: false,
    };
    connected_window_event(
        iced::Event::Keyboard(pressed),
        event::Status::Captured,
        window_id,
    )
    .unwrap()
}

fn searching(app: &EntmootApp) -> bool {
    app.connected.as_ref().unwrap().search.is_some()
}

#[test]
fn messages_are_searched_and_opened_in_their_channel() {
    let (mut app, mut rx) = app_with_history();
    let composer = text_input_paths(&app);
    let _ = app.update(ctrl_f(window::Id::unique()));
    assert!(!searching(&app), "pressed in another window");
    let _ = app.update(ctrl_f(app.main_window));
    assert!(searching(&app));
    let _ = app.update(Message::SearchInputChanged("  ".into()));
    let _ = app.update(Message::SubmitSearch);
    assert!(sent_commands(&mut rx).is_empty());
    let _ = app.update(Message::SearchInputChanged("number ".into()));
    let _ = app.update(Message::SubmitSearch);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SearchMessages { query, before_message_id: None, .. }] if query == "number"
    ));
    let _ = app.view(app.main_window);
    let _ = app.update(found("number", &[55, 12]));
    let _ = app.view(app.main_window);
    let _ = app.update(Message::LoadMoreSearchResults);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [ClientCommand::SearchMessages { before_message_id: Some(last), .. }] if last == "m12"
    ));

    // A message that is loaded is shown without loading anything.
    let jumped_to = |app: &EntmootApp| app.connected.as_ref().unwrap().chat.jumped_to.clone();
    let _ = app.update(open(55));
    assert_eq!(pages(sent_commands(&mut rx)), []);
    assert_eq!(jumped_to(&app).as_deref(), Some("m55"));

    // An older one is loaded with those around it, also from the voice stage or the settings.
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    let _ = app.update(open(12));
    let around = MessagePage::Around("m12".into());
    assert_eq!(pages(sent_commands(&mut rx)), std::slice::from_ref(&around));
    assert_eq!(app.visible_text_channel_id().as_deref(), Some("general"));
    let _ = app.view(app.main_window);
    let _ = app.update(loaded(around, 10..15, true));
    let _ = app.view(app.main_window);
    assert!(sent_commands(&mut rx).is_empty(), "nothing is read yet");
    let older_part = |app: &EntmootApp| {
        let chat = &app.connected.as_ref().unwrap().chat;
        chat.shows_older_part("general")
    };
    assert!(older_part(&app));
    let conn_inputs = text_input_paths(&app);
    assert_eq!(
        conn_inputs.first(),
        composer.first(),
        "the composer keeps its place"
    );

    let _ = app.update(Message::LoadNewerMessages);
    let after = MessagePage::After("m14".into());
    assert_eq!(pages(sent_commands(&mut rx)), std::slice::from_ref(&after));
    let _ = app.update(loaded(after, 15..20, true));
    let _ = app.update(Message::JumpToPresent);
    assert_eq!(pages(sent_commands(&mut rx)), [MessagePage::Newest]);
    assert!(!older_part(&app));
    assert_eq!(jumped_to(&app), None);

    // Sending a message shows it among the newest ones.
    let _ = app.update(loaded(MessagePage::Newest, 50..60, false));
    let _ = app.update(open(12));
    let _ = app.update(loaded(MessagePage::Around("m12".into()), 10..15, true));
    sent_commands(&mut rx);
    let _ = app.update(Message::ChatDraftChanged("hi".into()));
    let _ = app.update(Message::SendChat);
    assert!(matches!(
        sent_commands(&mut rx).as_slice(),
        [
            ClientCommand::LoadMessages { page: MessagePage::Newest, .. },
            ClientCommand::SendMessage { content, .. },
        ] if content == "hi"
    ));
    let _ = app.update(loaded(MessagePage::Newest, 50..60, false));
    sent_commands(&mut rx);

    // If a found message's surroundings can't be loaded, we are back at the newest ones.
    let _ = app.update(open(12));
    sent_commands(&mut rx);
    let _ = app.update(core_update(ClientUpdate::MessagesLoaded {
        channel_id: "general".into(),
        page: MessagePage::Around("m12".into()),
        result: Err("no".into()),
    }));
    assert_eq!(pages(sent_commands(&mut rx)), [MessagePage::Newest]);
    assert!(app.error_banner.is_some());
}

#[test]
fn the_search_follows_the_server() {
    let (mut app, _rx) = app_with_history();
    let _ = app.update(Message::OpenSearch);
    let _ = app.update(Message::SearchInputChanged("number".into()));
    let _ = app.update(Message::SubmitSearch);
    let _ = app.update(found("number", &[55, 12]));
    let _ = app.update(core_update(ClientUpdate::ChatEvent(ChatEvent {
        event: Some(chat_event::Event::MessageDeleted(MessageDeleted {
            message_id: "m55".into(),
            channel_id: "general".into(),
        })),
    })));
    let search = |app: &EntmootApp| {
        let search = app.connected.as_ref().unwrap().search.as_ref().unwrap();
        (search.input.clone(), search.results.len())
    };
    assert_eq!(search(&app), ("number".into(), 1));
    let _ = app.update(core_update(ClientUpdate::ChannelsUpdated(Vec::new())));
    assert_eq!(search(&app), ("number".into(), 0));

    let _ = app.update(Message::SubmitSearch);
    let _ = app.update(core_update(ClientUpdate::MessageSearchFinished {
        query: "number".into(),
        before_message_id: None,
        result: Err("too old".into()),
    }));
    let conn = app.connected.as_ref().unwrap();
    assert_eq!(
        conn.search.as_ref().unwrap().status,
        SearchStatus::Failed("too old".into())
    );
    let _ = app.view(app.main_window);

    // The messages found may have changed by the time a lost connection is back.
    let _ = app.update(connected_to("10.0.0.1"));
    let _ = app.update(Message::OpenSearch);
    let _ = app.update(Message::SearchInputChanged("number".into()));
    let _ = app.update(Message::SubmitSearch);
    let _ = app.update(found("number", &[55]));
    let _ = app.update(core_update(ClientUpdate::ConnectionLost {
        host: "10.0.0.1".into(),
        port: 4433,
    }));
    assert_eq!(search(&app), ("number".into(), 1));
    let _ = app.update(connected_to("10.0.0.1"));
    assert_eq!(search(&app), ("number".into(), 0));
}

#[test]
fn esc_closes_the_search_after_what_covers_it() {
    let (mut app, _rx) = app_with_history();
    let members = |app: &EntmootApp| app.connected.as_ref().unwrap().show_members;
    let _ = app.update(Message::OpenSearch);
    let _ = app.update(Message::OpenImageViewer(Box::default()));
    let viewing = |app: &EntmootApp| app.connected.as_ref().unwrap().image_viewer.is_some();
    // Both messages come from one press that no text field takes.
    let esc = |app: &mut EntmootApp| {
        let _ = app.update(escape_pressed());
        let _ = app.update(Message::EscapePressed { captured: false });
    };
    esc(&mut app);
    assert!(!viewing(&app) && searching(&app));
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    esc(&mut app);
    assert!(searching(&app), "it is back as the settings close");
    esc(&mut app);
    assert!(!searching(&app));

    // A text field takes the first press, which still closes the image over it.
    let _ = app.update(Message::OpenSearch);
    let _ = app.update(Message::OpenImageViewer(Box::default()));
    let _ = app.update(Message::SearchShortcut(app.main_window));
    let _ = app.update(Message::EscapePressed { captured: true });
    assert!(!viewing(&app) && searching(&app));

    // The search shows in place of the members, whose button brings them back.
    assert!(members(&app));
    let _ = app.update(Message::ToggleMembersDrawer);
    assert!(members(&app) && !searching(&app));
    let _ = app.update(Message::ToggleMembersDrawer);
    assert!(!members(&app));
    let _ = app.update(Message::OpenSearch);
    let _ = app.update(Message::ToggleMembersDrawer);
    assert!(members(&app) && !searching(&app));

    // Nowhere to search from.
    let _ = app.update(Message::ShowServerSettings(ServerSettingsPage::Overview));
    let _ = app.update(Message::SearchShortcut(app.main_window));
    assert!(!searching(&app));
}
